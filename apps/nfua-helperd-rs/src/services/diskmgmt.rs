//! `io.github.nfuaos.DiskMgmt1`: look at an NTFS volume, choose its driver, mount a volume at start-up.
//!
//! Nothing here mounts, formats or writes a disk. Volumes fall in three tiers:
//!
//! * `system`: the drive this system runs from (`/`, the boot folders, its ESP) or active swap. No
//!   start-up mount can be added there, and what `/etc/fstab` says about them is never changed.
//! * `bootable`: a drive with an ESP that this system does not run from: another system may live
//!   there. Allowed; the clients show the red warning, the state tells them the tier.
//! * `data`: everything else.

use super::{args, brief, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Kind, Result};
use crate::hash::sha256_hex;
use crate::runner::{Runner, Tool};
use crate::safety::{self, Mount};
use crate::{ntfs, read_optional, store, Config};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zbus::message::Body;

const READ: &str = "io.github.nfuaos.diskmgmt.read";
const DRIVER: &str = "io.github.nfuaos.diskmgmt.ntfs-driver";
const FSTAB_ACTION: &str = "io.github.nfuaos.diskmgmt.fstab";

const METHODS: &[Method] = &[
    method("ProbeNtfs", &[("device", "s")], &[("state", "s")]),
    method("GetNtfsDriver", &[], &[("state", "s")]),
    method("SetNtfsDriver", &[("driver", "s"), ("base", "s")], &[("result", "s")]),
    method("GetFstabAutomount", &[("uuid", "s")], &[("state", "s")]),
    method(
        "SetFstabAutomount",
        &[("uuid", "s"), ("mountpoint", "s"), ("enabled", "b"), ("base", "s")],
        &[("result", "s")],
    ),
];

pub static INFO: Info = Info {
    key: "diskmgmt",
    iface: "io.github.nfuaos.DiskMgmt1",
    path: "/io/github/nfuaos/DiskMgmt1",
    state_dir: "nfua-diskmgmt",
    methods: METHODS,
    signals: super::CHANGED,
    properties: &[],
};

const MOUNT_OPTIONS: &str = "/etc/udisks2/mount_options.conf";
const FSTAB: &str = "/etc/fstab";
const FSTAB_BACKUPS: &str = "/var/backups/nfua-diskmgmt";
const KEEP_BACKUPS: usize = 20;
const MOUNT_DIR: &str = "/mnt/nfua-disks";
const OPTIONS: &str = "nofail,nosuid,nodev,x-systemd.device-timeout=5s,x-gvfs-show";
const CRITICAL_MOUNTS: &[&str] = &[
    "/", "/boot", "/boot/efi", "/efi", "/usr", "/var", "/home", "/opt", "/srv", "/tmp", "/root", "/proc", "/sys",
    "/dev", "/run", "/snap", "/nix",
];
/// Partition type of an ESP.
const ESP: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}

/// The kernel names of disks and partitions, and device-mapper names. Never another path.
fn check_device(d: &str) -> Result<()> {
    let name = d.strip_prefix("/dev/").unwrap_or("");
    let mapper = name.strip_prefix("mapper/");
    let word = mapper.unwrap_or(name);
    let plain = (1..=120).contains(&word.len())
        && !word.contains("..")
        && word.bytes().all(|b| b.is_ascii_alphanumeric() || (mapper.is_some() && b"_.+-".contains(&b)) || b == b'-');
    let known = ["sd", "nvme", "mmcblk", "vd", "xvd", "hd", "dm-", "loop"].iter().any(|p| {
        word.strip_prefix(p).is_some_and(|r| !r.is_empty() && !r.starts_with('-'))
    });
    if plain && (mapper.is_some() || known) {
        Ok(())
    } else {
        invalid(format!("not a disk device name: {:?}", brief(d)))
    }
}

fn check_uuid(u: &str) -> Result<()> {
    let ok = (1..=128).contains(&u.len())
        && !u.starts_with('-')
        && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && u.bytes().any(|b| b.is_ascii_alphanumeric());
    if ok { Ok(()) } else { invalid(format!("not a volume id: {:?}", brief(u))) }
}

/// One folder directly below `MOUNT_DIR`.
fn check_mountpoint(m: &str) -> Result<()> {
    let slug = m.strip_prefix(MOUNT_DIR).and_then(|r| r.strip_prefix('/')).unwrap_or("");
    let ok = (1..=128).contains(&slug.len())
        && slug.as_bytes()[0].is_ascii_alphanumeric()
        && !slug.contains("..")
        && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok { Ok(()) } else { invalid(format!("the mount point must be one plain folder in {MOUNT_DIR}")) }
}

// ---------------------------------------------------------------------------------------------
// The driver udisks uses
// ---------------------------------------------------------------------------------------------

const DRIVERS: &[(&str, &str)] = &[("ntfs3", "ntfs_drivers=ntfs3,ntfs"), ("ntfs-3g", "ntfs_drivers=ntfs,ntfs3")];
const HEAD: &str = "# Written by nfua-diskmgmt (Disk Management > Action > NTFS Driver). udisks reads it at every\n\
                    # mount. Remove this file to go back to udisks' built-in order (ntfs3 first).\n";

/// The value of an active `ntfs_drivers=` line.
fn driver_line(l: &str) -> Option<&str> {
    let (k, v) = l.split_once('=')?;
    (k.trim() == "ntfs_drivers").then(|| v.trim())
}

fn section(l: &str) -> Option<&str> {
    l.trim().strip_prefix('[')?.strip_suffix(']').map(str::trim)
}

/// Active driver lines of `[defaults]`, by line number.
fn driver_lines(text: &str) -> Vec<(usize, &str)> {
    let mut here = false;
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            if let Some(s) = section(l) {
                here = s == "defaults";
            }
            driver_line(l).filter(|_| here).map(|v| (i, v))
        })
        .collect()
}

