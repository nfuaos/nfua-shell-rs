//! Drive / mount identification, UUID resolution, free space, and hard-link testing
//! mirroring `nfua_backup.drives`.

use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::safety;

pub const NETWORK_FS: &[&str] = &[
    "cifs",
    "smb3",
    "smbfs",
    "nfs",
    "nfs4",
    "sshfs",
    "fuse.sshfs",
    "davfs",
    "fuse.rclone",
];

pub const NO_LINKS_FS: &[&str] = &["vfat", "msdos", "exfat", "fat", "fuse.exfat"];

pub const PSEUDO_FS: &[&str] = &[
    "proc",
    "sysfs",
    "tmpfs",
    "devtmpfs",
    "cgroup",
    "cgroup2",
    "overlay",
    "squashfs",
    "autofs",
    "fusectl",
    "securityfs",
    "pstore",
    "bpf",
    "debugfs",
    "tracefs",
    "configfs",
    "mqueue",
    "hugetlbfs",
    "efivarfs",
    "binfmt_misc",
    "nsfs",
    "ramfs",
    "devpts",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "rpc_pipefs",
    "selinuxfs",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountEntry {
    pub mount: String,
    pub fstype: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveInfo {
    pub path: String,
    pub mount: String,
    pub fstype: String,
    pub source: String,
    pub uuid: Option<String>,
    pub label: Option<String>,
    pub subpath: String,
    pub network: bool,
    pub links: bool,
}

fn unescape_mount(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Read mounts from `$NFUA_BACKUP_MOUNTINFO` or `/proc/self/mountinfo`, longest mount point first.
pub fn mounts() -> Vec<MountEntry> {
    let p = env::var_os("NFUA_BACKUP_MOUNTINFO")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc/self/mountinfo"));
    let mut out = Vec::new();
    let Ok(text) = fs::read_to_string(&p) else {
        return out;
    };
    for line in text.lines() {
        let Some((a, b)) = line.split_once(" - ") else {
            continue;
        };
        let left: Vec<&str> = a.split_whitespace().collect();
        let right: Vec<&str> = b.split_whitespace().collect();
        if left.len() < 5 || right.len() < 2 {
            continue;
        }
        out.push(MountEntry {
            mount: unescape_mount(left[4]),
            fstype: right[0].to_string(),
            source: unescape_mount(right[1]),
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.mount.len()));
    out
}

/// Map `realpath(device) -> uuid` from `$NFUA_BACKUP_BYUUID` or `/dev/disk/by-uuid`.
pub fn uuids() -> HashMap<PathBuf, String> {
    let dir = env::var_os("NFUA_BACKUP_BYUUID")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/disk/by-uuid"));
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let real = safety::realpath_lenient(&entry.path());
        out.insert(real, name);
    }
    out
}

/// Map `realpath(device) -> label` from `$NFUA_BACKUP_BYLABEL` or `/dev/disk/by-label`.
pub fn labels() -> HashMap<PathBuf, String> {
    let dir = env::var_os("NFUA_BACKUP_BYLABEL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/disk/by-label"));
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let decoded = unescape_mount(&name.replace("\\x20", " "));
        let real = safety::realpath_lenient(&entry.path());
        out.insert(real, decoded);
    }
    out
}

/// Find the mount entry containing `path`.
pub fn mount_of(path: &Path, table: Option<&[MountEntry]>) -> Option<MountEntry> {
    let real = safety::realpath_lenient(path);
    let real_s = real.to_string_lossy();
    let owned;
    let list = match table {
        Some(t) => t,
        None => {
            owned = mounts();
            &owned
        }
    };
    for m in list {
        let mp = m.mount.as_str();
        if mp == "/" || real_s == mp || real_s.starts_with(&format!("{}/", mp.trim_end_matches('/')))
        {
            return Some(m.clone());
        }
    }
    None
}

/// Identify drive/mount metadata of an existing folder.
pub fn identify(path: &Path) -> DriveInfo {
    let real = safety::realpath_lenient(path);
    let m = mount_of(&real, None).unwrap_or(MountEntry {
        mount: "/".to_string(),
        fstype: String::new(),
        source: String::new(),
    });
    let dev = if m.source.starts_with('/') {
        Some(safety::realpath_lenient(Path::new(&m.source)))
    } else {
        None
    };
    let uid = dev.as_ref().and_then(|d| uuids().get(d).cloned());
    let label = dev.as_ref().and_then(|d| labels().get(d).cloned());
    let subpath = match real.strip_prefix(&m.mount) {
        Ok(rel) => {
            let s = rel.to_string_lossy().to_string();
            if s == "." {
                String::new()
            } else {
                s
            }
        }
        Err(_) => String::new(),
    };
    let network = NETWORK_FS.contains(&m.fstype.as_str());
    let links = !NO_LINKS_FS.contains(&m.fstype.as_str());
    DriveInfo {
        path: real.to_string_lossy().to_string(),
        mount: m.mount,
        fstype: m.fstype,
        source: m.source,
        uuid: uid,
        label,
        subpath,
        network,
        links,
    }
}

pub fn same_drive(info: &DriveInfo, remembered: &Map<String, Value>) -> bool {
    if remembered.is_empty() {
        return true;
    }
    if let Some(ruuid) = remembered.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return info.uuid.as_deref() == Some(ruuid);
    }
    if let Some(rsrc) = remembered.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let rfst = remembered.get("fstype").and_then(Value::as_str).unwrap_or("");
        return info.source == rsrc && info.fstype == rfst;
    }
    true
}

