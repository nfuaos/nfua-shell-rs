//! Mount-table lookups so the menu never stats a path that lives on a share.
//!
//! A `stat` on an offline SMB/NFS share (or on a systemd automount point whose share is
//! offline) blocks in the kernel until the network timeout. The menu reads recent files and
//! pins on every open, on the UI thread, so every such path is classified against
//! `/proc/self/mountinfo` first and the remote ones are never touched.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Filesystems whose metadata calls can block on the network. `autofs` is included because
/// the first access to an automount point mounts the share behind it (the second PC's
/// shares are systemd automounts), so touching it is as slow as touching the share.
const REMOTE_FS: &[&str] = &[
    "autofs",
    "cifs",
    "smb3",
    "smbfs",
    "nfs",
    "nfs4",
    "sshfs",
    "fuse.sshfs",
    "fuse.rclone",
    "rclone",
    "davfs",
    "fuse.davfs2",
    "ncpfs",
    "afs",
    "9p",
    "ceph",
    "fuse.ceph",
    "glusterfs",
    "fuse.glusterfs",
    "fuse.gvfsd-fuse",
    "curlftpfs",
    "fuse.curlftpfs",
    "fuse.s3fs",
    "lustre",
];

pub fn is_remote_fs(fstype: &str) -> bool {
    REMOTE_FS.contains(&fstype)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MountEntry {
    point: PathBuf,
    fstype: String,
}

#[derive(Debug, Default, Clone)]
pub struct MountTable {
    entries: Vec<MountEntry>,
}

/// Decode the kernel's octal escapes in mountinfo fields (`\040` space, `\011` tab,
/// `\012` newline, `\134` backslash).
fn unescape_octal(field: &str) -> OsString {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (u32::from(b[i + 1] - b'0') << 6)
                | (u32::from(b[i + 2] - b'0') << 3)
                | u32::from(b[i + 3] - b'0');
            if let Ok(byte) = u8::try_from(v) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    OsString::from_vec(out)
}

impl MountTable {
    /// Parse `/proc/<pid>/mountinfo` text. Malformed lines are skipped.
    pub fn parse(text: &str) -> Self {
        let mut entries = Vec::new();
        for line in text.lines() {
            let fields: Vec<&str> = line.split(' ').collect();
            if fields.len() < 7 {
                continue;
            }
            // Optional fields run from index 6 up to the lone "-" separator.
            let Some(sep) = fields.iter().skip(6).position(|f| *f == "-").map(|p| p + 6) else {
                continue;
            };
            let Some(fstype) = fields.get(sep + 1) else {
                continue;
            };
            let point = PathBuf::from(unescape_octal(fields[4]));
            if !point.is_absolute() {
                continue;
            }
            entries.push(MountEntry {
                point,
                fstype: (*fstype).to_string(),
            });
        }
        Self { entries }
    }

    /// Filesystem type of the mount that holds `path` (longest mount point that is a
    /// component-wise prefix; the later line wins a tie because it is stacked on top).
    pub fn fs_type_for(&self, path: &Path) -> Option<&str> {
        let mut best: Option<&MountEntry> = None;
        for e in &self.entries {
            if path.starts_with(&e.point)
                && best.is_none_or(|b| e.point.as_os_str().len() >= b.point.as_os_str().len())
            {
                best = Some(e);
            }
        }
        best.map(|e| e.fstype.as_str())
    }

    /// True when `path` is on a remote filesystem, or when a remote filesystem is mounted on
    /// `path` itself or anywhere along it.
    pub fn is_remote(&self, path: &Path) -> bool {
        self.fs_type_for(path).is_some_and(is_remote_fs)
    }
}

/// Process-wide parsed mount table, re-read only after the kernel reports a mount change.
struct MountCache {
    /// Kept open: the kernel flags it `POLLPRI | POLLERR` once the mount table changes.
    watch: Option<fs::File>,
    table: Arc<MountTable>,
}

impl MountCache {
    fn load() -> Self {
        // Open the watch before reading so a change in between still flags the fd.
        let watch = fs::File::open("/proc/self/mountinfo").ok();
        Self {
            watch,
            table: Arc::new(read_table()),
        }
    }

    fn changed(&self) -> bool {
        let Some(ref f) = self.watch else {
            return true;
        };
        let mut pfd = libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLPRI,
            revents: 0,
        };
        // SAFETY: one valid pollfd, zero timeout.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        rc != 0 && (rc < 0 || pfd.revents & (libc::POLLPRI | libc::POLLERR) != 0)
    }
}