fn read_driver(text: &str) -> &'static str {
    let first = driver_lines(text).first().map(|l| l.1.split(',').next().unwrap_or("").trim().to_string());
    match first.as_deref() {
        Some("ntfs" | "ntfs-3g" | "fuseblk") => "ntfs-3g",
        _ => "ntfs3",
    }
}

/// The new text of the file; `None` = the file should not exist.
fn edit_driver(old: Option<&str>, driver: &str, line: &str) -> Option<String> {
    let ours = format!("{HEAD}[defaults]\n{}\n", DRIVERS[1].1);
    let Some(text) = old.filter(|t| !t.is_empty()) else {
        return (driver != "ntfs3").then_some(ours);
    };
    if driver == "ntfs3" && text == ours {
        return None;
    }
    let set = driver_lines(text);
    let mut out: Vec<String> = Vec::new();
    let (mut here, mut after) = (false, None);
    for (i, l) in text.lines().enumerate() {
        if let Some(s) = section(l) {
            here = s == "defaults";
        }
        match set.iter().position(|x| x.0 == i) {
            Some(0) => out.push(line.into()),
            Some(_) => continue,
            None => out.push(l.into()),
        }
        if here && !l.trim().is_empty() {
            after = Some(out.len());
        }
    }
    if set.is_empty() {
        match after {
            Some(n) => out.insert(n, line.into()),
            None => {
                out.splice(0..0, ["[defaults]".into(), line.into(), String::new()]);
            }
        }
    }
    Some(out.join("\n").trim_end_matches('\n').to_string() + "\n")
}

// ---------------------------------------------------------------------------------------------
// /etc/fstab
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    source: String,
    dir: String,
    fstype: String,
    options: String,
    freq: String,
    pass: String,
}

impl Entry {
    fn json(&self) -> Value {
        json!({
            "fsname": self.source, "dir": self.dir, "fstype": self.fstype, "opts": self.options,
            "freq": self.freq, "passno": self.pass,
        })
    }
    fn is(&self, uuid: &str) -> bool {
        let src = self.source.trim().trim_matches(['"', '\'']);
        src.split_once('=')
            .is_some_and(|(k, v)| k.eq_ignore_ascii_case("UUID") && v.trim_matches(['"', '\'']).eq_ignore_ascii_case(uuid))
            || src
                .strip_prefix("/dev/disk/by-uuid/")
                .is_some_and(|u| u.eq_ignore_ascii_case(uuid))
    }
    fn critical(&self) -> bool {
        self.fstype == "swap" || ["swap", "none"].contains(&self.dir.as_str()) || CRITICAL_MOUNTS.contains(&self.dir.as_str())
    }
    fn ours(&self) -> bool {
        self.dir.strip_prefix(MOUNT_DIR).is_some_and(|r| r.starts_with('/'))
    }
}

/// Lines with their ends; an entry where the line has one, an error where it has a broken one.
type Row<'a> = (&'a str, Option<std::result::Result<Entry, String>>);

fn parse_fstab(text: &str) -> Vec<Row<'_>> {
    text.split_inclusive('\n')
        .map(|raw| {
            // Strip full-line and trailing `#` comments before counting fields.
            let l = raw.split('#').next().unwrap_or("").trim();
            if l.is_empty() {
                return (raw, None);
            }
            let f: Vec<&str> = l.split_whitespace().collect();
            if !(2..=6).contains(&f.len()) {
                return (raw, Some(Err(format!("a line with {} fields", f.len()))));
            }
            let get = |i: usize, other: &str| f.get(i).copied().unwrap_or(other).to_string();
            (raw, Some(Ok(Entry {
                source: safety::unescape(f[0]),
                dir: safety::unescape(f[1]),
                fstype: get(2, "auto"),
                options: get(3, "defaults"),
                freq: get(4, "0"),
                pass: get(5, "0"),
            })))
        })
        .collect()
}

