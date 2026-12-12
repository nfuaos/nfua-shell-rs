//! USB removable storage / SD card & phone (MTP/PTP/ADB/iPhone) plug-in toast watcher.
//!
//! Architecture:
//! - Pure scanners [`scan_mounted_drives_in`] and [`scan_usb_phones_in`] read from a root
//!   directory (`/` in production, temp fixture in tests).
//! - Pure state machine [`HotplugTracker`] diffs snapshots over time:
//!   - The very first snapshot only seeds known devices (zero boot/startup toast spam).
//!   - Subsequent snapshots emit [`HotplugToast`] items for newly mounted removable drives
//!     or newly connected phones.
//!   - Deduplicates per physical device key (serial or sysfs devpath) with a cooldown so
//!     multi-partition sticks and USB mode-switching phones never spam multiple toasts.
//! - Real desktop notifications (`org.freedesktop.Notifications` / `notify-send`) are
//!   strictly refused inside automation, test harnesses, or unit tests.

use crate::{dbus_ops, gate, removable};
use nfua_common_rs::{i18n, paths};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Per-device deduplication cooldown so multi-partition sticks or USB mode-switch
/// re-enumerations never fire multiple toasts in rapid succession.
pub const DEFAULT_COOLDOWN: Duration = Duration::from_secs(10);

/// Slow fallback poll interval used ONLY if `NETLINK_KOBJECT_UEVENT` socket creation fails
/// (e.g. inside a restricted sandbox). Normally `poll(2)` blocks with `timeout = -1`.
const FALLBACK_POLL_TIMEOUT_MS: i32 = 10_000;

/// Notification ready to be presented to the desktop notification daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotplugToast {
    pub app_name: &'static str,
    pub icon: &'static str,
    pub title: String,
    pub body: String,
    pub device_key: String,
}

/// Snapshot entry for a mounted removable USB drive or SD card partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedDriveEvent {
    /// Physical device deduplication key (USB serial or parent block device path).
    pub device_key: String,
    /// Human-friendly volume label (falls back to drive vendor/model or `"USB Drive"`).
    pub label: String,
    /// Formatted drive capacity, e.g. `"32 GB"`.
    pub size_text: String,
    /// Mount point path, e.g. `"/run/media/user/MY STICK"`.
    pub mount_point: String,
}

/// Snapshot entry for a plugged-in USB phone / media-transfer device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbPhoneDevice {
    /// Stable deduplication key (USB serial if available, else sysfs bus-port path).
    pub device_key: String,
    /// Vendor ID (lowercase 4 hex digits).
    pub vendor_id: String,
    /// Product ID (lowercase 4 hex digits).
    pub product_id: String,
    /// Optional product name from sysfs.
    pub product_name: String,
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Walk upward from a canonical block sysfs path looking for a USB `serial` file so
/// multiple partitions on the same stick share one physical device key.
fn usb_serial_for_block(root: &Path, dev_name: &str) -> Option<String> {
    let link = root.join("sys/block").join(dev_name);
    let canon = fs::canonicalize(&link).ok()?;
    let mut cur = canon.as_path();
    for _ in 0..8 {
        let serial_path = cur.join("serial");
        let vid_path = cur.join("idVendor");
        if vid_path.is_file() {
            let serial = read_trimmed(&serial_path);
            if !serial.is_empty() {
                let vid = read_trimmed(&vid_path).to_ascii_lowercase();
                let pid = read_trimmed(&cur.join("idProduct")).to_ascii_lowercase();
                return Some(format!("usb:{vid}:{pid}:{serial}"));
            }
            if let Some(dir_name) = cur.file_name().and_then(|n| n.to_str()) {
                return Some(format!("usb-path:{dir_name}"));
            }
        }
        cur = cur.parent()?;
    }
    None
}

fn is_system_mount(mp: &str) -> bool {
    const EXACT: &[&str] = &["/", "/home", "/usr", "/var", "/etc", "/opt", "/srv", "/root", "/efi"];
    EXACT.contains(&mp) || mp == "/boot" || mp.starts_with("/boot/")
}

