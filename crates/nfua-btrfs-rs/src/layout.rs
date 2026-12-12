//! The btrfs subvolume layout of an NFUA OS install. One source of truth for the installer (mkfs,
//! mounts, fstab) and the root helper (detection, snapshots, rollback).

/// One subvolume of an NFUA OS btrfs install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subvol {
    /// Name below the top level (subvolid 5).
    pub name: &'static str,
    /// Mount point.
    pub mount: &'static str,
    /// Per-mount VFS flags only (btrfs ignores per-subvolume compress / nodatacow).
    pub extra_opts: &'static str,
    /// True only for `@`: everything else survives a rollback.
    pub in_rollback: bool,
}

/// `noatime` matters: atime writes would churn every snapshot through copy-on-write.
pub const OPTS: &str = "defaults,noatime,compress=zstd:1";

/// Layout v2. Order = mount order (parents first).
pub const LAYOUT_V2: &[Subvol] = &[
    Subvol { name: "@", mount: "/", extra_opts: "", in_rollback: true },
    Subvol { name: "@home", mount: "/home", extra_opts: "", in_rollback: false },
    Subvol { name: "@var_log", mount: "/var/log", extra_opts: "", in_rollback: false },
    Subvol { name: "@var_cache", mount: "/var/cache", extra_opts: "", in_rollback: false },
    Subvol { name: "@snapshots", mount: "/.snapshots", extra_opts: ",nosuid,nodev,noexec", in_rollback: false },
];

/// Layout v1 (older installs): detected and supported forever, never renamed.
pub const LAYOUT_V1: &[Subvol] = &[
    Subvol { name: "@", mount: "/", extra_opts: "", in_rollback: true },
    Subvol { name: "@home", mount: "/home", extra_opts: "", in_rollback: false },
    Subvol { name: "@log", mount: "/var/log", extra_opts: "", in_rollback: false },
    Subvol { name: "@restore", mount: "/var/lib/nfua-restore/snapshots", extra_opts: ",nosuid,nodev", in_rollback: false },
];

/// Where the snapshot store is mounted, in detection order.
pub const STORE_MOUNTS: &[&str] = &["/.snapshots", "/var/lib/nfua-restore/snapshots"];
/// The store of the oldest layout: reached through the top level.
pub const STORE_TOPLEVEL_FALLBACK: &str = "@nfua-restore";
/// Debconf's database lives in `/var/cache`, but it is state, not cache: it is copied next to each
/// snapshot and written back by a rollback, or debconf and dpkg disagree afterwards.
pub const ROLLED_BACK_OUTSIDE_ROOT: &[&str] =
    &["/var/cache/debconf/config.dat", "/var/cache/debconf/templates.dat", "/var/cache/debconf/passwords.dat"];

/// Which layout an install has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    V2,
    V1,
    /// `@` only; the store is `@nfua-restore` reached through the top level.
    TopLevel,
    /// Not a btrfs `@` root.
    None,
}

impl Layout {
    pub fn name(self) -> Option<&'static str> {
        match self {
            Layout::V2 => Some("v2"),
            Layout::V1 => Some("v1"),
            Layout::TopLevel => Some("top-level"),
            Layout::None => None,
        }
    }

    /// The subvolume of the store as seen from the top level.
    pub fn store_subvol(self) -> &'static str {
        match self {
            Layout::V2 => "@snapshots",
            Layout::V1 => "@restore",
            Layout::TopLevel | Layout::None => STORE_TOPLEVEL_FALLBACK,
        }
    }

    /// Where the store is mounted, when it has its own mount.
    pub fn store_mount(self) -> Option<&'static str> {
        match self {
            Layout::V2 => Some(STORE_MOUNTS[0]),
            Layout::V1 => Some(STORE_MOUNTS[1]),
            Layout::TopLevel | Layout::None => None,
        }
    }

    /// The layout from the btrfs mounts of a system: `(mount point, subvolume path)` pairs.
    pub fn detect<'a>(root_subvol: Option<&str>, btrfs_mounts: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        if root_subvol.map(|s| s.trim_start_matches('/')) != Some("@") {
            return Layout::None;
        }
        let mounts: Vec<(&str, &str)> = btrfs_mounts.into_iter().collect();
        for (layout, point) in [(Layout::V2, STORE_MOUNTS[0]), (Layout::V1, STORE_MOUNTS[1])] {
            if mounts.iter().any(|(p, _)| *p == point) {
                return layout;
            }
        }
        Layout::TopLevel
    }
}

/// One fstab line of a subvolume (`UUID=<fs>` with the given options).
pub fn fstab_line(fs_uuid: &str, sv: &Subvol) -> String {
    format!("UUID={fs_uuid}  {}  btrfs  {OPTS},subvol={}{}  0 0", sv.mount, sv.name, sv.extra_opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_v2_mount_order_parents_first() {
        for (i, a) in LAYOUT_V2.iter().enumerate() {
            for b in &LAYOUT_V2[i + 1..] {
                assert!(!a.mount.starts_with(&format!("{}/", b.mount.trim_end_matches('/'))), "{} before {}", a.mount, b.mount);
            }
        }
        assert_eq!(LAYOUT_V2[0].name, "@");
        assert_eq!(LAYOUT_V2.iter().filter(|s| s.in_rollback).count(), 1);
        let names: Vec<&str> = LAYOUT_V2.iter().map(|s| s.name).collect();
        assert_eq!(names, ["@", "@home", "@var_log", "@var_cache", "@snapshots"]);
    }

    #[test]
    fn detection_from_mounts() {
        assert_eq!(Layout::detect(Some("/@"), [("/", "/@"), ("/.snapshots", "/@snapshots")]), Layout::V2);
        assert_eq!(Layout::detect(Some("/@"), [("/", "/@"), ("/var/lib/nfua-restore/snapshots", "/@restore")]), Layout::V1);
        assert_eq!(Layout::detect(Some("/@"), [("/", "/@")]), Layout::TopLevel);
        assert_eq!(Layout::detect(Some("/"), [("/", "/")]), Layout::None);
        assert_eq!(Layout::detect(None, []), Layout::None);
        assert_eq!(Layout::V2.store_subvol(), "@snapshots");
        assert_eq!(Layout::V1.store_mount(), Some("/var/lib/nfua-restore/snapshots"));
    }

    #[test]
    fn fstab_lines_never_use_subvolid() {
        let l = fstab_line("abc", &LAYOUT_V2[4]);
        assert_eq!(l, "UUID=abc  /.snapshots  btrfs  defaults,noatime,compress=zstd:1,subvol=@snapshots,nosuid,nodev,noexec  0 0");
        assert!(LAYOUT_V2.iter().chain(LAYOUT_V1).all(|s| !fstab_line("x", s).contains("subvolid")));
    }
}