fn read_table() -> MountTable {
    fs::read_to_string("/proc/self/mountinfo")
        .map(|t| MountTable::parse(&t))
        .unwrap_or_default()
}

static CACHE: OnceLock<Mutex<MountCache>> = OnceLock::new();

/// Current mount table. Costs one zero-timeout `poll` unless the mounts changed.
pub fn current() -> Arc<MountTable> {
    let cache = CACHE.get_or_init(|| Mutex::new(MountCache::load()));
    let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
    if c.changed() {
        *c = MountCache::load();
    }
    Arc::clone(&c.table)
}

/// What is known about a path without touching any remote filesystem.
#[derive(Debug)]
pub enum Probe {
    /// On a local filesystem; metadata of the final (symlink-resolved) target.
    Local(fs::Metadata),
    /// Local and absent (or a dangling / looping symlink, or a relative path).
    Missing,
    /// On, or resolves into, a remote filesystem. Not stat'ed.
    Remote,
}

impl Probe {
    pub fn is_dir(&self) -> bool {
        matches!(self, Probe::Local(m) if m.is_dir())
    }
}

/// Resolve `path` one component at a time with `lstat`/`readlink`, checking each prefix
/// against `table` before touching it. Symlinks that lead onto a share are caught too.
pub fn probe_with(table: &MountTable, path: &Path) -> Probe {
    if !path.is_absolute() {
        return Probe::Missing;
    }
    let mut pending: Vec<OsString> = Vec::new();
    push_components(&mut pending, path);
    let mut cur = PathBuf::from("/");
    if table.is_remote(&cur) {
        return Probe::Remote;
    }
    let mut hops = 0u32;
    let mut last = None;
    while let Some(comp) = pending.pop() {
        if comp.as_os_str() == OsStr::new("..") {
            cur.pop();
            last = None;
            continue;
        }
        let cand = cur.join(&comp);
        if table.is_remote(&cand) {
            return Probe::Remote;
        }
        let Ok(meta) = fs::symlink_metadata(&cand) else {
            return Probe::Missing;
        };
        if meta.file_type().is_symlink() {
            hops += 1;
            let Ok(target) = fs::read_link(&cand) else {
                return Probe::Missing;
            };
            if hops > 40 {
                return Probe::Missing;
            }
            if target.is_absolute() {
                cur = PathBuf::from("/");
            }
            push_components(&mut pending, &target);
            last = None;
            continue;
        }
        cur = cand;
        last = Some(meta);
    }
    match last {
        Some(m) => Probe::Local(m),
        // Path was `/` or ended in `..`: one last local stat of the directory we landed on.
        None => fs::metadata(&cur).map_or(Probe::Missing, Probe::Local),
    }
}

/// Push `p`'s normal components onto the stack so that the first one pops first.
fn push_components(stack: &mut Vec<OsString>, p: &Path) {
    let comps: Vec<OsString> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            Component::ParentDir => Some(OsString::from("..")),
            _ => None,
        })
        .collect();
    stack.extend(comps.into_iter().rev());
}