/// No broken line and no mount point used twice.
fn verify_text(text: &str) -> std::result::Result<(), String> {
    let mut dirs = BTreeSet::new();
    for e in parse_fstab(text).into_iter().filter_map(|r| r.1) {
        let e = e?;
        let freq_ok = !e.freq.is_empty() && e.freq.bytes().all(|b| b.is_ascii_digit()) && e.freq.parse::<u32>().is_ok();
        let pass_ok = e.pass.len() == 1 && e.pass.as_bytes()[0].is_ascii_digit();
        if !freq_ok || !pass_ok {
            return Err(format!("wrong numbers in the line for {}", e.dir));
        }
        if e.fstype != "swap" && !["none", "swap"].contains(&e.dir.as_str()) && !dirs.insert(e.dir.clone()) {
            return Err(format!("{} is used twice", e.dir));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    System,
    Bootable,
    Data,
    /// No such volume is connected.
    Absent,
}

impl Tier {
    fn name(self) -> &'static str {
        match self {
            Tier::System => "system",
            Tier::Bootable => "bootable",
            Tier::Data => "data",
            Tier::Absent => "absent",
        }
    }
}

/// `.../nvme0n1/nvme0n1p2` is a partition of `.../nvme0n1`.
fn disk_of(dev: &str) -> &str {
    match dev.rsplit_once('/') {
        Some((parent, name)) => {
            let disk = parent.rsplit('/').next().unwrap_or("");
            let part = name.strip_prefix(disk).map(|r| r.strip_prefix('p').unwrap_or(r));
            let is_part = !disk.is_empty() && part.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if is_part { parent } else { dev }
        }
        None => dev,
    }
}

pub struct DiskMgmt {
    cfg: Config,
    runner: Arc<dyn Runner>,
    /// Only block devices can be looked at (the tests use image files).
    block_only: bool,
}

impl DiskMgmt {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner, block_only: true }
    }

    fn io(what: &str) -> impl Fn(io::Error) -> HelperError + '_ {
        move |e| HelperError::failed(format!("{what}: {e}"))
    }

    /// A text file that is not a link, and the hash the clients send back as `base`.
    fn load(&self, path: &str) -> Result<(Option<String>, String)> {
        let file = self.cfg.path(path);
        match fs::symlink_metadata(&file) {
            Ok(m) if !m.file_type().is_file() => return invalid(format!("{path} is a link or not a regular file")),
            _ => {}
        }
        let text = read_optional(&file).map_err(Self::io(path))?;
        let base = text.as_ref().map(|t| sha256_hex(t.as_bytes())).unwrap_or_default();
        Ok((text, base))
    }

    fn unchanged(&self, path: &str, base: &str) -> Result<Option<String>> {
        let (text, now) = self.load(path)?;
        if now == base {
            Ok(text)
        } else {
            Err(HelperError::new(Kind::Changed, format!("{path} changed since it was read: look again")))
        }
    }

    // --- NTFS

    fn probe(&self, device: &str) -> Result<Value> {
        let none = || HelperError::invalid(format!("{device} does not exist"));
        let dev = fs::canonicalize(self.cfg.path("/dev")).map_err(|_| none())?;
        let real = fs::canonicalize(self.cfg.path(device)).map_err(|_| none())?;
        if !real.starts_with(&dev) {
            return invalid(format!("{device} leads out of /dev"));
        }
        let opened = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&real);
        let mut out = match opened {
            Err(e) => ntfs::unknown(&format!("{device} could not be opened: {e}")),
            Ok(f) => {
                let block = f.metadata().is_ok_and(|m| m.file_type().is_block_device());
                if self.block_only && !block {
                    return invalid(format!("{device} is not a block device"));
                }
                ntfs::probe(&f)
            }
        };
        out["device"] = json!(device);
        Ok(out)
    }

    fn driver_state(&self) -> Result<Value> {
        let (text, base) = self.load(MOUNT_OPTIONS)?;
        let t = text.as_deref().unwrap_or("");
        let line = driver_lines(t).first().map(|l| format!("ntfs_drivers={}", l.1)).unwrap_or_default();
        Ok(json!({
            "driver": read_driver(t), "file": MOUNT_OPTIONS, "exists": text.is_some(), "base": base, "line": line,
        }))
    }

    fn set_driver(&self, driver: &str, line: &str, base: &str) -> Result<Value> {
        let old = self.unchanged(MOUNT_OPTIONS, base)?;
        let new = edit_driver(old.as_deref(), driver, line);
        if new == old {
            return Ok(json!({"driver": driver, "changed": false, "backup": ""}));
        }
        let file = self.cfg.path(MOUNT_OPTIONS);
        let mut kept = String::new();
        if old.is_some() {
            let stamp = store::backup(&self.cfg.state_dir(INFO.state_dir), "mount_options", std::slice::from_ref(&file))?;
            kept = format!("/var/lib/{}/backups/mount_options/{stamp}/mount_options.conf", INFO.state_dir);
        }
        store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755).map_err(Self::io(MOUNT_OPTIONS))?;
        let removed = new.is_none();
        store::apply(&[store::Change { path: file, content: new.map(String::into_bytes) }])?;
        Ok(json!({"driver": driver, "changed": true, "backup": kept, "removed": removed}))
    }

    // --- Which volume is this?

    /// `/dev/disk/by-uuid` entry of a volume. An error when the folder itself is missing: then nothing
    /// can be told about any volume.
    fn by_uuid(&self, uuid: &str) -> Result<Option<String>> {
        let dir = self.cfg.path("/dev/disk/by-uuid");
        let list = fs::read_dir(&dir).map_err(|e| HelperError::blocked(format!("the volumes cannot be told apart: {e}")))?;
        let hit = list.flatten().find(|e| e.file_name().to_str().is_some_and(|n| n.eq_ignore_ascii_case(uuid)));
        let Some(e) = hit else { return Ok(None) };
        let target = fs::read_link(e.path()).ok();
        let name = target.as_ref().and_then(|t| t.file_name()).and_then(|n| n.to_str()).map(str::to_string);
        name.map(Some).ok_or_else(|| HelperError::blocked("the volume cannot be told apart from the system's"))
    }

    /// The tier of a volume, and whether the running system uses this very partition.
    fn tier(&self, uuid: &str) -> Result<(Tier, bool)> {
        let Some(name) = self.by_uuid(uuid)? else { return Ok((Tier::Absent, false)) };
        let unknown = || HelperError::blocked("the drive behind this volume could not be found");
        let mine = safety::mount_devices(&self.cfg, &Mount {
            point: String::new(),
            root: String::new(),
            majmin: "none".into(),
            source: format!("/dev/{name}"),
            fstype: String::new(),
        });
        if mine.is_empty() {
            return Err(unknown());
        }
        let disks: BTreeSet<&str> = mine.iter().map(|d| disk_of(d)).collect();
        let needed = safety::critical_devices(&self.cfg)?;
        // Mounted as a part of the system under its device name (a layered device has its own).
        let own_name = safety::sys_real(&self.cfg, &self.cfg.path(&format!("/sys/class/block/{name}")));
        let mounted = safety::mounts(&self.cfg)?.iter().any(|m| {
            CRITICAL_MOUNTS.contains(&m.point.as_str())
                && (m.source == format!("/dev/{name}")
                    || own_name.is_some()
                        && safety::sys_real(&self.cfg, &self.cfg.path(&format!("/sys/dev/block/{}", m.majmin))) == own_name)
        });
        let used = mounted || needed.iter().any(|(d, _)| mine.contains(d));
        if used || needed.iter().any(|(d, _)| disks.contains(disk_of(d))) {
            return Ok((Tier::System, used));
        }
        let esp = disks.iter().any(|d| {
            safety::list(&self.cfg.path(&format!("/sys{d}"))).iter().any(|p| {
                fs::read_to_string(p.join("dev")).is_ok_and(|n| {
                    let data = self.cfg.path(&format!("/run/udev/data/b{}", n.trim()));
                    fs::read_to_string(data).is_ok_and(|t| {
                        t.lines().any(|l| l.strip_prefix("E:ID_PART_ENTRY_TYPE=").is_some_and(|v| v.eq_ignore_ascii_case(ESP)))
                    })
                })
            })
        });
        Ok((if esp { Tier::Bootable } else { Tier::Data }, false))
    }

    /// Match an fstab entry against `uuid`, resolving `UUID=`, `PARTUUID=`, `LABEL=`, and `/dev/*`
    /// (with quote stripping and `/dev/disk/by-*` canonicalization) against the target block device.
    fn entry_matches(&self, entry: &Entry, uuid: &str, target_dev: Option<&str>) -> bool {
        if uuid.is_empty() {
            return false;
        }
        if entry.is(uuid) {
            return true;
        }
        let Some(dev_name) = target_dev else {
            return false;
        };
        let Some(entry_dev) = safety::resolve_spec_to_dev(&self.cfg, &entry.source) else {
            return false;
        };
        if entry_dev == dev_name {
            return true;
        }
        let a = safety::sys_real(&self.cfg, &self.cfg.path(&format!("/sys/class/block/{entry_dev}")));
        let b = safety::sys_real(&self.cfg, &self.cfg.path(&format!("/sys/class/block/{dev_name}")));
        a.is_some() && a == b
    }

    // --- fstab

    fn fstab_state(&self, uuid: &str) -> Result<Value> {
        let (text, base) = self.load(FSTAB)?;
        let t = text.clone().unwrap_or_default();
        let all: Vec<Entry> = parse_fstab(&t).into_iter().filter_map(|r| r.1?.ok()).collect();
        let target_dev = if uuid.is_empty() {
            None
        } else {
            self.by_uuid(uuid).ok().flatten()
        };
        let mine: Vec<&Entry> = all
            .iter()
            .filter(|e| self.entry_matches(e, uuid, target_dev.as_deref()))
            .collect();
        let auto = mine.iter().rev().find(|e| e.ours());
        let custom = mine.iter().rev().find(|e| !e.ours());
        // What cannot be told counts as critical: the window then offers nothing.
        let (tier, used) = match uuid {
            "" => ("", false),
            u => self.tier(u).map_or(("unknown", true), |(t, used)| (t.name(), used || t == Tier::System)),
        };
        let used_mounts: Map<String, Value> = all.iter().map(|e| (e.dir.clone(), json!(e.source))).collect();
        Ok(json!({
            "file": FSTAB, "exists": text.is_some(), "base": base, "uuid": uuid, "enabled": auto.is_some(),
            "mountpoint": auto.map(|e| e.dir.as_str()).unwrap_or(""),
            "options": auto.map(|e| e.options.as_str()).unwrap_or(OPTIONS),
            "custom": custom.map(|e| e.json()),
            "critical": used || mine.iter().any(|e| e.critical()),
            "used_mounts": used_mounts, "tier": tier,
        }))
    }

    /// The hard blocks, for the request and again right before the change.
    fn check_volume(&self, uuid: &str, enabled: bool) -> Result<()> {
        let (text, _) = self.load(FSTAB)?;
        let text = text.unwrap_or_default();
        let target_dev = self.by_uuid(uuid)?;
        let held = parse_fstab(&text)
            .into_iter()
            .filter_map(|r| r.1?.ok())
            .find(|e| self.entry_matches(e, uuid, target_dev.as_deref()) && e.critical());
        if let Some(e) = held {
            return Err(HelperError::blocked(format!("the running system needs this volume ({})", e.dir)));
        }
        match self.tier(uuid)? {
            (_, true) => Err(HelperError::blocked("the running system uses this volume")),
            (Tier::System, _) if enabled => {
                Err(HelperError::blocked("this volume is on the drive the running system needs"))
            }
            (Tier::Absent, _) if enabled => {
                Err(HelperError::blocked("this volume is not connected, so its safety tier cannot be verified"))
            }
            _ => Ok(()),
        }
    }

    /// Every part below the configured root is a real folder.
    fn no_links(&self, path: &str) -> Result<()> {
        let mut at = self.cfg.root.clone();
        for c in path.split('/').filter(|c| !c.is_empty()) {
            at.push(c);
            match fs::symlink_metadata(&at) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return invalid(format!("{path} leads through a link or a file")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(Self::io(path)(e)),
            }
        }
        Ok(())
    }

    /// Make the mount folder; `true` = it is new.
    fn make_folder(&self, dir: &str) -> Result<bool> {
        self.no_links(dir)?;
        let p = self.cfg.path(dir);
        let new = !p.exists();
        store::ensure_dir(&p, 0o755).map_err(Self::io(dir))?;
        self.no_links(dir)?;
        Ok(new)
    }

    /// Only an empty folder that is not a mount point goes: `rmdir` refuses everything else.
    fn drop_folder(&self, dir: &str) {
        if check_mountpoint(dir).is_ok() && self.no_links(dir).is_ok() {
            let _ = fs::remove_dir(self.cfg.path(dir));
        }
    }

    fn verify(&self, file: &Path, text: &str) -> std::result::Result<(), String> {
        verify_text(text)?;
        let o = self.runner.run(Tool::Findmnt, &["--verify", "--tab-file", file.to_str().unwrap_or("")])?;
        let said = format!("{}\n{}", o.stdout, o.stderr);
        if !o.ok || said.contains("[E]") || said.contains("parse error at") {
            return Err(format!("findmnt: {}", said.trim().chars().take(240).collect::<String>()));
        }
        Ok(())
    }

    /// A copy only root can read. Returns its system path.
    fn keep_fstab(&self, text: &str) -> Result<String> {
        self.no_links(FSTAB_BACKUPS)?;
        let dir = self.cfg.path(FSTAB_BACKUPS);
        let fail = Self::io("the backup could not be made");
        if !dir.exists() {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(&fail)?;
        }
        let m = fs::symlink_metadata(&dir).map_err(&fail)?;
        // SAFETY: `geteuid` has no preconditions.
        if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } {
            return invalid(format!("{FSTAB_BACKUPS} is not a folder of the system"));
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(&fail)?;
        let stamp = store::local_stamp(store::unix_now());
        for n in 0..1000 {
            let name = if n == 0 { format!("fstab.{stamp}") } else { format!("fstab.{stamp}-{n:03}") };
            let made = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(dir.join(&name));
            match made {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(fail(e)),
                Ok(mut f) => {
                    io::Write::write_all(&mut f, text.as_bytes()).and_then(|()| f.sync_all()).map_err(&fail)?;
                    let all: Vec<PathBuf> = safety::list(&dir)
                        .into_iter()
                        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("fstab.")))
                        .collect();
                    for old in &all[..all.len().saturating_sub(KEEP_BACKUPS)] {
                        let _ = fs::remove_file(old);
                    }
                    return Ok(format!("{FSTAB_BACKUPS}/{name}"));
                }
            }
        }
        Err(HelperError::failed("no free backup name"))
    }

    /// Check the new text in a file beside the real one, keep the old one, replace it, tell the service
    /// manager. Any failure leaves the old text in place.
    fn replace_fstab(&self, old: Option<&str>, new: &str) -> Result<String> {
        let file = self.cfg.path(FSTAB);
        let trial = self.cfg.path(&format!("/etc/.fstab.nfua-check-{}", std::process::id()));
        let _ = fs::remove_file(&trial);
        let checked = store::write_atomic(&trial, new.as_bytes(), 0o600)
            .map_err(|e| e.to_string())
            .and_then(|()| self.verify(&trial, new));
        let _ = fs::remove_file(&trial);
        checked.map_err(|e| HelperError::failed(format!("the new {FSTAB} did not pass the check, nothing was changed: {e}")))?;
        let kept = old.map(|t| self.keep_fstab(t)).transpose()?.unwrap_or_default();
        let done = store::apply(&[store::Change::write(file, new)])?;
        let reload = || match self.runner.run(Tool::Systemctl, &["daemon-reload"]) {
            Ok(o) if o.ok => Ok(()),
            Ok(o) => Err(o.why()),
            Err(e) => Err(e),
        };
        if let Err(e) = reload() {
            let err = store::undo(&done, format!("the service manager did not take the new {FSTAB}: {e}"));
            let _ = reload();
            return Err(err);
        }
        Ok(kept)
    }

    fn set_fstab(&self, uuid: &str, dir: &str, enabled: bool, base: &str) -> Result<Value> {
        self.no_links("/etc")?;
        if enabled {
            self.no_links(dir)?;
        }
        self.check_volume(uuid, enabled)?;
        let old = self.unchanged(FSTAB, base)?;
        let text = old.clone().unwrap_or_default();
        let rows = parse_fstab(&text);
        let target_dev = self.by_uuid(uuid).ok().flatten();
        let matches = |e: &Entry| self.entry_matches(e, uuid, target_dev.as_deref());
        let entry = |r: &Row<'_>| r.1.clone().and_then(std::result::Result::ok);
        let mine = |r: &Row<'_>| entry(r).filter(|e| matches(e) && e.ours());
        let result = |changed: bool, dir: &str, kept: &str| {
            json!({
                "changed": changed, "enabled": enabled, "mountpoint": dir, "options": OPTIONS, "backup": kept,
                "file": FSTAB,
            })
        };
        let mut rest: String = rows.iter().filter(|r| mine(r).is_none()).map(|r| r.0).collect();
        if !enabled {
            let gone: Vec<String> = rows.iter().filter_map(mine).map(|e| e.dir).collect();
            let Some(first) = gone.first() else { return Ok(result(false, "", "")) };
            let kept = self.replace_fstab(old.as_deref(), &rest)?;
            gone.iter().for_each(|d| self.drop_folder(d));
            return Ok(result(true, first, &kept));
        }
        for e in rows.iter().filter_map(entry) {
            if matches(&e) && !e.ours() {
                return invalid(format!("this volume already has a line in {FSTAB} for {}", e.dir));
            }
            if e.dir == dir && !matches(&e) {
                return invalid(format!("{dir} is already used by {}", e.source));
            }
        }
        let line = format!("UUID={uuid}  {dir}  auto  {OPTIONS}  0  0\n");
        let now: Vec<Entry> = rows.iter().filter_map(mine).collect();
        if let [e] = &now[..] {
            if parse_fstab(&line)[0].1 == Some(Ok(e.clone())) {
                self.make_folder(dir)?;
                return Ok(result(false, dir, ""));
            }
        }
        let mounted = safety::mounts(&self.cfg)?.iter().any(|m| m.point == dir);
        if !mounted && fs::read_dir(self.cfg.path(dir)).is_ok_and(|mut d| d.next().is_some()) {
            return invalid(format!("{dir} exists and is not empty"));
        }
        if !rest.is_empty() && !rest.ends_with('\n') {
            rest.push('\n');
        }
        let new = self.make_folder(dir)?;
        match self.replace_fstab(old.as_deref(), &(rest + &line)) {
            Ok(kept) => Ok(result(true, dir, &kept)),
            Err(e) => {
                if new {
                    self.drop_folder(dir);
                }
                Err(e)
            }
        }
    }
}