/// Scan mounted removable USB drives (and removable SD cards on `mmcblk*`) under `root`.
/// Reads `/proc/mounts`, `/proc/swaps`, `/dev/disk/by-label`, and `/sys/block` once.
pub fn scan_mounted_drives_in(root: &Path) -> Vec<MountedDriveEvent> {
    let Some(snap) = removable::scan_with_tables_in(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for drive in &snap.drives {
        let size_text = removable::capacity_label(drive.size_bytes);
        let device_key = usb_serial_for_block(root, &drive.dev_name)
            .unwrap_or_else(|| format!("block:{}", drive.dev_path));
        for part in &drive.partitions {
            for mp in &part.mount_points {
                let label = if !part.label.is_empty() {
                    part.label.clone()
                } else if !drive.name.is_empty() {
                    drive.name.clone()
                } else {
                    "USB Drive".to_string()
                };
                out.push(MountedDriveEvent {
                    device_key: device_key.clone(),
                    label,
                    size_text: size_text.clone(),
                    mount_point: mp.clone(),
                });
            }
        }
    }

    // Also include removable SD cards (mmcblk* with device/type starting with "SD")
    // reusing the already-loaded mount/swap/label/block tables.
    let sys_block = root.join("sys/block");
    for name in &snap.block_names {
        if !name.starts_with("mmcblk") || name.contains("boot") || name.contains("rpmb") {
            continue;
        }
        let dir = sys_block.join(name);
        let card_type = read_trimmed(&dir.join("device/type"));
        if !card_type.to_ascii_uppercase().starts_with("SD") {
            continue;
        }
        let sectors: u64 = read_trimmed(&dir.join("size")).parse().unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let size_text = removable::capacity_label(sectors.saturating_mul(512));
        let card_name = {
            let n = read_trimmed(&dir.join("device/name"));
            if n.is_empty() { "SD Card".to_string() } else { n }
        };
        let cid = read_trimmed(&dir.join("device/cid"));
        let device_key = if !cid.is_empty() {
            format!("mmc:{cid}")
        } else {
            format!("block:/dev/{name}")
        };

        let mut part_names: Vec<String> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|p| p.starts_with(name.as_str()) && dir.join(p).join("partition").exists())
            .collect();
        part_names.sort();

        // Reject entire SD card if any partition is a system mount or swap.
        let mut system_card = false;
        let mut found_parts: Vec<(String, String)> = Vec::new();
        for p in &part_names {
            let dev_path = format!("/dev/{p}");
            if snap.swaps.contains(&dev_path) {
                system_card = true;
                break;
            }
            if let Some(mps) = snap.mounts.get(&dev_path) {
                if mps.iter().any(|m| is_system_mount(m)) {
                    system_card = true;
                    break;
                }
                for mp in mps {
                    let lbl = snap.labels.get(p).cloned().unwrap_or_else(|| card_name.clone());
                    found_parts.push((lbl, mp.clone()));
                }
            }
        }
        if !system_card {
            for (label, mount_point) in found_parts {
                out.push(MountedDriveEvent {
                    device_key: device_key.clone(),
                    label,
                    size_text: size_text.clone(),
                    mount_point,
                });
            }
        }
    }

    out
}

/// True if an Apple (`05ac`) USB device is an iPhone / iPad / iPod (excludes Apple HID keyboards/mice).
fn is_apple_mobile_device(product_id: &str, product_name: &str, iface_dirs: &[PathBuf]) -> bool {
    let pid_lc = product_id.to_ascii_lowercase();
    let prod_lc = product_name.to_ascii_lowercase();
    if prod_lc.contains("iphone") || prod_lc.contains("ipad") || prod_lc.contains("ipod") {
        return true;
    }
    // Apple mobile USB PIDs: 0x1290..=0x12bf (iPhone/iPad/iPod family)
    if let Ok(pid_num) = u16::from_str_radix(&pid_lc, 16) {
        if (0x1290..=0x12bf).contains(&pid_num) {
            return true;
        }
    }
    // Check for usbmux (ff/fe/02) or Still Image PTP (06/01/01)
    iface_dirs.iter().any(|d| {
        let cls = read_trimmed(&d.join("bInterfaceClass")).to_ascii_lowercase();
        let sub = read_trimmed(&d.join("bInterfaceSubClass")).to_ascii_lowercase();
        let proto = read_trimmed(&d.join("bInterfaceProtocol")).to_ascii_lowercase();
        (cls == "06" && sub == "01" && proto == "01")
            || (cls == "ff" && sub == "fe" && proto == "02")
    })
}

/// True if a USB interface directory advertises Still Image/PTP (`06/01/01`), MTP, or ADB.
fn is_phone_interface(iface_dir: &Path) -> bool {
    let cls = read_trimmed(&iface_dir.join("bInterfaceClass")).to_ascii_lowercase();
    let sub = read_trimmed(&iface_dir.join("bInterfaceSubClass")).to_ascii_lowercase();
    let proto = read_trimmed(&iface_dir.join("bInterfaceProtocol")).to_ascii_lowercase();

    // Still Image / PTP / MTP standard USB class
    if cls == "06" && sub == "01" && proto == "01" {
        return true;
    }

    // Android ADB standard vendor-specific interface (ff/42/01)
    if cls == "ff" && sub == "42" && proto == "01" {
        return true;
    }

    // Vendor interface string containing MTP, ADB, or PTP (case-insensitive)
    let iface_str = read_trimmed(&iface_dir.join("interface")).to_ascii_lowercase();
    !iface_str.is_empty()
        && (iface_str.contains("mtp") || iface_str.contains("adb") || iface_str.contains("ptp"))
}

