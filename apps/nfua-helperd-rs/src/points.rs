//! Restore points on disk: settings, the index every user can read, and the two ways to make a point.
//!
//! * `Kind::Copy`: a copy of the system tree in `snapshots/<id>/root`, unchanged files hard-linked
//!   to the newest point. Built under `.partial-<id>` and renamed when complete.
//! * `Kind::Btrfs`: a read-only snapshot of the `@` subvolume.
//!
//! The copies hold every secret of the system, so their folder is root's alone (0700) and is checked
//! before each use. A scheduled restore is only written down here; it is carried out by the boot step
//! at the next start. Layout and file formats are those of the existing boot step, timer and package
//! manager hook, which keep working on the same points.

use crate::dirfd::{self, Dir};
use crate::error::{HelperError, Kind as ErrorKind, Result};
use crate::runner::{Io, Output, Runner, Tool};
use crate::{read_optional, safety, store, Config};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod rollback;
pub use rollback::{KEPT_ON_RESTORE, SKIP_PARAM};

pub const STATE: &str = "nfua-restore";
pub const SNAPSHOTS: &str = "/var/lib/nfua-restore/snapshots";
pub const CONF: &str = "/etc/nfua-restore/restore.json";
pub const TIMER: &str = "nfua-restore-scheduled.timer";
const TIMER_DROPIN: &str = "/etc/systemd/system/nfua-restore-scheduled.timer.d/10-schedule.conf";
const BOOT_UNIT: &str = "nfua-restore-boot.service";
const BOOT_ARCHIVE: &str = ".nfua-boot-archive";

const GB: u64 = 1 << 30;
/// A tree without one of these is not a system: never restored.
const MARKERS: &[&str] = &["etc", "usr/bin", "var/lib/dpkg/status"];
/// The root folder of every btrfs subvolume has this inode number.
const SUBVOLUME_INODE: u64 = 256;

pub const TYPES: &[&str] = &["Manual", "Install", "Update", "Driver", "Settings", "Scheduled", "Undo"];

/// Never part of a point, and so never changed by a restore.
const LEFT_OUT: &[&str] = &[
    "/home/*", "/root/.cache/*", "/dev/*", "/proc/*", "/sys/*", "/run/*", "/tmp/*", "/var/tmp/*", "/mnt/*",
    "/media/*", "/lost+found", "/swapfile", "/swap.img", "/var/log/*", "/var/crash/*",
    "/var/lib/systemd/coredump/*", "/var/cache/apt/archives/*.deb", "/var/cache/apt/archives/partial/*",
    "/var/lib/apt/lists/*", "/var/lib/nfua-restore/*", "/var/lib/nfua-install/rollback/*", "/var/lib/docker/*",
    "/var/lib/containers/*", "/var/lib/snapd/cache/*", "/var/lib/flatpak/repo/tmp/*", "/var/metrics/*",
    "/var/lib/samba/usershares/*", "/var/mail/*", "/var/spool/mail/*", "/boot/efi/*",
];

fn failed(e: impl std::fmt::Display) -> HelperError {
    HelperError::failed(e.to_string())
}
fn error<T>(kind: ErrorKind, m: impl Into<String>) -> Result<T> {
    Err(HelperError::new(kind, m))
}
fn invalid<T>(m: impl Into<String>) -> Result<T> {
    Err(HelperError::invalid(m))
}
fn gb(n: u64) -> String {
    format!("{:.1} GB", n as f64 / GB as f64)
}

// ---------------------------------------------------------------------------------------------
// Checks of request values
// ---------------------------------------------------------------------------------------------