/// Resolve `target` against `remembered` drive metadata.
/// Returns `Ok(resolved_path)` or `Err(reason)`.
pub fn resolve(target: &str, remembered: &Map<String, Value>) -> Result<PathBuf, String> {
    if target.is_empty() {
        return Err("No backup location chosen yet.".to_string());
    }
    let tp = Path::new(target);
    if tp.is_dir() {
        let info = identify(tp);
        let rem_sub = remembered
            .get("subpath")
            .and_then(Value::as_str)
            .unwrap_or(&info.subpath);
        if same_drive(&info, remembered) && (remembered.is_empty() || info.subpath == rem_sub) {
            return Ok(tp.to_path_buf());
        }
    }
    if let Some(ruuid) = remembered.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let umap = uuids();
        let sub = remembered.get("subpath").and_then(Value::as_str).unwrap_or("");
        for m in mounts() {
            if m.source.starts_with('/') {
                let real_src = safety::realpath_lenient(Path::new(&m.source));
                if umap.get(&real_src).map(String::as_str) == Some(ruuid) {
                    let cand = if sub.is_empty() {
                        PathBuf::from(&m.mount)
                    } else {
                        PathBuf::from(&m.mount).join(sub)
                    };
                    if cand.is_dir() {
                        return Ok(cand);
                    }
                }
            }
        }
        let label = remembered
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(ruuid);
        return Err(format!("The backup drive ({label}) is not connected."));
    }
    if let Some(rsrc) = remembered.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Err(format!("The network location {rsrc} is not connected."));
    }
    Err(format!("The backup folder {target} is not there."))
}

/// Free bytes on the filesystem containing `path` (honoring `$NFUA_BACKUP_FREE`).
pub fn free_bytes(path: &Path) -> Option<u64> {
    if let Ok(v) = env::var("NFUA_BACKUP_FREE") {
        if !v.is_empty() {
            if let Ok(n) = v.trim().parse::<u64>() {
                return Some(n);
            }
        }
    }
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc == 0 {
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    } else {
        None
    }
}

/// `(free_bytes, total_bytes)` on the filesystem containing `path` (honoring `$NFUA_BACKUP_FREE`).
pub fn space_bytes(path: &Path) -> Option<(u64, u64)> {
    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    let (fs_free, fs_total) = if rc == 0 {
        let free = (st.f_bavail as u64).saturating_mul(st.f_frsize as u64);
        let total = (st.f_blocks as u64).saturating_mul(st.f_frsize as u64);
        (Some(free), Some(total))
    } else {
        (None, None)
    };
    if let Ok(v) = env::var("NFUA_BACKUP_FREE") {
        if !v.is_empty() {
            if let Ok(n) = v.trim().parse::<u64>() {
                let total = fs_total.unwrap_or(n).max(n);
                return Some((n, total));
            }
        }
    }
    Some((fs_free?, fs_total?))
}

/// Test whether hard links work inside `folder` (honoring `$NFUA_BACKUP_NOLINKS`).
pub fn links_work(folder: &Path) -> bool {
    static LINK_SEQ: AtomicU64 = AtomicU64::new(0);
    if env::var_os("NFUA_BACKUP_NOLINKS").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    let pid = std::process::id();
    let seq = LINK_SEQ.fetch_add(1, Ordering::Relaxed);
    let a = folder.join(format!(".nfua-link-test-{pid}-{seq}-a"));
    let b = folder.join(format!(".nfua-link-test-{pid}-{seq}-b"));
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&a)
        .is_ok();
    let ok = created && fs::hard_link(&a, &b).is_ok();
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    ok
}

/// List non-system, non-home mounted drives for the Location picker dialog.
pub fn candidate_drives(home_dir: &Path) -> Vec<(String, String, String, Option<u64>)> {
    let home_dev = identify(home_dir);
    let mut out = Vec::new();
    for m in mounts() {
        if PSEUDO_FS.contains(&m.fstype.as_str())
            || matches!(m.mount.as_str(), "/" | "/boot" | "/boot/efi")
            || m.mount.starts_with("/proc")
            || m.mount.starts_with("/sys")
            || m.mount.starts_with("/dev")
            || m.mount.starts_with("/snap")
            || m.mount.starts_with("/var/lib")
            || m.mount.starts_with("/run/user")
            || m.mount.starts_with("/boot")
        {
            continue;
        }
        if m.mount == home_dev.mount {
            continue;
        }
        let mp = Path::new(&m.mount);
        let info = identify(mp);
        let free = free_bytes(mp);
        let name = info
            .label
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                mp.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| m.mount.clone());
        let kind = if info.network {
            "network".to_string()
        } else {
            m.fstype.clone()
        };
        out.push((name, m.mount, kind, free));
    }
    out
}