/// Scan `<root>/sys/bus/usb/devices/*` for connected MTP / PTP / Android / Apple mobile devices.
pub fn scan_usb_phones_in(root: &Path) -> Vec<UsbPhoneDevice> {
    let usb_dir = root.join("sys/bus/usb/devices");
    let Ok(rd) = fs::read_dir(&usb_dir) else {
        return Vec::new();
    };

    let mut entries: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();

    // Index interface directories (`1-2:1.0` -> parent `1-2`) from both flat usb_dir
    // and nested subdirectories under the device dir itself.
    let mut flat_ifaces: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for name in &entries {
        if let Some((parent, _)) = name.split_once(':') {
            flat_ifaces
                .entry(parent.to_string())
                .or_default()
                .push(usb_dir.join(name));
        }
    }

    let mut out = Vec::new();
    for name in &entries {
        // Skip interface entries and root hubs (`usb1`, `usb2`, ...).
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let dev_dir = usb_dir.join(name);
        let vid = read_trimmed(&dev_dir.join("idVendor")).to_ascii_lowercase();
        let pid = read_trimmed(&dev_dir.join("idProduct")).to_ascii_lowercase();
        if vid.is_empty() || pid.is_empty() {
            continue;
        }

        let mut iface_dirs = flat_ifaces.remove(name).unwrap_or_default();
        if let Ok(sub_rd) = fs::read_dir(&dev_dir) {
            for ent in sub_rd.flatten() {
                let sname = ent.file_name().to_string_lossy().into_owned();
                if sname.contains(':') {
                    let p = ent.path();
                    if !iface_dirs.contains(&p) {
                        iface_dirs.push(p);
                    }
                }
            }
        }
        iface_dirs.sort();

        let product_name = read_trimmed(&dev_dir.join("product"));
        let is_phone = iface_dirs.iter().any(|d| is_phone_interface(d))
            || (vid == "05ac" && is_apple_mobile_device(&pid, &product_name, &iface_dirs));

        if !is_phone {
            continue;
        }

        let serial = read_trimmed(&dev_dir.join("serial"));
        let device_key = if !serial.is_empty() {
            format!("phone:{vid}:{pid}:{serial}")
        } else {
            format!("phone-path:{name}")
        };

        out.push(UsbPhoneDevice {
            device_key,
            vendor_id: vid,
            product_id: pid,
            product_name,
        });
    }

    out
}

/// Format a crisp toast for a newly mounted removable USB drive / SD card.
pub fn format_usb_drive_toast(ev: &MountedDriveEvent) -> HotplugToast {
    let label = if ev.label.trim().is_empty() {
        "USB Drive"
    } else {
        ev.label.trim()
    };
    let body = if ev.size_text.is_empty() {
        format!("{label} mounted at {}", ev.mount_point)
    } else {
        format!("{label} ({}) mounted at {}", ev.size_text, ev.mount_point)
    };
    HotplugToast {
        app_name: "Devices",
        icon: "drive-removable-media",
        title: "USB Drive Connected".to_string(),
        body,
        device_key: ev.device_key.clone(),
    }
}

/// Format a crisp toast for a newly connected MTP / Android / Apple mobile device.
pub fn format_phone_toast(phone: &UsbPhoneDevice) -> HotplugToast {
    HotplugToast {
        app_name: "Devices",
        icon: "phone",
        title: "Phone Connected".to_string(),
        body: "Tap 'File Transfer' on your phone to browse photos and files.".to_string(),
        device_key: phone.device_key.clone(),
    }
}

/// Snapshot of a connected USB printer (USB interface class `07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbPrinterDevice {
    pub device_key: String,
    pub product_name: String,
}

/// Scan `<root>/sys/bus/usb/devices/*` for USB printers (interface class `07`).
pub fn scan_usb_printers_in(root: &Path) -> Vec<UsbPrinterDevice> {
    let usb_root = root.join("sys/bus/usb/devices");
    let Ok(rd) = fs::read_dir(&usb_root) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut out = Vec::new();
    for ent in entries {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with("usb") || name.contains(':') {
            continue;
        }
        let dev_dir = ent.path();
        let vid = read_trimmed(&dev_dir.join("idVendor")).to_ascii_lowercase();
        let pid = read_trimmed(&dev_dir.join("idProduct")).to_ascii_lowercase();
        if vid.is_empty() || pid.is_empty() {
            continue;
        }
        let mut is_printer = read_trimmed(&dev_dir.join("bDeviceClass")) == "07";
        if !is_printer {
            let prefix = format!("{name}:");
            if let Ok(ird) = fs::read_dir(&dev_dir) {
                for ient in ird.flatten() {
                    let iname = ient.file_name().to_string_lossy().into_owned();
                    if iname.starts_with(&prefix)
                        && read_trimmed(&ient.path().join("bInterfaceClass")) == "07"
                    {
                        is_printer = true;
                        break;
                    }
                }
            }
        }
        if !is_printer {
            continue;
        }
        let manufacturer = read_trimmed(&dev_dir.join("manufacturer"));
        let product = read_trimmed(&dev_dir.join("product"));
        let product_name = if !product.is_empty() {
            if !manufacturer.is_empty()
                && !product.to_ascii_lowercase().starts_with(&manufacturer.to_ascii_lowercase())
            {
                format!("{manufacturer} {product}")
            } else {
                product
            }
        } else if !manufacturer.is_empty() {
            format!("{manufacturer} Printer")
        } else {
            "USB Printer".to_string()
        };
        let serial = read_trimmed(&dev_dir.join("serial"));
        let device_key = if !serial.is_empty() {
            format!("printer:{vid}:{pid}:{serial}")
        } else {
            format!("printer-path:{name}")
        };
        out.push(UsbPrinterDevice {
            device_key,
            product_name,
        });
    }
    out
}