/// `20260131-235958`, or with `-2` to `-999` behind it. Never a path.
pub fn is_id(s: &str) -> bool {
    let mut f = s.split('-');
    let digits = |p: Option<&str>, n: std::ops::RangeInclusive<usize>| {
        p.is_some_and(|p| n.contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let main = digits(f.next(), 8..=8) && digits(f.next(), 6..=6);
    let rest = f.next();
    main && (rest.is_none() || digits(rest, 1..=3)) && f.next().is_none()
}

pub fn check_id(v: &Value) -> Result<String> {
    match v.as_str().filter(|s| is_id(s)) {
        Some(s) => Ok(s.to_string()),
        None => invalid("not a restore point id"),
    }
}

pub fn is_token(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// One line of plain text.
pub fn clean_description(v: &Value) -> Result<String> {
    let Some(s) = v.as_str() else { return invalid("description must be text") };
    let s = s.replace(char::is_control, " ");
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        return invalid("the restore point needs a description");
    }
    Ok(s.chars().take(120).collect())
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

/// Protection is off until the user turns it on.
fn defaults() -> Map<String, Value> {
    let v = json!({
        "enabled": false, "keep_count": 10, "max_percent": 10, "floor_gb": 15, "schedule": "none",
        "auto_before_changes": true, "rate_minutes": 30, "extra_excludes": [],
    });
    v.as_object().cloned().unwrap_or_default()
}

const LIMITS: &[(&str, u64, u64)] =
    &[("keep_count", 1, 100), ("max_percent", 0, 90), ("floor_gb", 1, 10000), ("rate_minutes", 0, 10080)];
/// These cannot be left out: the point would not be a system any more.
const PROTECTED: &[&str] = &[
    "/", "/etc", "/usr", "/var", "/var/lib", "/var/lib/dpkg", "/boot", "/usr/bin", "/usr/lib", "/usr/sbin", "/bin",
    "/sbin", "/lib", "/lib64",
];

/// Only known settings with sane values.
pub fn check_settings(v: &Value) -> Result<Map<String, Value>> {
    let Some(all) = v.as_object().filter(|m| !m.is_empty()) else {
        return invalid("settings must be an object");
    };
    let mut out = Map::new();
    for (k, v) in all {
        let v = match k.as_str() {
            "enabled" | "auto_before_changes" if v.is_boolean() => v.clone(),
            "enabled" | "auto_before_changes" => return invalid(format!("{k} must be true or false")),
            "schedule" => match v.as_str() {
                Some("none" | "daily" | "weekly") => v.clone(),
                _ => return invalid("schedule must be one of none, daily, weekly"),
            },
            "extra_excludes" => {
                let Some(list) = v.as_array().filter(|a| a.len() <= 100) else {
                    return invalid("extra_excludes must be a list of folders");
                };
                let mut clean = Vec::new();
                for p in list {
                    let plain = p.as_str().filter(|p| {
                        p.starts_with('/')
                            && p.len() <= 400
                            && !p.contains(|c: char| c.is_control() || "*?[\\".contains(c))
                            && !p.split('/').any(|s| s == "..")
                    });
                    let Some(p) = plain else { return invalid("not a plain absolute folder") };
                    let p = format!("/{}", p.trim_matches('/'));
                    if PROTECTED.contains(&p.as_str()) {
                        return invalid(format!("{p} cannot be left out of a restore point"));
                    }
                    clean.push(p);
                }
                json!(clean)
            }
            _ => {
                let Some((_, lo, hi)) = LIMITS.iter().find(|l| l.0 == k) else {
                    return invalid(format!("unknown setting {:?}", k.chars().take(40).collect::<String>()));
                };
                if !v.as_u64().is_some_and(|n| (*lo..=*hi).contains(&n)) {
                    return invalid(format!("{k} must be a whole number from {lo} to {hi}"));
                }
                v.clone()
            }
        };
        out.insert(k.clone(), v);
    }
    Ok(out)
}

/// The settings with defaults filled in. A broken file gives the defaults and an `error` entry.
pub fn load_settings(cfg: &Config) -> Map<String, Value> {
    let mut out = defaults();
    let read = || -> std::result::Result<Map<String, Value>, String> {
        let Some(t) = read_optional(&cfg.path(CONF)).map_err(|e| e.to_string())? else {
            return Ok(Map::new());
        };
        let mut v: Value = serde_json::from_str(&t).map_err(|e| e.to_string())?;
        let known = v.as_object_mut().ok_or("not an object")?;
        known.retain(|k, _| out.contains_key(k));
        if known.is_empty() { Ok(Map::new()) } else { check_settings(&v).map_err(|e| e.message) }
    };
    match read() {
        Ok(m) => out.extend(m),
        Err(e) => {
            out.insert("error".into(), e.into());
        }
    }
    out
}

pub fn save_settings(cfg: &Config, changes: &Map<String, Value>) -> Result<Map<String, Value>> {
    let mut now = load_settings(cfg);
    now.remove("error");
    now.extend(changes.clone());
    write_json(&cfg.path(CONF), &json!(now), 0o644)?;
    Ok(now)
}

pub(crate) fn write_json(path: &Path, v: &Value, mode: u32) -> Result<()> {
    let text = serde_json::to_string_pretty(v).unwrap_or_default() + "\n";
    let dir = path.parent().unwrap_or(Path::new("/"));
    store::ensure_dir(dir, 0o755)
        .and_then(|()| store::write_atomic(path, text.as_bytes(), mode))
        .map_err(|e| HelperError::failed(format!("{} was not written: {e}", path.display())))
}

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    let v: Value = serde_json::from_str(&read_optional(path).ok()??).ok()?;
    v.is_object().then_some(v)
}

// ---------------------------------------------------------------------------------------------
// The job lock
// ---------------------------------------------------------------------------------------------

/// One job at a time, shared with the timer, the package manager hook and the boot step.
pub struct JobLock(#[allow(dead_code, reason = "holds the lock until it is closed")] fs::File);

impl JobLock {
    pub fn take(cfg: &Config, wait: Duration) -> Result<Self> {
        let dir = cfg.state_dir(STATE);
        store::ensure_dir(&dir, 0o755).map_err(failed)?;
        use std::os::unix::fs::OpenOptionsExt;
        let f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("job.lock"))
            .map_err(failed)?;
        let end = Instant::now() + wait;
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(Self(f)),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(fs::TryLockError::WouldBlock) => return busy(),
                Err(fs::TryLockError::Error(e)) => return Err(failed(e)),
            }
        }
    }
}

pub fn busy<T>() -> Result<T> {
    error(ErrorKind::Busy, "another restore point job is running; wait until it has finished")
}

// ---------------------------------------------------------------------------------------------
// Reading the system
// ---------------------------------------------------------------------------------------------

/// `name:arch` to version of every installed package in a system tree.
fn packages(tree: &Path) -> BTreeMap<String, String> {
    let text = fs::read(tree.join("var/lib/dpkg/status")).unwrap_or_default();
    let mut out = BTreeMap::new();
    for block in String::from_utf8_lossy(&text).split("\n\n") {
        let get = |key: &str| {
            block.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(key))).map(|x| x.1.trim())
        };
        let installed = get("Status").is_some_and(|s| s.split_whitespace().nth(2) == Some("installed"));
        if let Some(p) = get("Package").filter(|_| installed) {
            let arch = get("Architecture").unwrap_or("all");
            out.insert(format!("{p}:{arch}"), get("Version").unwrap_or("").to_string());
        }
    }
    out
}

fn kernels_in(boot: &Path) -> Vec<String> {
    safety::list(boot)
        .iter()
        .filter_map(|p| p.file_name()?.to_str()?.strip_prefix("vmlinuz-").map(str::to_string))
        .collect()
}

/// `UUID=`, `/dev/disk/by-label/` and the like as (tag, value); `None` = not named by a tag.
fn device_tag(spec: &str) -> Option<(&'static str, String)> {
    const FORMS: &[(&str, &str, &str)] = &[
        ("uuid", "UUID=", "/dev/disk/by-uuid/"),
        ("partuuid", "PARTUUID=", "/dev/disk/by-partuuid/"),
        ("label", "LABEL=", "/dev/disk/by-label/"),
        ("partlabel", "PARTLABEL=", "/dev/disk/by-partlabel/"),
    ];
    FORMS.iter().find_map(|(tag, eq, dir)| {
        let v = spec.strip_prefix(eq).or_else(|| spec.strip_prefix(dir))?.trim_matches(['"', '\'']);
        let v = v.replace("\\040", " ");
        Some((*tag, if tag.ends_with("uuid") { v.to_lowercase() } else { v })).filter(|t| !t.1.is_empty())
    })
}

/// (what it is for, device, must be there) of an fstab or crypttab line.
fn table_entry(line: &str, fstab: bool) -> Option<(String, String, bool)> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.first().is_none_or(|x| x.starts_with('#')) {
        return None;
    }
    let needed = |o: Option<&&str>| !o.is_some_and(|o| o.split(',').any(|x| x == "nofail" || x == "noauto"));
    if fstab {
        let [spec, point, kind, opts, ..] = f.as_slice() else { return None };
        let key = if *kind == "swap" || *point == "swap" { "swap" } else { point };
        Some((key.to_string(), spec.to_string(), needed(Some(opts))))
    } else {
        let [name, spec, ..] = f.as_slice() else { return None };
        Some((name.to_string(), spec.to_string(), needed(f.get(3))))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Copy,
    Btrfs,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Copy => "rsync",
            Kind::Btrfs => "btrfs",
        }
    }
}

