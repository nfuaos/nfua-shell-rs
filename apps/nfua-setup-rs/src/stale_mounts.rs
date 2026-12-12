//! Mounts left behind by an installer run that was killed.
//!
//! The runner unmounts everything it mounted, even on errors and panics, but a `SIGKILL` (or a
//! power-off of the installer's process group) skips all of that. Its private
//! `/tmp/nfua-setup-root-<id>/…` (or `/run/nfua-setup/root-<id>/…`) mounts then stay, the target
//! partitions look "in use", and every retry was refused until a reboot or a manual `umount -R`.
//!
//! Before a new run looks at the disks, mounts inside another session folder of the installer's own
//! naming pattern are unmounted (deepest first, lazy as a fallback) and their empty folders removed.
//! Nothing outside that pattern is ever touched, and nothing is done while another installer
//! process is still alive.

use crate::probe::SystemProbe;
use crate::runner::Exec;
use std::path::{Component, Path, PathBuf};

/// Decode the `\ooo` octal escapes the kernel uses for space, tab, newline and `\` in mountinfo.
pub fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = (b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32;
            if let Ok(byte) = u8::try_from(v) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn session_id_ok(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric())
}

/// The installer session folder a path lies strictly inside: `/tmp/nfua-setup-root-<id>` or
/// `/run/nfua-setup/root-<id>` (`<id>`: ASCII letters and digits, as `mkdtemp` and the random hex
/// names produce). `None` for anything else, including the session folder itself.
pub fn installer_session_of(path: &Path) -> Option<PathBuf> {
    let comps: Vec<Component<'_>> = path.components().collect();
    if comps.first() != Some(&Component::RootDir) || comps[1..].iter().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let names: Vec<&str> = comps[1..].iter().map(|c| c.as_os_str().to_str()).collect::<Option<_>>()?;
    match names.as_slice() {
        ["tmp", s, _, ..] => {
            let id = s.strip_prefix("nfua-setup-root-")?;
            session_id_ok(id).then(|| PathBuf::from("/tmp").join(s))
        }
        ["run", "nfua-setup", s, _, ..] => {
            let id = s.strip_prefix("root-")?;
            session_id_ok(id).then(|| PathBuf::from("/run/nfua-setup").join(s))
        }
        _ => None,
    }
}

/// The session folder of a target mount point (`/tmp/nfua-setup-root-<id>/target` →
/// `/tmp/nfua-setup-root-<id>`, `/run/nfua-setup/root-<id>` → itself).
pub fn own_session(target_dir: &Path) -> Option<PathBuf> {
    installer_session_of(target_dir).or_else(|| installer_session_of(&target_dir.join("x")))
}

/// Mount points in `mountinfo` that lie inside an installer session folder other than `own`,
/// deepest first (later mounts first at the same depth, so stacked mounts come off in order). A
/// mount point listed twice (stacked) is returned twice.
pub fn stale_installer_mounts(mountinfo: &str, own: Option<&Path>) -> Vec<PathBuf> {
    let mut found: Vec<(usize, PathBuf)> = Vec::new();
    for (idx, line) in mountinfo.lines().enumerate() {
        let Some(field) = line.split(' ').nth(4) else { continue };
        let mp = PathBuf::from(unescape_mountinfo(field));
        let Some(session) = installer_session_of(&mp) else { continue };
        if own == Some(session.as_path()) {
            continue;
        }
        found.push((idx, mp));
    }
    found.sort_by(|a, b| b.1.components().count().cmp(&a.1.components().count()).then(b.0.cmp(&a.0)));
    found.into_iter().map(|(_, p)| p).collect()
}

/// Session folders the given mount points belong to (sorted, unique).
pub fn sessions_of(mounts: &[PathBuf]) -> Vec<PathBuf> {
    let mut s: Vec<PathBuf> = mounts.iter().filter_map(|m| installer_session_of(m)).collect();
    s.sort();
    s.dedup();
    s
}

/// The probe with every mount point inside one of `sessions` cleared (those mounts were just
/// removed; a fresh probe right before partitioning checks the disks again).
pub fn probe_without_sessions(probe: &SystemProbe, sessions: &[PathBuf]) -> SystemProbe {
    let inside = |m: &Option<String>| m.as_deref().is_some_and(|m| sessions.iter().any(|s| Path::new(m).starts_with(s)));
    let mut p = probe.clone();
    for d in &mut p.disks {
        if inside(&d.mountpoint) {
            d.mountpoint = None;
        }
        for part in &mut d.partitions {
            if inside(&part.mountpoint) {
                part.mountpoint = None;
            }
        }
    }
    p
}