/// Format a crisp toast for a newly connected USB printer.
pub fn format_printer_toast(printer: &UsbPrinterDevice) -> HotplugToast {
    let model = if printer.product_name.trim().is_empty() {
        "USB Printer"
    } else {
        printer.product_name.trim()
    };
    HotplugToast {
        app_name: "Devices",
        icon: "printer",
        title: "Printer Connected".to_string(),
        body: format!("{model} plugged in — open Devices and Printers to set it up or turn on printing."),
        device_key: printer.device_key.clone(),
    }
}

/// Stateful diff engine for USB storage mounts, phones & USB printers.
///
/// The first [`poll_snapshot`](Self::poll_snapshot) call seeds known devices without emitting
/// any notifications so daemon startup / boot never spams toasts.
#[derive(Debug)]
pub struct HotplugTracker {
    seeded: bool,
    cooldown: Duration,
    /// Currently mounted removable `(device_key, mount_point)` pairs.
    known_mounts: HashSet<(String, String)>,
    /// Currently connected phone `device_key`s.
    known_phones: HashSet<String>,
    /// Currently connected USB printer `device_key`s.
    known_printers: HashSet<String>,
    /// Last notification timestamp per `device_key` (drives, phones, and printers).
    last_notified: HashMap<String, Instant>,
}

impl HotplugTracker {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            seeded: false,
            cooldown,
            known_mounts: HashSet::new(),
            known_phones: HashSet::new(),
            known_printers: HashSet::new(),
            last_notified: HashMap::new(),
        }
    }

    fn cooled_down(&self, now: Instant, key: &str) -> bool {
        self.last_notified
            .get(key)
            .is_none_or(|prev| now.saturating_duration_since(*prev) >= self.cooldown)
    }

    /// Diff the latest mounted removable drives and USB phones against known state.
    pub fn poll_snapshot(
        &mut self,
        now: Instant,
        drives: &[MountedDriveEvent],
        phones: &[UsbPhoneDevice],
    ) -> Vec<HotplugToast> {
        self.poll_snapshot_all(now, drives, phones, &[])
    }

    /// Diff the latest mounted removable drives, USB phones, and USB printers against known state.
    pub fn poll_snapshot_all(
        &mut self,
        now: Instant,
        drives: &[MountedDriveEvent],
        phones: &[UsbPhoneDevice],
        printers: &[UsbPrinterDevice],
    ) -> Vec<HotplugToast> {
        self.poll_partial(now, Some(drives), Some(phones), Some(printers))
    }

    /// Diff whichever device categories were rescanned (`Some`), leaving unscanned (`None`) sets intact.
    pub fn poll_partial(
        &mut self,
        now: Instant,
        drives: Option<&[MountedDriveEvent]>,
        phones: Option<&[UsbPhoneDevice]>,
        printers: Option<&[UsbPrinterDevice]>,
    ) -> Vec<HotplugToast> {
        let cur_mounts = drives.map(|list| {
            list.iter()
                .map(|d| (d.device_key.clone(), d.mount_point.clone()))
                .collect::<HashSet<_>>()
        });
        let cur_phones =
            phones.map(|list| list.iter().map(|p| p.device_key.clone()).collect::<HashSet<_>>());
        let cur_printers =
            printers.map(|list| list.iter().map(|p| p.device_key.clone()).collect::<HashSet<_>>());

        if !self.seeded {
            self.seeded = true;
            if let Some(m) = cur_mounts {
                self.known_mounts = m;
            }
            if let Some(p) = cur_phones {
                self.known_phones = p;
            }
            if let Some(pr) = cur_printers {
                self.known_printers = pr;
            }
            return Vec::new();
        }

        let mut toasts = Vec::new();

        if let Some(drives) = drives {
            for ev in drives {
                let pair = (ev.device_key.clone(), ev.mount_point.clone());
                if !self.known_mounts.contains(&pair) && self.cooled_down(now, &ev.device_key) {
                    self.last_notified.insert(ev.device_key.clone(), now);
                    toasts.push(format_usb_drive_toast(ev));
                }
            }
            if let Some(m) = cur_mounts {
                self.known_mounts = m;
            }
        }

        if let Some(phones) = phones {
            for phone in phones {
                if !self.known_phones.contains(&phone.device_key)
                    && self.cooled_down(now, &phone.device_key)
                {
                    self.last_notified.insert(phone.device_key.clone(), now);
                    toasts.push(format_phone_toast(phone));
                }
            }
            if let Some(p) = cur_phones {
                self.known_phones = p;
            }
        }

        if let Some(printers) = printers {
            for printer in printers {
                if !self.known_printers.contains(&printer.device_key)
                    && self.cooled_down(now, &printer.device_key)
                {
                    self.last_notified.insert(printer.device_key.clone(), now);
                    toasts.push(format_printer_toast(printer));
                }
            }
            if let Some(pr) = cur_printers {
                self.known_printers = pr;
            }
        }

        // Prune stale cooldown records well past expiry to keep memory bounded.
        let prune_after = self.cooldown.saturating_mul(6).max(Duration::from_secs(60));
        self.last_notified
            .retain(|_, t| now.saturating_duration_since(*t) < prune_after);

        toasts
    }
}