/// (total, free) bytes of the disk that holds the points.
pub type Disk = Arc<dyn Fn() -> std::io::Result<(u64, u64)> + Send + Sync>;

pub fn real_disk(cfg: &Config) -> Disk {
    let dir = cfg.state_dir(STATE);
    Arc::new(move || {
        let d = Dir::open(&dir)?;
        let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatvfs(d.fd(), &mut v) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((v.f_blocks * v.f_frsize, v.f_bavail * v.f_frsize))
    })
}

pub type OnProgress<'a> = &'a dyn Fn(&str, f64, &str);

pub struct Points {
    cfg: Config,
    runner: Arc<dyn Runner>,
    disk: Disk,
    pub settings: Map<String, Value>,
    pub kind: Kind,
    /// Why this kind, in words.
    pub why: String,
    mounts: Vec<safety::Mount>,
}

impl Points {
    pub fn new(cfg: &Config, runner: Arc<dyn Runner>, disk: Disk) -> Self {
        let mut p = Self {
            cfg: cfg.clone(),
            runner,
            disk,
            settings: load_settings(cfg),
            kind: Kind::Copy,
            why: String::new(),
            mounts: safety::mounts(cfg).unwrap_or_default(),
        };
        let (fs, sub) = p.root_mount().map(|m| (m.fstype.clone(), m.root.clone())).unwrap_or_default();
        if fs == "btrfs" && sub == "/@" {
            p.kind = Kind::Btrfs;
            p.why = match p.home_inside() {
                None => "btrfs root on the @ subvolume: instant snapshots".into(),
                Some(w) => format!("btrfs root on the @ subvolume, but {w}: restore points are refused"),
            };
        } else if fs == "btrfs" {
            p.why = "btrfs root without an @ subvolume: copies with hard links".into();
        } else {
            let fs = if fs.is_empty() { "unknown" } else { &fs };
            p.why = format!("{fs} root: copies with hard links (rsync)");
        }
        p
    }

    pub fn state(&self, name: &str) -> PathBuf {
        self.cfg.state_dir(STATE).join(name)
    }

    fn root_mount(&self) -> Option<&safety::Mount> {
        self.mounts.iter().rev().find(|m| m.point == "/")
    }

    fn separate_boot(&self) -> bool {
        self.mounts.iter().any(|m| m.point == "/boot")
    }

    fn number(&self, key: &str) -> u64 {
        self.settings.get(key).and_then(Value::as_u64).unwrap_or(0)
    }

    pub fn enabled(&self) -> bool {
        self.settings.get("enabled") == Some(&Value::Bool(true))
    }

    fn space(&self) -> Result<(u64, u64)> {
        (self.disk)().map_err(|e| HelperError::failed(format!("the free space could not be read: {e}")))
    }

    /// Never let free space fall below this.
    fn floor(&self, total: u64) -> u64 {
        (self.number("floor_gb") * GB).max(total / 50)
    }

    fn tool(&self, tool: Tool, args: &[&str]) -> Result<Output> {
        self.runner.run(tool, args).map_err(HelperError::failed)
    }

    fn must(&self, tool: Tool, args: &[&str]) -> Result<Output> {
        let out = self.tool(tool, args)?;
        let name = tool.path().rsplit('/').next().unwrap_or("");
        if out.ok { Ok(out) } else { error(ErrorKind::Failed, format!("{name}: {}", out.why())) }
    }

    /// Why personal files would be part of a snapshot of `@`; `None` = /home is outside of it.
    fn home_inside(&self) -> Option<String> {
        let mut home = PathBuf::from("/home");
        for _ in 0..8 {
            let Ok(t) = fs::read_link(self.cfg.path(&home.to_string_lossy())) else { break };
            home = Path::new("/").join(t);
        }
        let text = home.to_string_lossy().into_owned();
        if home.components().any(|c| c == std::path::Component::ParentDir) {
            return Some("/home is a link that could not be followed".into());
        }
        let full = self.cfg.path(&text);
        if fs::symlink_metadata(&full).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            || self.mounts.iter().any(|m| m.point != "/" && home.starts_with(&m.point))
        {
            return None;
        }
        let top = fs::symlink_metadata(self.cfg.path("/")).ok()?.dev();
        let own = home.ancestors().filter(|a| *a != Path::new("/")).any(|a| {
            fs::symlink_metadata(self.cfg.path(&a.to_string_lossy()))
                .is_ok_and(|m| m.is_dir() && m.ino() == SUBVOLUME_INODE && m.dev() != top)
        });
        (!own).then(|| {
            "/home is a plain folder inside the @ subvolume, so a snapshot would hold the personal files and a \
             restore would roll them back"
                .to_string()
        })
    }

    fn check_home(&self) -> Result<()> {
        match self.home_inside().filter(|_| self.kind == Kind::Btrfs) {
            None => Ok(()),
            Some(why) => error(
                ErrorKind::Refused,
                format!("Restore points are refused on this computer: {why}. Move /home to its own subvolume first."),
            ),
        }
    }

    // ---- the folder with the copies

    /// Root's own folder, closed to everybody else. A link, a foreign owner or a folder that cannot
    /// be closed refuses the job.
    fn private_dir(&self, path: &Path) -> Result<Dir> {
        let refuse = |why: String| {
            HelperError::failed(format!("the folder with the restore points is not safe to use ({}: {why})", path.display()))
        };
        store::ensure_dir(path, 0o700).map_err(|e| refuse(e.to_string()))?;
        let d = Dir::open(path).map_err(|e| refuse(e.to_string()))?;
        let st = d.stat().map_err(failed)?;
        if st.st_uid != unsafe { libc::geteuid() } {
            return Err(refuse("it belongs to someone else".into()));
        }
        if st.st_mode & 0o777 != 0o700 {
            d.file().set_permissions(fs::Permissions::from_mode(0o700)).map_err(|e| refuse(e.to_string()))?;
        }
        Ok(d)
    }

    /// The subvolume mounted at the snapshots folder, when the system has that layout.
    fn own_subvolume(&self) -> bool {
        self.mounts.iter().any(|m| m.point == SNAPSHOTS && m.fstype == "btrfs")
    }