/// Unmount `stale` through `ex` (`umount`, then `umount --lazy`). Returns the errors of mounts that
/// stayed attached.
pub fn unmount_all(ex: &mut dyn Exec, stale: &[PathBuf]) -> Vec<String> {
    let mut errs = Vec::new();
    for p in stale {
        let s = p.to_string_lossy();
        if ex.run("umount", &[&s], None).is_ok() {
            continue;
        }
        if let Err(e) = ex.run("umount", &["--lazy", &s], None) {
            errs.push(e);
        }
    }
    errs
}

/// Remove a session folder and its empty child folders (never follows links, never removes files).
pub fn remove_empty_session(session: &Path) {
    if installer_session_of(&session.join("x")).as_deref() != Some(session) {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(session) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = std::fs::remove_dir(e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(session);
}

/// Another `nfua-setup` process is alive (its mounts are not stale then).
pub fn other_installer_running() -> bool {
    let me = std::process::id().to_string();
    let Ok(rd) = std::fs::read_dir("/proc") else { return true };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str() else { continue };
        if pid == me || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let exe = std::fs::read_link(e.path().join("exe")).ok();
        let by_exe = exe
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "nfua-setup" || n.starts_with("nfua-setup "));
        let by_comm = std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim_end() == "nfua-setup");
        if by_exe || by_comm {
            return true;
        }
    }
    false
}