/// True when this process is allowed to dispatch real desktop notifications.
pub fn may_notify_live() -> bool {
    !cfg!(test) && !paths::in_automation() && !paths::in_test() && !gate::in_harness()
}

/// Dispatch a hotplug toast via `org.freedesktop.Notifications` (with `notify-send` fallback).
/// Strictly a no-op in automation, test harnesses, or unit tests.
pub fn dispatch_toast(toast: &HotplugToast) -> bool {
    if !may_notify_live() {
        return false;
    }
    let app_name = i18n::tr_dyn(toast.app_name);
    let title = i18n::tr_dyn(&toast.title);
    let body = i18n::tr_dyn(&toast.body);
    if dbus_ops::send_notification_with_icon(
        app_name.as_ref(),
        toast.icon,
        title.as_ref(),
        body.as_ref(),
    ) > 0
    {
        return true;
    }
    let mut cmd = Command::new("notify-send");
    cmd.args([
        "-a",
        app_name.as_ref(),
        "-i",
        toast.icon,
        "--",
        title.as_ref(),
        body.as_ref(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd).is_ok()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct UeventScope {
    block: bool,
    usb: bool,
}

/// Classify a single `NETLINK_KOBJECT_UEVENT` payload by subsystem and action.
fn classify_uevent(buf: &[u8]) -> UeventScope {
    let mut action: Option<&[u8]> = None;
    let mut subsystem: Option<&[u8]> = None;
    for part in buf.split(|&b| b == 0) {
        if let Some(v) = part.strip_prefix(b"ACTION=") {
            action = Some(v);
        } else if let Some(v) = part.strip_prefix(b"SUBSYSTEM=") {
            subsystem = Some(v);
        } else if action.is_none() {
            if let Some(at) = part.iter().position(|&b| b == b'@') {
                action = Some(&part[..at]);
            }
        }
    }
    let mut scope = UeventScope::default();
    match subsystem {
        Some(b"block") => scope.block = true,
        Some(b"usb")
            if matches!(action, Some(b"add" | b"bind" | b"remove")) =>
        {
            scope.usb = true;
        }
        _ => {}
    }
    scope
}

fn open_uevent_socket() -> Option<OwnedFd> {
    // SAFETY: standard non-blocking CLOEXEC netlink kobject uevent socket bound to group 1.
    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_KOBJECT_UEVENT,
        );
        if fd < 0 {
            return None;
        }
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_pid = 0;
        addr.nl_groups = 1;
        if libc::bind(
            fd,
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        ) != 0
        {
            libc::close(fd);
            return None;
        }
        Some(OwnedFd::from_raw_fd(fd))
    }
}

fn drain_uevents(fd: RawFd) -> UeventScope {
    let mut scope = UeventScope::default();
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: reading into valid stack buffer from non-blocking netlink socket.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            break;
        }
        let ev = classify_uevent(&buf[..n as usize]);
        scope.block |= ev.block;
        scope.usb |= ev.usb;
    }
    scope
}