    /// The top-level volume of the older btrfs layout, mounted where only root can look.
    fn top_volume(&self) -> Result<PathBuf> {
        let top = self.cfg.path("/run/nfua-restore/top");
        if !top.join("@").is_dir() {
            let dev = self.root_mount().map(|m| m.source.clone()).unwrap_or_default();
            self.private_dir(&top)?;
            self.must(Tool::Mount, &["-o", "subvolid=5", &dev, &top.to_string_lossy()])?;
            if !top.join("@").is_dir() {
                return Err(HelperError::failed("the btrfs top-level volume could not be mounted"));
            }
        }
        Ok(top)
    }

    fn store(&self) -> Result<PathBuf> {
        if self.kind == Kind::Btrfs && !self.own_subvolume() {
            return Ok(self.top_volume()?.join("@nfua-restore"));
        }
        Ok(self.cfg.path(SNAPSHOTS))
    }

    /// The system tree of a point.
    fn tree(&self, id: &str) -> Result<PathBuf> {
        let p = self.store()?.join(id);
        Ok(if self.kind == Kind::Copy { p.join("root") } else { p })
    }

    fn boot_archive(&self, id: &str) -> Result<PathBuf> {
        let s = self.store()?;
        Ok(if self.kind == Kind::Copy { s.join(id).join(BOOT_ARCHIVE) } else { s.join(format!("{BOOT_ARCHIVE}-{id}")) })
    }

    pub fn exists(&self, id: &str) -> Result<bool> {
        Ok(self.store()?.join(id).is_dir())
    }

    // ---- the index

    fn point_dir(&self, id: &str) -> PathBuf {
        self.state("points").join(id)
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        read_json(&self.point_dir(id).join("point.json")).filter(|m| m["complete"] == true && m["id"] == id)
    }

    /// Complete points of this kind, oldest first.
    pub fn all(&self) -> Vec<Value> {
        let mut v: Vec<Value> = safety::list(&self.state("points"))
            .iter()
            .filter_map(|p| p.file_name()?.to_str().filter(|n| is_id(n)).and_then(|n| self.get(n)))
            .filter(|m| m["engine"].as_str().is_none_or(|e| e == self.kind.name()))
            .collect();
        v.sort_by(|a, b| {
            let t = |m: &Value| m["time"].as_f64().unwrap_or(0.0);
            t(a).total_cmp(&t(b)).then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });
        v
    }

    fn put(&self, meta: &Value, pkgs: Option<&BTreeMap<String, String>>) -> Result<()> {
        let dir = self.point_dir(meta["id"].as_str().unwrap_or("none"));
        if let Some(p) = pkgs {
            let tsv: String = p.iter().map(|(k, v)| format!("{k}\t{v}\n")).collect();
            store::ensure_dir(&dir, 0o755)
                .and_then(|()| store::write_atomic(&dir.join("packages.tsv"), tsv.as_bytes(), 0o644))
                .map_err(failed)?;
        }
        write_json(&dir.join("point.json"), meta, 0o644)
    }