pub fn probe(path: &Path) -> Probe {
    probe_with(&current(), path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
35 22 0:33 / /mnt rw,relatime shared:9 - tmpfs tmpfs rw
50 35 0:40 / /mnt/desktop/16TB\\040Share rw,relatime shared:21 - autofs systemd-1 rw,fd=60,direct
51 35 0:41 / /mnt/desktop/CAMERA rw,relatime shared:22 - autofs systemd-1 rw,fd=62,direct
90 51 0:77 / /mnt/desktop/CAMERA rw,relatime shared:40 - cifs //10.0.0.2/CAMERA rw,vers=3.1.1
60 22 0:50 / /home/u/nas rw,relatime master:3 shared:7 - nfs4 srv:/export rw
61 22 0:51 / /home/u/nas-local rw,relatime - ext4 /dev/sdb1 rw
62 22 0:52 / /run/user/1000/gvfs rw,nosuid - fuse.gvfsd-fuse gvfsd-fuse rw
63 22 0:53 / /srv/tab\\011and\\134slash rw - sshfs u@h:/ rw
garbage line
64 22 0:54 / relative rw - cifs x rw
";

    #[test]
    fn parses_fields_and_optional_tags() {
        let t = MountTable::parse(SAMPLE);
        assert_eq!(
            t.entries.len(),
            9,
            "garbage and relative mount points are skipped"
        );
        assert_eq!(t.fs_type_for(Path::new("/etc/passwd")), Some("ext4"));
        assert_eq!(t.fs_type_for(Path::new("/home/u/nas/a.txt")), Some("nfs4"));
        assert_eq!(
            t.fs_type_for(Path::new("/run/user/1000/gvfs/smb-share:x/y")),
            Some("fuse.gvfsd-fuse")
        );
    }

    #[test]
    fn octal_escaped_mount_points_match() {
        let t = MountTable::parse(SAMPLE);
        assert!(t.is_remote(Path::new("/mnt/desktop/16TB Share/movie.mkv")));
        assert!(t.is_remote(Path::new("/mnt/desktop/16TB Share")));
        assert!(!t.is_remote(Path::new("/mnt/desktop/16TB\\040Share/x")));
        assert!(t.is_remote(Path::new("/srv/tab\tand\\slash/f")));
        assert_eq!(
            unescape_octal("a\\040b\\012c\\9"),
            OsString::from("a b\nc\\9")
        );
        assert_eq!(unescape_octal("end\\04"), OsString::from("end\\04"));
    }

    #[test]
    fn longest_prefix_is_component_wise_and_stacked_mount_wins() {
        let t = MountTable::parse(SAMPLE);
        // `/home/u/nas-local` shares a string prefix with `/home/u/nas` but not a path prefix.
        assert_eq!(
            t.fs_type_for(Path::new("/home/u/nas-local/f")),
            Some("ext4")
        );
        assert!(!t.is_remote(Path::new("/home/u/nas-local/f")));
        // cifs is stacked on the automount point: the later line wins.
        assert_eq!(
            t.fs_type_for(Path::new("/mnt/desktop/CAMERA/a.jpg")),
            Some("cifs")
        );
        // The parent of the automount points is a local tmpfs.
        assert!(!t.is_remote(Path::new("/mnt/desktop")));
        assert!(!t.is_remote(Path::new("/mnt/desktop/Torrent")));
    }

    #[test]
    fn probe_never_touches_remote_paths_and_follows_local_symlinks() {
        let base = std::env::temp_dir().join(format!("nfua-sm-mounts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("real")).unwrap();
        fs::write(base.join("real/f.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        std::os::unix::fs::symlink("../share/deep", base.join("real/to-share")).unwrap();
        std::os::unix::fs::symlink(base.join("loop"), base.join("loop")).unwrap();
        let text = format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 0:9 / {} rw - cifs //h/s rw\n",
            base.join("share").display()
        );
        let t = MountTable::parse(&text);

        assert!(matches!(probe_with(&t, &base.join("link/f.txt")), Probe::Local(m) if m.is_file()));
        assert!(probe_with(&t, &base.join("link")).is_dir());
        assert!(probe_with(&t, &base.join("real/../real")).is_dir());
        // The share dir does not even exist: a Remote answer proves nothing was stat'ed.
        assert!(matches!(
            probe_with(&t, &base.join("share/x.mkv")),
            Probe::Remote
        ));
        assert!(matches!(
            probe_with(&t, &base.join("link/to-share/a")),
            Probe::Remote
        ));
        assert!(matches!(
            probe_with(&t, &base.join("real/nope")),
            Probe::Missing
        ));
        assert!(matches!(
            probe_with(&t, &base.join("loop/x")),
            Probe::Missing
        ));
        assert!(matches!(
            probe_with(&t, Path::new("relative/x")),
            Probe::Missing
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn live_table_is_cached_until_mounts_change() {
        let a = current();
        let b = current();
        assert!(
            Arc::ptr_eq(&a, &b),
            "unchanged mounts must reuse the parsed table"
        );
        assert!(a.fs_type_for(Path::new("/")).is_some());
    }
}