impl Service for DiskMgmt {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        let text = |v: Value| Reply::Text(v.to_string());
        Ok(match method {
            "ProbeNtfs" => {
                let (device,): (String,) = args(body)?;
                check_device(&device)?;
                Prepared::new(Access::Read(READ), json!({}), move |_| self.probe(&device).map(text))
            }
            "GetNtfsDriver" => Prepared::new(Access::Read(READ), json!({}), move |_| self.driver_state().map(text)),
            "SetNtfsDriver" => {
                let (driver, base): (String, String) = args(body)?;
                let Some((name, line)) = DRIVERS.iter().find(|d| d.0 == driver) else {
                    return invalid(format!("unknown NTFS driver {:?} (ntfs3 or ntfs-3g)", brief(&driver)));
                };
                Prepared::new(Access::Change(DRIVER), json!({"driver": name}), move |_| {
                    self.set_driver(name, line, &base).map(text)
                })
            }
            "GetFstabAutomount" => {
                let (uuid,): (String,) = args(body)?;
                if !uuid.is_empty() {
                    check_uuid(&uuid)?;
                }
                Prepared::new(Access::Read(READ), json!({}), move |_| self.fstab_state(&uuid).map(text))
            }
            "SetFstabAutomount" => {
                let (uuid, dir, enabled, base): (String, String, bool, String) = args(body)?;
                check_uuid(&uuid)?;
                if enabled {
                    check_mountpoint(&dir)?;
                }
                let log = json!({"uuid": uuid, "mountpoint": brief(&dir), "enabled": enabled});
                Prepared::new(Access::Change(FSTAB_ACTION), log, move |_| {
                    self.set_fstab(&uuid, &dir, enabled, &base).map(text)
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fail, fake_pc, ok, refusals, snapshot, Bench, MockRunner, TempRoot, DISK, USB_STICK};

    const FS: &str = "# table\nUUID=ROOT-1 / ext4 defaults 0 1\nUUID=swap-1 none swap sw 0 0\n";
    const DIR: &str = "/mnt/nfua-disks/stick";

    /// The fake PC with a volume on the USB stick, the system's partitions and a layered one.
    fn pc(tag: &str) -> TempRoot {
        let r = fake_pc(tag);
        r.write(FSTAB, FS);
        let stick = format!("{USB_STICK}/block/sdb");
        for (uuid, name, dev) in [
            ("ROOT-1", "nvme0n1p2", format!("{DISK}/nvme0n1p2")),
            ("ESP-1", "nvme0n1p1", format!("{DISK}/nvme0n1p1")),
            ("DATA-ON-SYSTEM", "nvme0n1p5", format!("{DISK}/nvme0n1p5")),
            ("Stick-1", "sdb1", format!("{stick}/sdb1")),
        ] {
            r.write(&format!("/sys{dev}/uevent"), "");
            r.link(&format!("/sys/class/block/{name}"), r.path(&format!("/sys{dev}")).to_str().unwrap());
            r.link(&format!("/dev/disk/by-uuid/{uuid}"), &format!("../../{name}"));
        }
        r
    }

    fn bench(r: &TempRoot, run: Arc<MockRunner>) -> Bench {
        let mut d = DiskMgmt::new(r.config(), run);
        d.block_only = false;
        Bench::new(&r.config(), Arc::new(d))
    }
    fn quiet() -> Arc<MockRunner> {
        MockRunner::new(|_, _| ok(""))
    }
    fn base(b: &Bench, uuid: &str) -> String {
        b.json("GetFstabAutomount", &(uuid,))["base"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_data_volume_is_added_and_removed() {
        let (r, run) = (pc("dk-add"), quiet());
        let b = bench(&r, run.clone());
        let st = b.json("GetFstabAutomount", &("stick-1",));
        assert_eq!((&st["enabled"], &st["critical"], &st["tier"]), (&json!(false), &json!(false), &json!("data")));
        let v = b.json("SetFstabAutomount", &("Stick-1", DIR, true, base(&b, "Stick-1")));
        assert_eq!((&v["changed"], &v["mountpoint"]), (&json!(true), &json!(DIR)));
        assert_eq!(r.read(FSTAB), format!("{FS}UUID=Stick-1  {DIR}  auto  {OPTIONS}  0  0\n"));
        assert!(r.path(DIR).is_dir());
        assert_eq!(r.read(v["backup"].as_str().unwrap()), FS);
        assert_eq!(fs::metadata(r.path(FSTAB_BACKUPS)).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(run.lines()[0].starts_with("Findmnt --verify --tab-file ") && run.lines()[1] == "Systemctl daemon-reload");
        // The same again changes nothing.
        assert_eq!(b.json("SetFstabAutomount", &("Stick-1", DIR, true, base(&b, "Stick-1")))["changed"], false);
        assert_eq!(b.json("GetFstabAutomount", &("stick-1",))["mountpoint"], DIR);
        b.json("SetFstabAutomount", &("stick-1", "", false, base(&b, "Stick-1")));
        assert_eq!(r.read(FSTAB), FS);
        assert!(!r.path(DIR).exists());
        assert!(!fs::read_dir(r.path("/etc")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains("check")));
    }

    #[test]
    fn system_disks_are_hard_blocked() {
        let r = pc("dk-system");
        r.write("/proc/1/mountinfo", "1 0 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n2 1 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw\n");
        r.link("/sys/dev/block/259:1", r.path(&format!("/sys{DISK}/nvme0n1p1")).to_str().unwrap());
        r.write("/proc/swaps", "Filename Type Size Used Priority\n/dev/sdb1 partition 1 0 -2\n");
        let (before, run) = (snapshot(&r.path("/etc")), quiet());
        let b = bench(&r, run.clone());
        // The root, the ESP, a data partition beside them, the active swap, and swap known from fstab.
        for uuid in ["ROOT-1", "root-1", "ESP-1", "DATA-ON-SYSTEM", "Stick-1", "swap-1"] {
            assert_eq!(b.error("SetFstabAutomount", &(uuid, DIR, true, base(&b, uuid))), "Blocked", "{uuid}");
            assert_eq!(b.json("GetFstabAutomount", &(uuid,))["critical"], true, "{uuid}");
        }
        for uuid in ["ROOT-1", "ESP-1", "Stick-1"] {
            assert_eq!(b.error("SetFstabAutomount", &(uuid, "", false, base(&b, uuid))), "Blocked", "{uuid}");
        }
        assert!(run.lines().is_empty());
        assert_eq!(before, snapshot(&r.path("/etc")));
    }

    #[test]
    fn an_encrypted_system_drive_is_followed_to_its_disk() {
        let r = pc("dk-luks");
        r.use_mapper_root();
        r.link("/sys/class/block/dm-0", r.path("/sys/devices/virtual/block/dm-0").to_str().unwrap());
        r.link("/dev/disk/by-uuid/INNER", "../../dm-0");
        let b = bench(&r, quiet());
        for uuid in ["INNER", "DATA-ON-SYSTEM"] {
            assert_eq!(b.error("SetFstabAutomount", &(uuid, DIR, true, "")), "Blocked", "{uuid}");
        }
        assert_eq!(b.json("GetFstabAutomount", &("Stick-1",))["tier"], "data");
    }

    #[test]
    fn what_cannot_be_told_is_blocked() {
        let r = pc("dk-unknown");
        r.write("/proc/1/mountinfo", "1 0 0:30 / / rw - overlay overlay rw\n");
        assert_eq!(bench(&r, quiet()).error("SetFstabAutomount", &("Stick-1", DIR, true, "")), "Blocked");
        let r = pc("dk-nouuid");
        fs::remove_dir_all(r.path("/dev/disk")).unwrap();
        assert_eq!(bench(&r, quiet()).error("SetFstabAutomount", &("Stick-1", DIR, true, "")), "Blocked");
        // A drive that is not connected cannot be newly added (its tier cannot be verified),
        // though an existing stale automount line can still be removed.
        let r = pc("dk-absent");
        let b = bench(&r, quiet());
        assert_eq!(b.error("SetFstabAutomount", &("GONE-1", DIR, true, base(&b, ""))), "Blocked");
        r.write(FSTAB, &format!("{FS}UUID=GONE-1  {DIR}  auto  {OPTIONS}  0  0\n"));
        assert_eq!(b.json("SetFstabAutomount", &("GONE-1", "", false, base(&b, "GONE-1")))["changed"], true);

        // Critical fstab entries specified by PARTUUID=, LABEL=, quoted UUID, or /dev/disk/by-* are matched and blocked.
        for (line, link) in [
            ("PARTUUID=\"PART-STICK\" /var ext4 defaults 0 2\n", Some("/dev/disk/by-partuuid/PART-STICK")),
            ("LABEL=\"MySys\" /opt ext4 defaults 0 2\n", Some("/dev/disk/by-label/MySys")),
            ("/dev/sdb1 /srv ext4 defaults 0 2\n", None),
            ("/dev/disk/by-uuid/Stick-1 /efi vfat defaults 0 2\n", None),
        ] {
            let r = pc("dk-spec");
            if let Some(l) = link {
                r.link(l, "../../sdb1");
            }
            r.write(FSTAB, &format!("{FS}{line}"));
            let b = bench(&r, quiet());
            assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, base(&b, "Stick-1"))), "Blocked", "{line}");
            assert_eq!(b.json("GetFstabAutomount", &("Stick-1",))["critical"], true, "{line}");
        }
    }

    #[test]
    fn another_bootable_drive_is_named_so() {
        let r = pc("dk-boot");
        r.write(&format!("/sys{USB_STICK}/block/sdb/sdb1/dev"), "8:17\n");
        r.write("/run/udev/data/b8:17", &format!("E:ID_PART_ENTRY_TYPE={ESP}\n"));
        let b = bench(&r, quiet());
        assert_eq!(b.json("GetFstabAutomount", &("Stick-1",))["tier"], "bootable");
        assert_eq!(b.json("SetFstabAutomount", &("Stick-1", DIR, true, base(&b, "")))["changed"], true);
    }

    #[test]
    fn bad_names_links_and_stale_files_change_nothing() {
        let (r, run) = (pc("dk-bad"), quiet());
        let b = bench(&r, run.clone());
        let now = base(&b, "");
        for (uuid, dir) in [
            ("", DIR), ("-x", DIR), ("a b", DIR), ("a\n/ x", DIR), ("--", DIR), ("Stick-1", "/mnt/nfua-disks"),
            ("Stick-1", "/mnt/nfua-disks/"), ("Stick-1", "/mnt/nfua-disks/../x"), ("Stick-1", "/mnt/nfua-disks/a/b"),
            ("Stick-1", "/home"), ("Stick-1", "/mnt/nfua-disks/a b"), ("Stick-1", "/mnt/nfua-disks/a#"),
        ] {
            assert_eq!(b.error("SetFstabAutomount", &(uuid, dir, true, now.as_str())), "Invalid", "{uuid:?} {dir:?}");
        }
        assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, "old")), "Changed");
        r.link("/mnt/nfua-disks", r.path("/home").to_str().unwrap());
        assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, now.as_str())), "Invalid");
        fs::remove_file(r.path("/mnt/nfua-disks")).unwrap();
        r.write(&format!("{DIR}/file"), "x");
        assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, now.as_str())), "Invalid");
        // The table itself is a link.
        fs::rename(r.path(FSTAB), r.path("/etc/other")).unwrap();
        r.link(FSTAB, r.path("/etc/other").to_str().unwrap());
        assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, now.as_str())), "Invalid");
        assert_eq!(r.read("/etc/other"), FS);
        assert!(run.lines().is_empty());
    }

    #[test]
    fn a_table_that_fails_its_check_or_the_reload_comes_back() {
        for broken in [Tool::Findmnt, Tool::Systemctl] {
            let r = pc("dk-undo");
            let b = bench(&r, MockRunner::new(move |t, _| if t == broken { fail("[E] no") } else { ok("") }));
            assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, base(&b, ""))), "Failed");
            assert_eq!(r.read(FSTAB), FS);
            assert!(!r.path(DIR).exists(), "{broken:?}");
        }
        assert!(verify_text("UUID=a /x ext4\nUUID=b /x ext4\n").is_err());
        assert!(verify_text("one\n").is_err() && verify_text("a /b c d 0 10\n").is_err() && verify_text(FS).is_ok());
        // Trailing `#` comments and multi-digit dump frequencies are valid fstab syntax.
        assert!(verify_text("UUID=a /mnt/data ext4 defaults 14 2 # backup volume\n").is_ok());
        // PARTUUID= automount line is matched consistently across GetFstabAutomount and SetFstabAutomount.
        let r = pc("dk-partuuid");
        r.link("/dev/disk/by-partuuid/PART-STICK", "../../sdb1");
        r.write(FSTAB, &format!("{FS}PARTUUID=PART-STICK  {DIR}  auto  {OPTIONS}  0  0 # comment\n"));
        let b = bench(&r, quiet());
        assert_eq!(b.json("GetFstabAutomount", &("Stick-1",))["enabled"], true);
        let del = b.json("SetFstabAutomount", &("Stick-1", "", false, base(&b, "Stick-1")));
        assert_eq!(del["changed"], true);
        assert_eq!(r.read(FSTAB), FS);
        // Custom PARTUUID= mount prevents duplicate UUID= automount entry.
        r.write(FSTAB, &format!("{FS}PARTUUID=PART-STICK /media/custom ext4 defaults 0 2\n"));
        assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, base(&b, "Stick-1"))), "Invalid");
    }

    #[test]
    fn driver_line_is_edited_in_place() {
        let r = pc("dk-driver");
        let b = bench(&r, quiet());
        let get = || b.json("GetNtfsDriver", &());
        assert_eq!((&get()["driver"], &get()["exists"]), (&json!("ntfs3"), &json!(false)));
        assert_eq!(b.json("SetNtfsDriver", &("ntfs-3g", ""))["changed"], true);
        assert_eq!((&get()["driver"], &get()["line"]), (&json!("ntfs-3g"), &json!("ntfs_drivers=ntfs,ntfs3")));
        assert_eq!(b.error("SetNtfsDriver", &("ntfs3", "")), "Changed");
        let v = b.json("SetNtfsDriver", &("ntfs3", get()["base"].as_str().unwrap()));
        assert_eq!(v["removed"], true);
        assert!(!r.path(MOUNT_OPTIONS).exists() && r.read(v["backup"].as_str().unwrap()).contains("ntfs,ntfs3"));
        // A file of the user keeps everything else.
        let own = "[defaults]\na=1\n# ntfs_drivers=x\n\n[/dev/x]\nntfs_drivers=ntfs3\n";
        r.write(MOUNT_OPTIONS, own);
        b.json("SetNtfsDriver", &("ntfs-3g", get()["base"].as_str().unwrap()));
        assert_eq!(r.read(MOUNT_OPTIONS), "[defaults]\na=1\n# ntfs_drivers=x\nntfs_drivers=ntfs,ntfs3\n\n[/dev/x]\nntfs_drivers=ntfs3\n");
        assert_eq!(b.error("SetNtfsDriver", &("other", "")), "Invalid");
    }

    #[test]
    fn only_disk_devices_are_probed() {
        let r = pc("dk-probe");
        r.write("/dev/sdb1", "");
        fs::write(r.path("/dev/sdb1"), ntfs::tests::image(0, 0xFFFF, Some(b"hibr"))).unwrap();
        r.write("/secret", "x");
        r.link("/dev/mapper/out", r.path("/secret").to_str().unwrap());
        let b = bench(&r, quiet());
        let v = b.json("ProbeNtfs", &("/dev/sdb1",));
        assert_eq!((&v["state"], &v["device"]), (&json!("hibernated"), &json!("/dev/sdb1")));
        for no in ["", "/dev/", "/dev/mem", "/dev/../etc/shadow", "/etc/shadow", "sda", "/dev/sda/../mem", "/dev/mapper/..", "/dev/mapper/out", "/dev/sdz9"] {
            assert_eq!(b.error("ProbeNtfs", &(no,)), "Invalid", "{no}");
        }
        // As root sees it: a plain file is not a disk.
        let b = Bench::new(&r.config(), Arc::new(DiskMgmt::new(r.config(), quiet())));
        assert_eq!(b.error("ProbeNtfs", &("/dev/sdb1",)), "Invalid");
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let (r, run) = (pc("dk-deny"), quiet());
            let now = sha256_hex(FS.as_bytes());
            let b = Bench::with(&r.config(), Arc::new(DiskMgmt::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetFstabAutomount", &("Stick-1", DIR, true, now.as_str())), kind);
            assert_eq!(b.error("SetNtfsDriver", &("ntfs-3g", "")), kind);
            assert_eq!(r.read(FSTAB), FS);
            assert!(run.lines().is_empty() && !r.path(MOUNT_OPTIONS).exists() && !r.path(DIR).exists());
        }
    }
}