    fn drop_index(&self, id: &str) {
        if let Ok(d) = Dir::open(&self.state("points")) {
            d.remove_tree(OsStr::new(id));
        }
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<Value> {
        let Some(mut m) = self.get(id) else {
            return error(ErrorKind::NotFound, format!("there is no restore point {id}"));
        };
        m["pinned"] = pinned.into();
        self.put(&m, None)?;
        Ok(m)
    }

    fn new_id(&self) -> Result<String> {
        let base = store::local_stamp(store::unix_now());
        for n in 1..1000 {
            let id = if n == 1 { base.clone() } else { format!("{base}-{n}") };
            if !self.exists(&id)? && !self.point_dir(&id).exists() {
                return Ok(id);
            }
        }
        Err(HelperError::failed("no free name for a restore point"))
    }

    // ---- limits

    /// Unpinned points that may go, automatic ones first, each group oldest first.
    fn candidates(&self, keep: &str) -> Vec<(String, bool)> {
        let mut v: Vec<(String, bool)> = self
            .all()
            .iter()
            .filter(|m| m["pinned"] != true && m["id"] != keep)
            .filter_map(|m| Some((m["id"].as_str()?.to_string(), m["type"] != "Manual")))
            .collect();
        v.sort_by_key(|c| !c.1);
        // A point that is scheduled to be restored, or being restored right now, stays.
        let busy: Vec<Value> = [self.pending(), self.running()].into_iter().flatten().collect();
        v.retain(|c| !busy.iter().any(|p| p["id"] == c.0.as_str()));
        v
    }

    /// Enough room for a new point; only automatic points are given up for it.
    fn make_room(&self) -> Result<()> {
        loop {
            let (total, free) = self.space()?;
            let floor = self.floor(total);
            if free >= floor + GB {
                return Ok(());
            }
            let Some((id, _)) = self.candidates("").into_iter().find(|c| c.1) else {
                return error(
                    ErrorKind::NoSpace,
                    format!("not enough free space for a restore point: {} free, {} must stay free", gb(free), gb(floor)),
                );
            };
            self.delete(&id)?;
        }
    }

    fn prune(&self, keep: &str) -> Result<()> {
        while self.all().len() as u64 > self.number("keep_count") {
            let Some((id, _)) = self.candidates(keep).into_iter().next() else { break };
            self.delete(&id)?;
        }
        let percent = self.number("max_percent");
        let used = read_json(&self.state("usage.json")).and_then(|u| u["bytes"].as_u64());
        let (Some(mut used), true) = (used, percent > 0 && self.kind == Kind::Copy) else { return Ok(()) };
        let limit = self.space()?.0 / 100 * percent;
        while used > limit && self.all().len() > 1 {
            let Some((id, _)) = self.candidates(keep).into_iter().next() else { break };
            used = used.saturating_sub(self.own_bytes(&id));
            self.delete(&id)?;
        }
        Ok(())
    }

    /// Bytes no other point shares.
    fn own_bytes(&self, id: &str) -> u64 {
        let mut n = 0;
        if let Some(d) = self.tree(id).ok().and_then(|t| Dir::open(&t).ok()) {
            let _ = d.walk(&mut |_, _, _, st| {
                if dirfd::kind(st) == libc::S_IFREG && st.st_nlink == 1 {
                    n += dirfd::allocated(st);
                }
                Ok(())
            });
        }
        n
    }

    /// Real space of all points together, for the window.
    pub fn measure(&self) {
        if self.kind != Kind::Copy {
            return;
        }
        let dir = self.cfg.path(SNAPSHOTS);
        let used: Option<u64> = self
            .tool(Tool::Du, &["-s", "-x", "-B1", &dir.to_string_lossy()])
            .ok()
            .filter(|o| o.ok)
            .and_then(|o| o.stdout.split_whitespace().next()?.parse().ok());
        let v = json!({"bytes": used, "time": store::unix_now_f64(), "points": self.all().len()});
        // Only a number for the window: a point does not fail over it.
        let _ = write_json(&self.state("usage.json"), &v, 0o644);
    }

    // ---- making a point

    fn swap_files(&self) -> Vec<String> {
        let text = fs::read_to_string(self.cfg.path("/proc/swaps")).unwrap_or_default();
        text.lines()
            .skip(1)
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let name = f.next().filter(|n| n.starts_with('/'))?;
                (f.next() == Some("file")).then(|| name.replace("\\040", " "))
            })
            .collect()
    }

    fn extra_excludes(&self) -> Vec<String> {
        let list = self.settings.get("extra_excludes").and_then(Value::as_array);
        list.into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect()
    }

    /// Folders on the system disk that people own or everybody can write to: personal data, left out.
    fn personal_folders(&self) -> Vec<String> {
        let top = self.cfg.path("/");
        let Ok(root) = fs::symlink_metadata(&top) else { return Vec::new() };
        let mut skip: BTreeSet<String> = LEFT_OUT
            .iter()
            .filter_map(|p| p.strip_suffix("/*").filter(|p| !p.contains('*')).map(str::to_string))
            .collect();
        skip.extend(self.extra_excludes());
        let mut found = Vec::new();
        let mut todo = vec![PathBuf::from("/")];
        while let Some(dir) = todo.pop() {
            for e in fs::read_dir(self.cfg.path(&dir.to_string_lossy())).into_iter().flatten().flatten() {
                let Ok(m) = fs::symlink_metadata(e.path()) else { continue };
                let rel = dir.join(e.file_name());
                let text = rel.to_string_lossy().into_owned();
                if !m.is_dir() || m.dev() != root.dev() || skip.contains(&text) {
                    continue;
                }
                if m.mode() & 0o002 != 0 || (m.uid() >= 1000 && m.uid() != root.uid()) {
                    found.push(text);
                } else {
                    todo.push(rel);
                }
            }
        }
        found.sort();
        found
    }

    fn create_excludes(&self, extra: &[String]) -> Vec<String> {
        let escape = |p: &str| {
            p.chars().flat_map(|c| "*?[\\".contains(c).then_some('\\').into_iter().chain([c])).collect::<String>()
        };
        let mut v: Vec<String> = LEFT_OUT.iter().map(|r| format!("--exclude={r}")).collect();
        v.extend(self.swap_files().iter().map(|s| format!("--exclude={}", escape(s))));
        v.extend(extra.iter().map(|p| format!("--exclude={}/*", escape(p))));
        v
    }

    /// A copy of a separate /boot, so the kernels of the point stay with it.
    fn archive_boot(&self, to: &Path, link: Option<&Path>) -> Result<bool> {
        let boot = self.cfg.path("/boot");
        if !self.separate_boot() || !boot.is_dir() {
            return Ok(false);
        }
        self.private_dir(to)?;
        let (from, dest) = (format!("{}/", boot.display()), format!("{}/", to.display()));
        let link = link.filter(|l| l.is_dir()).map(|l| format!("--link-dest={}", l.display()));
        let mut a = vec![
            "-aHAXx", "--numeric-ids", "--modify-window=-1", "--exclude=/efi", "--exclude=/efi/*",
            "--exclude=/lost+found",
        ];
        a.extend(link.as_deref());
        a.extend([from.as_str(), dest.as_str()]);
        let out = self.tool(Tool::Rsync, &a)?;
        if !matches!(out.code, Some(0 | 24)) {
            return Err(HelperError::failed(format!("could not archive the separate /boot: {}", out.why())));
        }
        Ok(true)
    }

    fn meta(&self, id: &str, text: &str, kind: &str, pinned: bool, tree: &Path, more: Map<String, Value>) -> Value {
        let now = store::unix_now_f64();
        let (d, t) = store::local_time(now as u64);
        let running = fs::read_to_string(self.cfg.path("/proc/sys/kernel/osrelease")).unwrap_or_default();
        let mut m = json!({
            "id": id, "time": now, "created": format!("{d}T{t}"), "description": text, "type": kind,
            "pinned": pinned, "engine": self.kind.name(), "kernels": kernels_in(&tree.join("boot")),
            "running_kernel": running.trim(), "complete": true, "helper": env!("CARGO_PKG_VERSION"),
        });
        if let Some(o) = m.as_object_mut() {
            o.extend(more);
        }
        m
    }

    /// Make a point of the running system. Nothing half-made stays behind.
    pub fn create(
        &self,
        text: &str,
        kind: &str,
        pinned: bool,
        progress: OnProgress<'_>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value> {
        self.check_home()?;
        let meta = match self.kind {
            Kind::Copy => self.create_copy(text, kind, pinned, progress, stop)?,
            Kind::Btrfs => self.create_snapshot(text, kind, pinned, progress)?,
        };
        // The point is made; trouble with an old one does not take it back.
        let _ = self.prune(meta["id"].as_str().unwrap_or(""));
        self.measure();
        Ok(meta)
    }

    fn create_copy(
        &self,
        text: &str,
        kind: &str,
        pinned: bool,
        progress: OnProgress<'_>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value> {
        let store_path = self.store()?;
        let dir = self.private_dir(&store_path)?;
        // What an interrupted job left.
        for n in dir.names().map_err(failed)? {
            if n.to_str().is_some_and(|n| n.starts_with(".partial-") || n.starts_with(".deleting-")) {
                dir.remove_tree(&n);
            }
        }
        self.make_room()?;
        let id = self.new_id()?;
        let part = format!(".partial-{id}");
        let name = OsStr::new(&part);
        dir.mkdir(name, 0o700).map_err(failed)?;
        let made = self.fill_copy(&store_path.join(&part), &id, text, kind, pinned, progress, stop);
        let done = made.and_then(|(meta, pkgs)| {
            dir.rename_new(name, &dir, OsStr::new(&id)).map_err(failed)?;
            self.put(&meta, Some(&pkgs))?;
            Ok(meta)
        });
        if done.is_err() {
            dir.remove_tree(name);
            dir.remove_tree(OsStr::new(&id));
            self.drop_index(&id);
        }
        done
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_copy(
        &self,
        part: &Path,
        id: &str,
        text: &str,
        kind: &str,
        pinned: bool,
        progress: OnProgress<'_>,
        stop: &dyn Fn() -> bool,
    ) -> Result<(Value, BTreeMap<String, String>)> {
        let tree = part.join("root");
        fs::create_dir(&tree).map_err(failed)?;
        let previous = self
            .all()
            .iter()
            .rev()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .find(|id| self.tree(id).is_ok_and(|t| t.is_dir()));
        let personal = self.personal_folders();
        let mut extra = self.extra_excludes();
        extra.extend(personal.clone());
        let mut args: Vec<String> = [
            "-aHAXx", "--numeric-ids", "--modify-window=-1", "--info=progress2", "--no-inc-recursive", "--stats",
        ]
        .map(String::from)
        .to_vec();
        args.extend(self.create_excludes(&extra));
        if let Some(p) = &previous {
            args.push(format!("--link-dest={}", self.tree(p)?.display()));
        }
        args.push(self.cfg.path("/").to_string_lossy().into_owned());
        args.push(format!("{}/", tree.display()));
        let first = if previous.is_none() { " (first one: a full copy)" } else { "" };
        progress("copy", 0.0, &format!("Making the restore point{first}"));

        let floor = self.floor(self.space()?.0);
        let mut ended = None;
        let mut stats = Map::new();
        let mut last = 0;
        let mut watch = |line: Option<&str>| {
            match line {
                Some(l) => {
                    if let Some((k, n)) = stat_line(l) {
                        stats.insert(k.into(), n.into());
                    } else if let Some(p) = percent(l).filter(|p| *p != last) {
                        last = p;
                        progress("copy", f64::from(p), "");
                    }
                }
                // Free space that cannot be read stops the copy too: the disk must never fill up.
                None if (self.disk)().map_or(0, |d| d.1) < floor => ended = Some(ErrorKind::NoSpace),
                None => {}
            }
            if ended.is_none() && stop() {
                ended = Some(ErrorKind::Cancelled);
            }
            ended.is_some()
        };
        let list: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self
            .runner
            .run_io(Tool::Rsync, &list, Io { watch: Some(&mut watch), ..Io::default() })
            .map_err(HelperError::failed)?;
        match ended {
            Some(ErrorKind::Cancelled) => {
                return error(ErrorKind::Cancelled, "the restore point was not made (cancelled); nothing was kept")
            }
            Some(k) => {
                let floor = gb(floor);
                return error(k, format!("stopped: free space reached the safe floor ({floor}); the half-made point was removed"));
            }
            // 24: files vanished while they were copied, normal on a running system.
            None if !matches!(out.code, Some(0 | 24)) => {
                return Err(HelperError::failed(format!("rsync stopped: {}", out.why())))
            }
            None => {}
        }
        if let Some(m) = MARKERS.iter().find(|m| !tree.join(m).exists()) {
            return Err(HelperError::failed(format!("the copy is not a system (missing {m}); nothing was kept")));
        }
        let old_boot = previous.as_ref().and_then(|p| self.boot_archive(p).ok());
        if self.archive_boot(&part.join(BOOT_ARCHIVE), old_boot.as_deref())? {
            stats.insert("boot_archived".into(), true.into());
        }
        stats.insert("linked_to".into(), json!(previous));
        if !personal.is_empty() {
            stats.insert("auto_excludes".into(), json!(personal));
        }
        let meta = self.meta(id, text, kind, pinned, &tree, stats);
        // The copy carries its own description, so a lost index can be made again.
        write_json(&part.join("point.json"), &meta, 0o600)?;
        Ok((meta, packages(&tree)))
    }

    fn create_snapshot(&self, text: &str, kind: &str, pinned: bool, progress: OnProgress<'_>) -> Result<Value> {
        let store_path = self.store()?;
        let dir = self.private_dir(&store_path)?;
        let source = if self.own_subvolume() { self.cfg.path("/") } else { self.top_volume()?.join("@") };
        self.make_room()?;
        let id = self.new_id()?;
        progress("copy", 0.0, "Making the restore point (btrfs snapshot)");
        let (tree, source) = (store_path.join(&id), source.to_string_lossy().into_owned());
        let nested = self.nested(&source);
        self.must(Tool::Btrfs, &["subvolume", "snapshot", "-r", &source, &tree.to_string_lossy()])?;
        let boot = format!("{BOOT_ARCHIVE}-{id}");
        let finish = || {
            let mut more = Map::new();
            more.insert("new_bytes".into(), Value::Null);
            more.insert("nested_subvolumes".into(), json!(nested));
            if self.archive_boot(&store_path.join(&boot), None)? {
                more.insert("boot_archived".into(), true.into());
            }
            let meta = self.meta(&id, text, kind, pinned, &tree, more);
            self.put(&meta, Some(&packages(&tree)))?;
            Ok(meta)
        };
        let done: Result<Value> = finish();
        if done.is_err() {
            let _ = self.tool(Tool::Btrfs, &["subvolume", "delete", &tree.to_string_lossy()]);
            dir.remove_tree(OsStr::new(&boot));
            self.drop_index(&id);
        }
        progress("copy", 100.0, "");
        done
    }

    /// Subvolumes inside the system's one: not part of a snapshot, listed for the window.
    fn nested(&self, source: &str) -> Option<Vec<String>> {
        let out = self.tool(Tool::Btrfs, &["subvolume", "list", "-o", source]).ok().filter(|o| o.ok)?;
        let mut v: Vec<String> = out
            .stdout
            .lines()
            .filter_map(|l| l.split_once(" path "))
            .map(|(_, p)| p.trim().trim_start_matches("<FS_TREE>/").trim_start_matches("@/").to_string())
            .filter(|p| !p.starts_with('/') && !p.contains(char::is_control))
            .filter(|p| p.split('/').all(|s| !matches!(s, "" | "." | "..")))
            .collect();
        v.sort();
        Some(v)
    }

    // ---- deleting

    pub fn delete(&self, id: &str) -> Result<()> {
        if !is_id(id) {
            return invalid("not a restore point id");
        }
        let store_path = self.store()?;
        if store_path.is_dir() {
            let dir = self.private_dir(&store_path)?;
            let name = OsStr::new(id);
            if self.kind == Kind::Btrfs {
                if dir.exists(name).map_err(failed)? {
                    self.must(Tool::Btrfs, &["subvolume", "delete", &store_path.join(id).to_string_lossy()])?;
                }
                dir.remove_tree(OsStr::new(&format!("{BOOT_ARCHIVE}-{id}")));
            } else if dir.exists(name).map_err(failed)? {
                // Renamed first, so a half-deleted point is never offered.
                let gone = format!(".deleting-{id}");
                dir.rename_new(name, &dir, OsStr::new(&gone)).map_err(failed)?;
                self.drop_index(id);
                let left = dir.remove_tree(OsStr::new(&gone));
                if !left.is_empty() {
                    return Err(HelperError::failed(format!("{} items of {id} could not be deleted", left.len())));
                }
            }
        }
        self.drop_index(id);
        Ok(())
    }

    // ---- scheduling a restore

    pub fn pending(&self) -> Option<Value> {
        read_json(&self.state("pending.json"))
    }

    /// The restore the boot step is carrying out (or that was interrupted).
    pub fn running(&self) -> Option<Value> {
        read_json(&self.state("running.json"))
    }

    pub fn cancel_pending(&self) -> Result<bool> {
        match fs::remove_file(self.state("pending.json")) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(failed(e)),
        }
    }

    /// A restore only ever applies a complete system that would start on this computer.
    fn check_point(&self, id: &str) -> Result<()> {
        let tree = self.tree(id)?;
        if self.get(id).is_none() || !tree.is_dir() {
            return error(ErrorKind::NotFound, format!("there is no complete restore point {id}"));
        }
        self.private_dir(&self.store()?)?;
        self.check_home()?;
        if let Some(m) = MARKERS.iter().find(|m| !tree.join(m).exists()) {
            return error(ErrorKind::Damaged, format!("restore point {id} is damaged (missing {m}); it is never applied"));
        }
        if self.kind == Kind::Btrfs {
            let fstab = fs::read_to_string(self.cfg.path("/etc/fstab")).unwrap_or_default();
            let by_number = fstab.lines().any(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                matches!(f.as_slice(), [d, "/", "btrfs", o, ..] if !d.starts_with('#') && o.contains("subvolid="))
            });
            if by_number {
                return error(ErrorKind::Refused, "/etc/fstab mounts / by subvolume number; restoring needs subvol=@");
            }
        }
        self.check_kernels(id, &tree)?;
        self.check_tables(id, &tree)
    }

    /// With a separate /boot, one of its kernels needs its modules in the point.
    fn check_kernels(&self, id: &str, tree: &Path) -> Result<()> {
        if !self.separate_boot() {
            return Ok(());
        }
        let saved = self.boot_archive(id)?;
        let kernels = kernels_in(&if saved.is_dir() { saved } else { self.cfg.path("/boot") });
        let has = |v: &String| {
            ["usr/lib/modules", "lib/modules"].iter().any(|m| tree.join(m).join(v).join("modules.dep").is_file())
        };
        if kernels.is_empty() || kernels.iter().any(has) {
            return Ok(());
        }
        error(
            ErrorKind::Refused,
            format!("no kernel in /boot ({}) has its modules in restore point {id}: it would not start", kernels.join(", ")),
        )
    }

    /// Tags of the drives that are here; `None` = could not be told.
    fn known_devices(&self) -> Option<BTreeSet<(&'static str, String)>> {
        let mut known = BTreeSet::new();
        let mut asked = false;
        if let Ok(out) = self.runner.run(Tool::Blkid, &["-o", "export"]) {
            asked |= out.ok;
            for (k, v) in out.stdout.lines().filter_map(|l| l.split_once('=')) {
                known.extend(device_tag(&format!("{k}={}", v.trim())));
            }
        }
        for sub in ["by-uuid", "by-partuuid", "by-label", "by-partlabel"] {
            let dir = format!("/dev/disk/{sub}");
            for p in safety::list(&self.cfg.path(&dir)) {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                known.extend(device_tag(&format!("{dir}/{name}")));
                asked = true;
            }
        }
        asked.then_some(known)
    }

    /// The drives the point's fstab and crypttab need must exist, or the current tables must have a
    /// working entry for the same place (the boot step carries that over).
    fn check_tables(&self, id: &str, tree: &Path) -> Result<()> {
        let Some(known) = self.known_devices() else { return Ok(()) };
        let here = |spec: &str| device_tag(spec).is_none_or(|t| known.contains(&t));
        let mut missing = Vec::new();
        for (file, fstab) in [("etc/fstab", true), ("etc/crypttab", false)] {
            let entries = |base: &Path| -> Vec<(String, String, bool)> {
                let t = fs::read_to_string(base.join(file)).unwrap_or_default();
                t.lines().filter_map(|l| table_entry(l, fstab)).collect()
            };
            let now = entries(&self.cfg.path("/"));
            for (key, spec, needed) in entries(tree) {
                if needed && !here(&spec) && !now.iter().any(|(k, s, _)| *k == key && here(s)) {
                    missing.push(format!("{file} {key} ({spec})"));
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        missing.truncate(5);
        error(
            ErrorKind::Refused,
            format!("restore point {id} needs drives that are not here ({}): it would not start", missing.join(", ")),
        )
    }

    /// The step at the next start that carries the restore out. The package ships it switched off.
    fn ensure_boot_step(&self) -> Result<()> {
        let link = format!("/etc/systemd/system/sysinit.target.wants/{BOOT_UNIT}");
        if fs::symlink_metadata(self.cfg.path(&link)).is_ok() {
            return Ok(());
        }
        if !self.cfg.path(&format!("/usr/lib/systemd/system/{BOOT_UNIT}")).is_file() {
            return Err(HelperError::failed(format!(
                "the restore step at the next start ({BOOT_UNIT}) is not installed; nothing was scheduled"
            )));
        }
        self.must(Tool::Systemctl, &["enable", BOOT_UNIT]).map(drop).map_err(|e| {
            HelperError::failed(format!(
                "the restore step at the next start ({BOOT_UNIT}) could not be switched on: {}; nothing was scheduled",
                e.message
            ))
        })
    }

    pub fn schedule(&self, id: &str, uid: u32) -> Result<Value> {
        let free = self.space()?.1;
        if free < GB {
            return error(ErrorKind::NoSpace, format!("only {} free on the system disk: a restore needs room to work", gb(free)));
        }
        self.check_point(id)?;
        if self.state("running.json").exists() {
            return error(ErrorKind::Busy, "an interrupted restore is still waiting for the next start");
        }
        self.ensure_boot_step()?;
        let p = json!({"id": id, "requested": store::unix_now_f64(), "by_uid": uid, "engine": self.kind.name()});
        write_json(&self.state("pending.json"), &p, 0o644)?;
        Ok(p)
    }

    /// The timer follows the settings.
    pub fn apply_schedule(&self, now: &Map<String, Value>) -> Result<Value> {
        let when = now.get("schedule").and_then(Value::as_str).filter(|s| matches!(*s, "daily" | "weekly"));
        let on = when.filter(|_| now.get("enabled") == Some(&Value::Bool(true)));
        if let Some(when) = on {
            let file = self.cfg.path(TIMER_DROPIN);
            let text = format!(
                "# written by the NFUA restore helper (Configure); removed with its install.py --undo\n\
                 [Timer]\nOnCalendar=\nOnCalendar={when}\n"
            );
            store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)
                .and_then(|()| store::write_atomic(&file, text.as_bytes(), 0o644))
                .map_err(failed)?;
        }
        self.tool(Tool::Systemctl, &["daemon-reload"])?;
        let out = self.tool(Tool::Systemctl, &[if on.is_some() { "enable" } else { "disable" }, "--now", TIMER])?;
        Ok(json!({"enabled": on.is_some(), "rc": out.code.unwrap_or(-1)}))
    }
}

/// The numbers the copy program prints at its end.
fn stat_line(l: &str) -> Option<(&'static str, u64)> {
    const LINES: &[(&str, &str)] = &[
        ("Number of files: ", "files"),
        ("Total file size: ", "total_bytes"),
        ("Total transferred file size: ", "new_bytes"),
        ("Number of regular files transferred: ", "new_files"),
    ];
    LINES.iter().find_map(|(p, k)| {
        let n = l.trim().strip_prefix(p)?.split_whitespace().next()?;
        let digits: String = n.chars().filter(char::is_ascii_digit).collect();
        Some((*k, digits.parse().ok()?))
    })
}

/// `  1,234  42%  10.00MB/s` -> 42
fn percent(l: &str) -> Option<u8> {
    l.split_whitespace().find_map(|w| w.strip_suffix('%')?.parse().ok()).map(|p: u8| p.min(100))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ok, temp_root, MockRunner};

    #[test]
    fn ids_and_tokens_are_never_paths() {
        assert!(is_id("20260131-235958") && is_id("20260131-235958-2") && is_id("20260131-235958-999"));
        for no in ["", "..", "20260131", "20260131-235958-", "20260131-235958-1000", "20260131-23595a", "20260131-235958/..", "20260131-235958-1-1", "20260131-235958\n"] {
            assert!(!is_id(no), "{no:?}");
        }
        assert!(is_token("a-B_1.x") && !is_token("") && !is_token("a/b") && !is_token(&"a".repeat(65)));
        assert_eq!(clean_description(&json!(" a\n\tb  c ")).unwrap(), "a b c");
        assert!(clean_description(&json!("\n")).is_err() && clean_description(&json!(5)).is_err());
    }

    #[test]
    fn settings_are_checked_and_merged() {
        let r = temp_root("pt-set");
        let cfg = r.config();
        for bad in [
            json!({}), json!([]), json!({"other": 1}), json!({"enabled": 1}), json!({"keep_count": 0}),
            json!({"keep_count": 1.5}), json!({"schedule": "hourly"}), json!({"extra_excludes": "x"}),
            json!({"extra_excludes": ["rel"]}), json!({"extra_excludes": ["/a/../b"]}),
            json!({"extra_excludes": ["/a*"]}), json!({"extra_excludes": ["/etc/"]}), json!({"extra_excludes": ["/"]}),
        ] {
            assert!(check_settings(&bad).is_err(), "{bad}");
        }
        assert_eq!(load_settings(&cfg)["enabled"], false);
        let c = check_settings(&json!({"enabled": true, "extra_excludes": ["/opt/big/"]})).unwrap();
        save_settings(&cfg, &c).unwrap();
        let now = load_settings(&cfg);
        assert_eq!((&now["enabled"], &now["extra_excludes"], &now["keep_count"]), (&json!(true), &json!(["/opt/big"]), &json!(10)));
        // A broken file switches protection off rather than guessing.
        r.write(CONF, "{\"enabled\": \"yes\"}");
        assert_eq!(load_settings(&cfg)["enabled"], false);
        assert!(load_settings(&cfg).contains_key("error"));
    }

    #[test]
    fn the_job_lock_is_exclusive() {
        let r = temp_root("pt-lock");
        let one = JobLock::take(&r.config(), Duration::ZERO).unwrap();
        assert_eq!(JobLock::take(&r.config(), Duration::ZERO).err().unwrap().kind, ErrorKind::Busy);
        drop(one);
        assert!(JobLock::take(&r.config(), Duration::ZERO).is_ok());
    }

    #[test]
    fn the_snapshot_folder_is_closed_and_never_a_link() {
        let r = temp_root("pt-dir");
        let p = Points::new(&r.config(), MockRunner::new(|_, _| ok("")), Arc::new(|| Ok((0, 0))));
        let dir = r.path(SNAPSHOTS);
        let mode = || fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        p.private_dir(&dir).unwrap();
        assert_eq!(mode(), 0o700);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        p.private_dir(&dir).unwrap();
        assert_eq!(mode(), 0o700);
        fs::remove_dir(&dir).unwrap();
        r.write("/elsewhere/x", "");
        r.link(SNAPSHOTS, r.path("/elsewhere").to_str().unwrap());
        assert!(p.private_dir(&dir).is_err());
    }

    #[test]
    fn output_of_the_copy_program() {
        assert_eq!(percent("  1,234,567  42%  10.00MB/s    0:00:01 (xfr#1, to-chk=0/1)"), Some(42));
        assert_eq!(percent("nothing"), None);
        assert_eq!(stat_line("Number of files: 1,234 (reg: 1)"), Some(("files", 1234)));
        assert_eq!(stat_line("Total transferred file size: 5 bytes"), Some(("new_bytes", 5)));
    }

    #[test]
    fn tables_name_their_drives() {
        assert_eq!(device_tag("UUID=AB-1"), Some(("uuid", "ab-1".into())));
        assert_eq!(device_tag("/dev/disk/by-label/My\\040Disk"), Some(("label", "My Disk".into())));
        assert_eq!(device_tag("/dev/sda1"), None);
        assert_eq!(table_entry("UUID=1 none swap sw 0 0", true), Some(("swap".into(), "UUID=1".into(), true)));
        assert_eq!(table_entry("UUID=1 /d ext4 rw,nofail 0 0", true).unwrap().2, false);
        assert_eq!(table_entry("root UUID=1 none luks", false).unwrap().0, "root");
        assert_eq!(table_entry("# x y z w", true), None);
    }
}