/// For the wizard: take stale installer mounts off before the first look at the disks, so the
/// disk page does not show a target as "in use". Root only, never under automation, never while
/// another installer runs. Returns the mount points removed.
pub fn clear_before_probe() -> Result<Vec<PathBuf>, String> {
    // SAFETY: geteuid has no preconditions.
    if crate::runner::automation_env() || unsafe { libc::geteuid() } != 0 || other_installer_running() {
        return Ok(Vec::new());
    }
    let mi = std::fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("/proc/self/mountinfo: {e}"))?;
    let stale = stale_installer_mounts(&mi, None);
    if stale.is_empty() {
        return Ok(stale);
    }
    let sessions = sessions_of(&stale);
    for s in &sessions {
        crate::runner::terminate_chroot_processes(s);
    }
    let errs = unmount_all(&mut crate::runner::RealExec::default(), &stale);
    for s in &sessions {
        remove_empty_session(s);
    }
    if errs.is_empty() {
        Ok(stale)
    } else {
        Err(format!("Mounts left by an earlier installer run could not be removed: {}", errs.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{DiskInfo, PartInfo};
    use crate::runner::DryExec;

    const MI: &str = "\
22 1 259:2 / / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw
30 22 0:25 / /tmp rw shared:5 - tmpfs tmpfs rw
101 30 252:2 / /tmp/nfua-setup-root-0123abcd/top rw - btrfs /dev/vda2 rw
102 30 252:2 /@ /tmp/nfua-setup-root-0123abcd/target rw - btrfs /dev/vda2 rw
103 102 252:1 / /tmp/nfua-setup-root-0123abcd/target/boot/efi rw - vfat /dev/vda1 rw
104 102 0:5 / /tmp/nfua-setup-root-0123abcd/target/dev rw - devtmpfs udev rw
105 104 0:6 / /tmp/nfua-setup-root-0123abcd/target/dev/pts rw - devpts devpts rw
106 102 0:30 / /tmp/nfua-setup-root-0123abcd/target/sys rw - sysfs sysfs rw
107 106 0:31 / /tmp/nfua-setup-root-0123abcd/target/sys/firmware/efi/efivars rw - efivarfs efivarfs rw
108 30 252:9 / /tmp/nfua-setup-root-own1/target rw - ext4 /dev/vdb2 rw
109 30 252:3 / /tmp/nfua-setup-root-evil/../../etc rw - ext4 /dev/vdb3 rw
110 30 252:4 / /tmp/nfua-setup-root-a.b/target rw - ext4 /dev/vdb4 rw
111 30 252:5 / /tmp/nfua-setup-roots/target rw - ext4 /dev/vdb5 rw
112 30 252:6 / /tmp/nfua-setup-root-ff rw - ext4 /dev/vdb6 rw
113 30 252:7 / /media/user/nfua-setup-root-1/target rw - ext4 /dev/sdc1 rw
114 1 0:40 / /run/nfua-setup/root-77/target\\040x rw - ext4 /dev/vdc1 rw
115 102 252:2 /@ /tmp/nfua-setup-root-0123abcd/target rw - btrfs /dev/vda2 rw
";

    #[test]
    fn session_pattern_is_strict() {
        let s = |p: &str| installer_session_of(Path::new(p));
        assert_eq!(s("/tmp/nfua-setup-root-0123abcd/target"), Some("/tmp/nfua-setup-root-0123abcd".into()));
        assert_eq!(s("/tmp/nfua-setup-root-aB3xYz/top/@"), Some("/tmp/nfua-setup-root-aB3xYz".into()));
        assert_eq!(s("/run/nfua-setup/root-77/target"), Some("/run/nfua-setup/root-77".into()));
        for bad in [
            "/tmp/nfua-setup-root-0123abcd",
            "/tmp/nfua-setup-root-/target",
            "/tmp/nfua-setup-root-a.b/target",
            "/tmp/nfua-setup-root-ab/../etc",
            "/tmp/nfua-setup-roots/target",
            "/var/tmp/nfua-setup-root-1/target",
            "/run/nfua-setup/root-77",
            "/run/nfua-setup/other-1/x",
            "tmp/nfua-setup-root-1/target",
            "/",
        ] {
            assert_eq!(s(bad), None, "{bad}");
        }
        assert_eq!(own_session(Path::new("/tmp/nfua-setup-root-own1/target")), Some("/tmp/nfua-setup-root-own1".into()));
        assert_eq!(own_session(Path::new("/run/nfua-setup/root-9")), Some("/run/nfua-setup/root-9".into()));
        assert_eq!(unescape_mountinfo("/a\\040b\\011c\\134d\\0"), "/a b\tc\\d\\0");
    }

    #[test]
    fn stale_mounts_deepest_first_own_session_kept() {
        let own = PathBuf::from("/tmp/nfua-setup-root-own1");
        let got = stale_installer_mounts(MI, Some(&own));
        let s: Vec<String> = got.iter().map(|p| p.display().to_string()).collect();
        assert_eq!(
            s,
            [
                "/tmp/nfua-setup-root-0123abcd/target/sys/firmware/efi/efivars",
                "/tmp/nfua-setup-root-0123abcd/target/dev/pts",
                "/tmp/nfua-setup-root-0123abcd/target/boot/efi",
                "/run/nfua-setup/root-77/target x",
                "/tmp/nfua-setup-root-0123abcd/target/sys",
                "/tmp/nfua-setup-root-0123abcd/target/dev",
                "/tmp/nfua-setup-root-0123abcd/target",
                "/tmp/nfua-setup-root-0123abcd/target",
                "/tmp/nfua-setup-root-0123abcd/top",
            ]
        );
        assert_eq!(
            sessions_of(&got),
            [PathBuf::from("/run/nfua-setup/root-77"), PathBuf::from("/tmp/nfua-setup-root-0123abcd")]
        );
        // Without an own session even the current one is listed; a clean table lists nothing.
        assert!(stale_installer_mounts(MI, None).iter().any(|p| p.starts_with(&own)));
        assert!(stale_installer_mounts("22 1 259:2 / / rw - btrfs /dev/nvme0n1p2 rw\n", None).is_empty());
        assert!(stale_installer_mounts("garbage\n\n", None).is_empty());
    }

    #[test]
    fn unmount_goes_through_exec_and_probe_is_scrubbed() {
        let stale = stale_installer_mounts(MI, None);
        let mut ex = DryExec::default();
        assert!(unmount_all(&mut ex, &stale).is_empty());
        assert_eq!(ex.commands.len(), stale.len());
        assert_eq!(ex.commands[0], "umount /tmp/nfua-setup-root-0123abcd/target/sys/firmware/efi/efivars");
        assert!(ex.commands.iter().all(|c| c.starts_with("umount ") && (c.contains("/tmp/nfua-setup-root-") || c.contains("/run/nfua-setup/root-"))));

        let part = |path: &str, m: Option<&str>| PartInfo { path: path.into(), mountpoint: m.map(Into::into), ..Default::default() };
        let probe = SystemProbe {
            disks: vec![DiskInfo {
                path: "/dev/vda".into(),
                mountpoint: Some("/tmp/nfua-setup-root-0123abcd/x".into()),
                partitions: vec![
                    part("/dev/vda1", Some("/tmp/nfua-setup-root-0123abcd/target/boot/efi")),
                    part("/dev/vda2", Some("/tmp/nfua-setup-root-0123abcd/target")),
                    part("/dev/vda3", Some("/media/data")),
                    part("/dev/vda4", Some("/tmp/nfua-setup-root-0123abcde/target")),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let clean = probe_without_sessions(&probe, &sessions_of(&stale));
        let d = &clean.disks[0];
        assert_eq!(d.mountpoint, None);
        assert_eq!(d.partitions[0].mountpoint, None);
        assert_eq!(d.partitions[1].mountpoint, None);
        assert_eq!(d.partitions[2].mountpoint.as_deref(), Some("/media/data"), "other mounts stay");
        assert_eq!(d.partitions[3].mountpoint.as_deref(), Some("/tmp/nfua-setup-root-0123abcde/target"), "prefix match is by path, not text");
    }

    #[test]
    fn empty_session_folders_are_removed_files_kept() {
        // A fake tree outside /tmp/nfua-setup-root-* is never touched.
        let base = std::env::temp_dir().join(format!("nfua-setup-stale-{}", std::process::id()));
        std::fs::create_dir_all(base.join("target")).unwrap();
        remove_empty_session(&base);
        assert!(base.join("target").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }
}