/// Watch `/proc/mounts` and kernel `NETLINK_KOBJECT_UEVENT` until process exit.
/// Only one hotplug watcher runs per user session.
pub fn run() -> i32 {
    if !may_notify_live() {
        return 0;
    }
    let lock = paths::runtime_dir().join("nfua-devices-hotplug.lock");
    let Ok(lk) = OpenOptions::new().create(true).append(true).open(lock) else {
        return 1;
    };
    // SAFETY: valid open file descriptor kept alive for the watcher lifetime.
    if unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return 0;
    }

    let root = Path::new("/");
    let mut tracker = HotplugTracker::new(DEFAULT_COOLDOWN);
    // Initial seed: never spam toasts for already-mounted drives, phones, or USB printers.
    let init_drives = scan_mounted_drives_in(root);
    let init_phones = scan_usb_phones_in(root);
    let init_printers = scan_usb_printers_in(root);
    let _ = tracker.poll_snapshot_all(Instant::now(), &init_drives, &init_phones, &init_printers);

    let mounts_file = File::open("/proc/mounts").ok();
    let uevent_fd = open_uevent_socket();
    let poll_timeout_ms = if uevent_fd.is_some() {
        -1
    } else {
        FALLBACK_POLL_TIMEOUT_MS
    };

    loop {
        let mut pfds = [
            libc::pollfd { fd: -1, events: 0, revents: 0 },
            libc::pollfd { fd: -1, events: 0, revents: 0 },
        ];
        let mut nfds = 0usize;
        let mounts_idx = mounts_file.as_ref().map(|f| {
            let idx = nfds;
            pfds[idx] = libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLPRI | libc::POLLERR,
                revents: 0,
            };
            nfds += 1;
            idx
        });
        let uevent_idx = uevent_fd.as_ref().map(|u| {
            let idx = nfds;
            pfds[idx] = libc::pollfd {
                fd: u.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
            idx
        });

        let (mut scan_mounts, mut scan_usb) = (false, false);
        if nfds > 0 {
            // SAFETY: valid pollfd array of length `nfds` with open descriptors.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, poll_timeout_ms) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }
            if rc == 0 {
                // Only reached in the slow 10 s fallback when netlink socket creation failed.
                scan_mounts = true;
                scan_usb = true;
            } else {
                if mounts_idx.is_some_and(|i| pfds[i].revents & (libc::POLLPRI | libc::POLLERR) != 0)
                {
                    scan_mounts = true;
                }
                if uevent_idx.is_some_and(|i| pfds[i].revents & libc::POLLIN != 0) {
                    if let Some(ref u) = uevent_fd {
                        let scope = drain_uevents(u.as_raw_fd());
                        scan_mounts |= scope.block;
                        scan_usb |= scope.usb;
                    }
                }
            }
        } else {
            thread::sleep(Duration::from_millis(FALLBACK_POLL_TIMEOUT_MS as u64));
            scan_mounts = true;
            scan_usb = true;
        }

        if !scan_mounts && !scan_usb {
            continue;
        }

        let drives = scan_mounts.then(|| scan_mounted_drives_in(root));
        let (phones, printers) = if scan_usb {
            (Some(scan_usb_phones_in(root)), Some(scan_usb_printers_in(root)))
        } else {
            (None, None)
        };
        let toasts = tracker.poll_partial(
            Instant::now(),
            drives.as_deref(),
            phones.as_deref(),
            printers.as_deref(),
        );
        for toast in &toasts {
            let _ = dispatch_toast(toast);
        }
    }
}

/// Spawn the hotplug notification thread inside a resident `nfua-devicesd` daemon.
pub fn spawn() {
    if !may_notify_live() {
        return;
    }
    let _ = thread::Builder::new()
        .name("hotplug-toast".into())
        .spawn(run);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::removable::fixture::Machine;
    use std::os::unix::fs::symlink;

    const USB_BUS: &str = "pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0/host6/target6:0:0/6:0:0:0";
    const STICK_32G: u64 = 60_063_744;

    fn add_usb_device(
        root: &Path,
        dev_name: &str,
        vid: &str,
        pid: &str,
        serial: &str,
        product: &str,
        ifaces: &[(&str, &str, &str, &str)],
    ) {
        let base = root.join("sys/bus/usb/devices").join(dev_name);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("idVendor"), format!("{vid}\n")).unwrap();
        fs::write(base.join("idProduct"), format!("{pid}\n")).unwrap();
        if !serial.is_empty() {
            fs::write(base.join("serial"), format!("{serial}\n")).unwrap();
        }
        if !product.is_empty() {
            fs::write(base.join("product"), format!("{product}\n")).unwrap();
        }
        for (idx, (cls, sub, proto, name)) in ifaces.iter().enumerate() {
            let idir = base.join(format!("{dev_name}:1.{idx}"));
            fs::create_dir_all(&idir).unwrap();
            fs::write(idir.join("bInterfaceClass"), format!("{cls}\n")).unwrap();
            fs::write(idir.join("bInterfaceSubClass"), format!("{sub}\n")).unwrap();
            fs::write(idir.join("bInterfaceProtocol"), format!("{proto}\n")).unwrap();
            if !name.is_empty() {
                fs::write(idir.join("interface"), format!("{name}\n")).unwrap();
            }
        }
    }

    #[test]
    fn test_usb_mount_and_phone_formatting_and_no_initial_boot_spam() {
        let m = Machine::new();
        m.disk(USB_BUS, "sde", true, STICK_32G, &["sde1"]);
        m.mounts("/dev/sde1 /run/media/user/BACKUP vfat rw 0 0\n");
        symlink("../../sde1", m.0.join("dev/disk/by-label/BACKUP")).unwrap();

        add_usb_device(
            &m.0,
            "1-3",
            "18d1",
            "4ee1",
            "PIXEL123",
            "Pixel Phone",
            &[("06", "01", "01", "MTP")],
        );

        let now = Instant::now();
        let mut tracker = HotplugTracker::new(Duration::from_secs(10));

        // Initial daemon seed MUST produce zero toasts (no boot spam).
        let initial_drives = scan_mounted_drives_in(&m.0);
        let initial_phones = scan_usb_phones_in(&m.0);
        assert_eq!(initial_drives.len(), 1);
        assert_eq!(initial_phones.len(), 1);
        let first = tracker.poll_snapshot(now, &initial_drives, &initial_phones);
        assert!(first.is_empty(), "initial seed must never spam toasts");

        // Plug in a second USB stick and an Apple iPhone after startup.
        m.disk(
            "pci0000:00/0000:00:14.0/usb1/1-4/1-4:1.0/host7/target7:0:0/7:0:0:0",
            "sdf",
            true,
            STICK_32G,
            &["sdf1"],
        );
        m.mounts(
            "/dev/sde1 /run/media/user/BACKUP vfat rw 0 0\n\
             /dev/sdf1 /run/media/user/PHOTOS vfat rw 0 0\n",
        );
        symlink("../../sdf1", m.0.join("dev/disk/by-label/PHOTOS")).unwrap();

        add_usb_device(
            &m.0,
            "1-5",
            "05ac",
            "12a8",
            "APPLE999",
            "iPhone",
            &[("06", "01", "01", "PTP"), ("ff", "fe", "02", "usbmux")],
        );

        // Also add an Apple USB keyboard (`05ac`, HID class `03`) — must NOT trigger phone toast.
        add_usb_device(
            &m.0,
            "1-6",
            "05ac",
            "024f",
            "KBD1",
            "Aluminum Keyboard",
            &[("03", "01", "01", "HID")],
        );

        let t1 = now + Duration::from_secs(2);
        let drives_t1 = scan_mounted_drives_in(&m.0);
        let phones_t1 = scan_usb_phones_in(&m.0);
        assert_eq!(phones_t1.len(), 2, "only MTP phone + iPhone, not HID keyboard");

        let toasts = tracker.poll_snapshot(t1, &drives_t1, &phones_t1);
        assert_eq!(toasts.len(), 2);

        let drive_toast = toasts.iter().find(|t| t.title == "USB Drive Connected").unwrap();
        assert_eq!(drive_toast.app_name, "Devices");
        assert_eq!(drive_toast.icon, "drive-removable-media");
        assert_eq!(drive_toast.body, "PHOTOS (32 GB) mounted at /run/media/user/PHOTOS");

        let phone_toast = toasts.iter().find(|t| t.title == "Phone Connected").unwrap();
        assert_eq!(phone_toast.app_name, "Devices");
        assert_eq!(phone_toast.icon, "phone");
        assert_eq!(
            phone_toast.body,
            "Tap 'File Transfer' on your phone to browse photos and files."
        );
    }

    #[test]
    fn test_multipartition_usb_stick_deduplicates_within_cooldown() {
        let m = Machine::new();
        // Give the USB device a real sysfs serial so all partitions share the same key.
        let usb_dev_dir = m.0.join("sys/devices/pci0000:00/0000:00:14.0/usb1/1-2");
        fs::create_dir_all(&usb_dev_dir).unwrap();
        fs::write(usb_dev_dir.join("idVendor"), "0781\n").unwrap();
        fs::write(usb_dev_dir.join("idProduct"), "5583\n").unwrap();
        fs::write(usb_dev_dir.join("serial"), "STICK-SER-42\n").unwrap();

        let now = Instant::now();
        let mut tracker = HotplugTracker::new(Duration::from_secs(10));
        // Empty seed
        assert!(tracker.poll_snapshot(now, &[], &[]).is_empty());

        // Stick with 3 partitions mounts all 3 at once: only ONE toast may fire!
        m.disk(USB_BUS, "sde", true, STICK_32G, &["sde1", "sde2", "sde3"]);
        m.mounts(
            "/dev/sde1 /run/media/user/PART1 vfat rw 0 0\n\
             /dev/sde2 /run/media/user/PART2 ext4 rw 0 0\n\
             /dev/sde3 /run/media/user/PART3 exfat rw 0 0\n",
        );
        symlink("../../sde1", m.0.join("dev/disk/by-label/PART1")).unwrap();
        symlink("../../sde2", m.0.join("dev/disk/by-label/PART2")).unwrap();
        symlink("../../sde3", m.0.join("dev/disk/by-label/PART3")).unwrap();

        let drives = scan_mounted_drives_in(&m.0);
        assert_eq!(drives.len(), 3);
        assert_eq!(drives[0].device_key, "usb:0781:5583:STICK-SER-42");
        assert_eq!(drives[1].device_key, drives[0].device_key);
        assert_eq!(drives[2].device_key, drives[0].device_key);

        let t1 = now + Duration::from_secs(1);
        let toasts = tracker.poll_snapshot(t1, &drives, &[]);
        assert_eq!(toasts.len(), 1, "multi-partition stick must emit only 1 toast");
        assert_eq!(toasts[0].title, "USB Drive Connected");
        assert!(toasts[0].body.contains("PART1 (32 GB) mounted at /run/media/user/PART1"));

        // Rapid unmount + remount within cooldown is suppressed.
        let t2 = t1 + Duration::from_secs(2);
        assert!(tracker.poll_snapshot(t2, &[], &[]).is_empty());
        let t3 = t1 + Duration::from_secs(4);
        assert!(
            tracker.poll_snapshot(t3, &drives, &[]).is_empty(),
            "re-mount inside cooldown must not spam"
        );

        // Unmount and re-plug AFTER cooldown fires cleanly again.
        let t4 = t1 + Duration::from_secs(11);
        assert!(tracker.poll_snapshot(t4, &[], &[]).is_empty());
        let t5 = t1 + Duration::from_secs(12);
        let again = tracker.poll_snapshot(t5, &drives, &[]);
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn test_adb_and_mtp_interface_strings_detected_and_dispatch_guarded() {
        let m = Machine::new();
        add_usb_device(
            &m.0,
            "2-1",
            "04e8",
            "6860",
            "GALAXY77",
            "Android Phone",
            &[("ff", "ff", "00", "Android MTP Interface")],
        );
        add_usb_device(
            &m.0,
            "2-2",
            "18d1",
            "4ee7",
            "ADB88",
            "Debug Phone",
            &[("ff", "42", "01", "ADB Interface")],
        );
        let phones = scan_usb_phones_in(&m.0);
        assert_eq!(phones.len(), 2);
        assert!(!may_notify_live(), "unit tests must never dispatch live notifications");
        let toast = format_phone_toast(&phones[0]);
        assert!(!dispatch_toast(&toast));
    }

    #[test]
    fn test_uevent_classification_filters_block_and_usb_actions() {
        assert_eq!(
            classify_uevent(b"add@/devices/pci/block/sde1\0ACTION=add\0SUBSYSTEM=block\0"),
            UeventScope { block: true, usb: false }
        );
        assert_eq!(
            classify_uevent(b"change@/devices/pci/block/sde\0ACTION=change\0SUBSYSTEM=block\0"),
            UeventScope { block: true, usb: false }
        );
        for act in ["add", "bind", "remove"] {
            let msg = format!("{act}@/devices/pci/usb1/1-2\0ACTION={act}\0SUBSYSTEM=usb\0");
            assert_eq!(
                classify_uevent(msg.as_bytes()),
                UeventScope { block: false, usb: true },
                "usb {act} must trigger usb scan"
            );
        }
        assert_eq!(
            classify_uevent(b"change@/devices/pci/usb1/1-2\0ACTION=change\0SUBSYSTEM=usb\0"),
            UeventScope::default(),
            "usb change must not trigger usb scan"
        );
        assert_eq!(
            classify_uevent(b"change@/devices/LNXSYSTM/power_supply/BAT0\0ACTION=change\0SUBSYSTEM=power_supply\0"),
            UeventScope::default(),
            "unrelated subsystem uevents must be ignored"
        );
    }

    #[test]
    fn test_partial_poll_preserves_unscanned_categories() {
        let now = Instant::now();
        let drive = MountedDriveEvent {
            device_key: "usb:0781:5583:SER1".into(),
            label: "STICK".into(),
            size_text: "32 GB".into(),
            mount_point: "/run/media/user/STICK".into(),
        };
        let phone = UsbPhoneDevice {
            device_key: "phone:18d1:4ee1:PIX1".into(),
            vendor_id: "18d1".into(),
            product_id: "4ee1".into(),
            product_name: "Pixel".into(),
        };
        let printer = UsbPrinterDevice {
            device_key: "printer:03f0:1234:PR1".into(),
            product_name: "HP LaserJet".into(),
        };

        let mut tracker = HotplugTracker::new(Duration::from_secs(10));
        assert!(tracker
            .poll_snapshot_all(now, std::slice::from_ref(&drive), std::slice::from_ref(&phone), std::slice::from_ref(&printer))
            .is_empty());

        // Drive-only scan must not wipe known phones/printers.
        let t1 = now + Duration::from_secs(20);
        assert!(tracker.poll_partial(t1, Some(&[]), None, None).is_empty());
        // Subsequent USB-only scan with existing phone & printer must emit zero duplicate toasts.
        let t2 = now + Duration::from_secs(25);
        assert!(tracker
            .poll_partial(t2, None, Some(std::slice::from_ref(&phone)), Some(std::slice::from_ref(&printer)))
            .is_empty());
        // Re-mounting drive after cooldown fires only the drive toast.
        let t3 = now + Duration::from_secs(30);
        let toasts = tracker.poll_partial(t3, Some(std::slice::from_ref(&drive)), None, None);
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].device_key, drive.device_key);
    }
}
