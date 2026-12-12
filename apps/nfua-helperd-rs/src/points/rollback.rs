//! Carrying a scheduled restore out: the work of the boot step (`nfua-helperd --restore-boot`).
//!
//! * `Kind::Copy`: an undo point of the system as it is now, then the point is copied back over the
//!   system (`rsync --delete`). Left-out and kept paths are never touched. When that fails, the undo
//!   point is copied back, so "nothing was changed" is only said when it is true.
//! * `Kind::Btrfs`: a writable snapshot of the point is swapped with `@` in one step
//!   (`renameat2(RENAME_EXCHANGE)`); the old `@` becomes the undo point. The kept paths and nested
//!   subvolumes (container data) are carried over. Any failure after the swap puts the old `@` back.
//!
//! The result is a JSON object in the format of `last-result.json` that the restore window reads.

use super::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

/// Kernel parameter: leave a scheduled restore alone at this start.
pub const SKIP_PARAM: &str = "nfua-restore.skip";

/// In a point, but a restore keeps the current copy: the restore system itself (so it can always
/// undo) and the boot loader parts that must match the EFI system partition.
pub const KEPT_ON_RESTORE: &[&str] = &[
    "/etc/nfua-restore/*",
    "/usr/local/libexec/nfua-restore/*",
    "/usr/libexec/nfua/nfua-restore/*",
    "/usr/libexec/nfua/nfua-restore-apt-hook",
    "/usr/libexec/nfua/nfua-helperd",
    "/usr/share/dbus-1/system-services/io.github.nfuaos.Restore1.service",
    "/etc/dbus-1/system.d/io.github.nfuaos.Restore1.conf",
    "/usr/share/dbus-1/system.d/io.github.nfuaos.Restore1.conf",
    "/usr/share/polkit-1/actions/io.github.nfuaos.restore.policy",
    "/etc/systemd/system/nfua-restore-*",
    "/etc/systemd/system/*.wants/nfua-restore-*",
    "/usr/lib/systemd/system/nfua-restore-*",
    "/etc/apt/apt.conf.d/80nfua-restore",
    "/etc/apt/apt.conf.d/80-nfua-btrfs-snapshot",
    "/etc/dpkg/dpkg.cfg.d/80-nfua-btrfs-snapshot",
    "/usr/libexec/nfua/nfua-snapshot",
    "/etc/grub.d/41_nfua_snapshots",
    "/boot/grub/nfua-snapshots.cfg",
    "/usr/share/initramfs-tools/hooks/nfua-snapshot",
    "/usr/share/initramfs-tools/scripts/local-bottom/nfua-snapshot-overlay",
    "/boot/grub/grubenv",
    "/boot/grub/x86_64-efi/*",
    "/boot/grub/i386-pc/*",
    "/boot/grub/fonts/*",
    "/boot/grub/locale/*",
];

/// The accounts and the network and Bluetooth pairings of the system as it is now. With
/// `keep_identity` (the default) a restore keeps them: rolling `/etc/shadow` back while the login
/// keyring in `/home` (never rolled back) keeps the new password would lock the user out of it, and
/// users made after the point would lose their account but keep their home.
pub const IDENTITY: &[&str] = &[
    "/etc/passwd",
    "/etc/shadow",
    "/etc/group",
    "/etc/gshadow",
    "/etc/subuid",
    "/etc/subgid",
    "/var/lib/AccountsService",
    "/etc/NetworkManager/system-connections",
    "/var/lib/bluetooth",
];

/// What a restore carries from the old `@` into the restored one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarryPolicy {
    /// A restore the user scheduled or asked for: the restore system itself, logs, identity.
    Scheduled,
    /// The "restore it now" boot menu entry: state only (settings, restore records, identity), never
    /// programs or units from a system that may be broken; every copy is best-effort.
    Emergency,
}

/// Restore state carried by an emergency promote.
const EMERGENCY_STATE: &[&str] = &["/etc/nfua-restore/*", "/var/lib/nfua-restore"];

/// Carried from the old `@` into the restored one besides the kept paths.
const CARRY_EXTRA: &[&str] = &["/var/lib/nfua-restore", "/var/log"];

/// Nested subvolumes that always move to the restored `@`; others only when the whole chain is
/// root's and not writable by others.
const ALLOWED_NESTED: &[&str] = &["var/lib/docker", "var/lib/containers", "var/lib/machines", "var/lib/portables"];

const BOOT_LEFT_OUT: &[&str] = &["/efi", "/efi/*", "/lost+found"];
const LOG_MAX: u64 = 1024 * 1024;
/// Durable btrfs rollback transaction journal stored outside `@` (in `@restore` / `@nfua-restore`).
const TX_JOURNAL: &str = ".tx.json";
/// Marker placed inside staged `@.nfua-new` before `exchange()` to disambiguate crash-mid-swap.
const TX_MARKER: &str = ".tx-marker";
/// Undo points waiting to be made read-only once they are no longer the mounted root.
const SEAL_QUEUE: &str = ".nfua/seal.json";

fn fsync_dir_best_effort(dir: &Path) {
    if let Ok(f) = fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

fn write_tx(tx_path: &Path, tx: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(tx).unwrap_or_default() + "\n";
    let dir = tx_path.parent().unwrap_or(Path::new("/"));
    store::ensure_dir(dir, 0o700)
        .and_then(|()| store::write_atomic(tx_path, text.as_bytes(), 0o600))
        .map_err(|e| HelperError::failed(format!("transaction journal {} was not written: {e}", tx_path.display())))
}

fn remove_tx(tx_path: &Path) {
    let _ = fs::remove_file(tx_path);
    if let Some(dir) = tx_path.parent() {
        fsync_dir_best_effort(dir);
    }
}

/// Re-apply mode 0600 on all regular `initrd.img-*` files inside `boot_dir`.
fn tighten_initrd_perms(boot_dir: &Path) {
    for p in safety::list(boot_dir) {
        let is_initrd = p
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|n| n.starts_with("initrd.img-"));
        if is_initrd && fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
        }
    }
}

/// A table line that the restored system gets from the current one, as (file, new text, old text).
type TableFix = (String, String, String);

/// What a restore did. `next_state_dir` is set when the restored system keeps its state elsewhere
/// (btrfs: the new `@`).
pub struct Restored {
    pub result: Value,
    pub next_state_dir: Option<PathBuf>,
}

fn did_not_start(res: &mut Value, why: &str) {
    res["message"] = format!("The restore did not start ({why}). Nothing was changed.").into();
}

fn short(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// One path part against a pattern with at most one `*`.
fn part_matches(pat: &str, name: &str) -> bool {
    if name == "." || name == ".." {
        return false;
    }
    match pat.split_once('*') {
        None => pat == name,
        Some((a, b)) => name.len() >= a.len() + b.len() && name.starts_with(a) && name.ends_with(b),
    }
}

/// The relative paths below `base` that match `pattern` (`/etc/systemd/system/*.wants/x-*`).
/// Folders on the way are never followed through a link.
pub fn expand(base: &Path, pattern: &str) -> Vec<String> {
    let parts: Vec<&str> = pattern.trim_matches('/').split('/').filter(|p| !p.is_empty()).collect();
    let mut found = vec![String::new()];
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let mut next = Vec::new();
        for rel in &found {
            let here = base.join(rel);
            if !fs::symlink_metadata(&here).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let join = |n: &str| if rel.is_empty() { n.to_string() } else { format!("{rel}/{n}") };
            if !part.contains('*') {
                let p = here.join(part);
                if fs::symlink_metadata(&p).is_ok() && (last || fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir())) {
                    next.push(join(part));
                }
                continue;
            }
            let mut names: Vec<String> = fs::read_dir(&here)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|n| part_matches(part, n))
                .collect();
            names.sort();
            next.extend(names.iter().map(|n| join(n)));
        }
        found = next;
    }
    found.retain(|r| !r.is_empty());
    found
}

/// True when `rel` is a plain relative path inside a tree.
fn plain_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains(char::is_control)
        && rel.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    let ca = CString::new(a.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let cb = CString::new(b.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: both names are valid C strings for the whole call.
    let rc = unsafe {
        libc::renameat2(libc::AT_FDCWD, ca.as_ptr(), libc::AT_FDCWD, cb.as_ptr(), libc::RENAME_EXCHANGE)
    };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// One line in `changes.log` of a state folder (kept below 1 MiB, one older copy).
pub fn log_line(state_dir: &Path, text: &str) {
    use std::io::Write;
    let file = state_dir.join("changes.log");
    if fs::metadata(&file).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = fs::rename(&file, state_dir.join("changes.log.1"));
    }
    let (d, t) = store::local_time(store::unix_now());
    let line = format!("{d} {t} {}\n", text.replace(char::is_control, " "));
    if store::ensure_dir(state_dir, 0o755).is_ok() {
        use std::os::unix::fs::OpenOptionsExt;
        let f = fs::OpenOptions::new().append(true).create(true).mode(0o644).custom_flags(libc::O_NOFOLLOW).open(&file);
        if let Ok(mut f) = f {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// The undo point of a btrfs restore: the archived broken system, shown as "@broken-<id>".
fn undo_label(uid: &str, id: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("label".into(), format!("@broken-{uid}").into());
    m.insert("reason".into(), format!("rollback to {id}").into());
    m
}

impl Points {
    fn log_change(&self, text: &str) {
        log_line(&self.cfg.state_dir(STATE), text);
    }

    /// The index entry of a point in another state folder (the restored system's).
    fn put_in(&self, state_dir: &Path, meta: &Value, pkgs: &BTreeMap<String, String>) -> Result<()> {
        let dir = state_dir.join("points").join(meta["id"].as_str().unwrap_or("none"));
        let tsv: String = pkgs.iter().map(|(k, v)| format!("{k}\t{v}\n")).collect();
        store::ensure_dir(&dir, 0o755)
            .and_then(|()| store::write_atomic(&dir.join("packages.tsv"), tsv.as_bytes(), 0o644))
            .map_err(failed)?;
        write_json(&dir.join("point.json"), meta, 0o644)
    }

    /// The lines of the point's fstab / crypttab whose drive is gone, taken from today's tables
    /// (where the same place has a working entry). A line that cannot be fixed refuses the restore.
    fn table_fixes(&self, id: &str, tree: &Path, host: &Path) -> Result<Vec<TableFix>> {
        let Some(known) = self.known_devices() else { return Ok(Vec::new()) };
        let here = |spec: &str| device_tag(spec).is_none_or(|t| known.contains(&t));
        let mut fixes = Vec::new();
        let mut missing = Vec::new();
        for (file, fstab) in [("etc/fstab", true), ("etc/crypttab", false)] {
            let Ok(old) = fs::read_to_string(tree.join(file)) else { continue };
            let now = fs::read_to_string(host.join(file)).unwrap_or_default();
            let working: BTreeMap<String, &str> = now
                .lines()
                .filter_map(|l| table_entry(l, fstab).filter(|e| here(&e.1)).map(|e| (e.0, l)))
                .collect();
            let mut changed = false;
            let mut out = Vec::new();
            for line in old.lines() {
                match table_entry(line, fstab) {
                    Some((key, spec, true)) if !here(&spec) => match working.get(&key) {
                        Some(l) => {
                            out.push(l.to_string());
                            changed = true;
                        }
                        None => {
                            missing.push(format!("{file} {key} ({spec})"));
                            out.push(line.to_string());
                        }
                    },
                    _ => out.push(line.to_string()),
                }
            }
            if changed {
                let tail = if old.ends_with('\n') { "\n" } else { "" };
                fixes.push((file.to_string(), out.join("\n") + tail, old));
            }
        }
        if missing.is_empty() {
            return Ok(fixes);
        }
        missing.truncate(5);
        error(
            ErrorKind::Refused,
            format!("restore point {id} needs drives that are not here ({}): it would not start", missing.join(", ")),
        )
    }

    /// Writes the fixed tables into the restored tree; the point's own text is kept next to the state.
    fn apply_table_fixes(&self, state_dir: &Path, tree: &Path, fixes: &[TableFix], log: &dyn Fn(&str)) -> Result<()> {
        for (file, new, old) in fixes {
            let name = file.rsplit('/').next().unwrap_or("table");
            store::ensure_dir(state_dir, 0o755)
                .and_then(|()| store::write_atomic(&state_dir.join(format!("{name}.snapshot-backup")), old.as_bytes(), 0o600))
                .and_then(|()| store::write_atomic(&tree.join(file), new.as_bytes(), 0o644))
                .map_err(failed)?;
        }
        if !fixes.is_empty() {
            let list: Vec<&str> = fixes.iter().map(|f| f.0.as_str()).collect();
            let msg = format!("kept today's working drive entries in {}", list.join(", "));
            log(&msg);
            log_line(state_dir, &msg);
        }
        Ok(())
    }

    /// Build rsync exclude flags shared by separate `/boot` staging and commit steps.
    fn boot_excludes(&self, skip_grub_cfg: bool) -> Vec<String> {
        let mut a = Vec::new();
        if skip_grub_cfg {
            a.push("--exclude=/grub/grub.cfg".to_string());
        }
        a.extend(BOOT_LEFT_OUT.iter().map(|r| format!("--exclude={r}")));
        a.extend(KEPT_ON_RESTORE.iter().filter_map(|k| k.strip_prefix("/boot")).map(|r| format!("--exclude={r}")));
        a
    }

    /// Phase 1 of separate `/boot` rollback (BEFORE `@` swap): copy restored kernels and initrds
    /// additively with `--fsync`, leaving `/boot/grub/grub.cfg` and existing kernels intact.
    fn stage_boot_additive(&self, archive: &Path) -> Result<bool> {
        if !self.separate_boot() || !archive.is_dir() {
            return Ok(false);
        }
        let boot = self.cfg.path("/boot");
        store::ensure_dir(&boot, 0o755).map_err(failed)?;
        let mut a: Vec<String> = [
            "-aHAXx",
            "--numeric-ids",
            "--modify-window=-1",
            "--delay-updates",
            "--fsync",
        ]
        .map(String::from)
        .to_vec();
        a.extend(self.boot_excludes(true));
        a.push(format!("{}/", archive.display()));
        a.push(format!("{}/", boot.display()));
        let list: Vec<&str> = a.iter().map(String::as_str).collect();
        let out = self.tool(Tool::Rsync, &list)?;
        if out.code != Some(0) {
            return Err(HelperError::failed(format!("could not stage the separate /boot: {}", out.why())));
        }
        tighten_initrd_perms(&boot);
        fsync_dir_best_effort(&boot);
        Ok(true)
    }

    /// Phase 2 of separate `/boot` rollback (AFTER `@` swap): atomically replace `/boot/grub/grub.cfg`
    /// via temp + fsync + rename + dir fsync, then remove obsolete `/boot` files.
    fn commit_boot(&self, archive: &Path) -> Result<bool> {
        if !self.separate_boot() || !archive.is_dir() {
            return Ok(false);
        }
        let boot = self.cfg.path("/boot");
        store::ensure_dir(&boot, 0o755).map_err(failed)?;
        let src_cfg = archive.join("grub/grub.cfg");
        if src_cfg.is_file() {
            let bytes = fs::read(&src_cfg).map_err(failed)?;
            let dst_grub = boot.join("grub");
            store::ensure_dir(&dst_grub, 0o755).map_err(failed)?;
            store::write_atomic(&dst_grub.join("grub.cfg"), &bytes, 0o644)
                .map_err(|e| HelperError::failed(format!("could not commit /boot/grub/grub.cfg: {e}")))?;
        }
        let mut a: Vec<String> = [
            "-aHAXx",
            "--numeric-ids",
            "--modify-window=-1",
            "--delay-updates",
            "--delete-after",
            "--fsync",
        ]
        .map(String::from)
        .to_vec();
        a.extend(self.boot_excludes(true));
        a.push(format!("{}/", archive.display()));
        a.push(format!("{}/", boot.display()));
        let list: Vec<&str> = a.iter().map(String::as_str).collect();
        let out = self.tool(Tool::Rsync, &list)?;
        if out.code != Some(0) {
            return Err(HelperError::failed(format!("could not commit the separate /boot: {}", out.why())));
        }
        tighten_initrd_perms(&boot);
        fsync_dir_best_effort(&boot);
        Ok(true)
    }

    /// Copies the archived separate /boot of a point back, then updates the boot menu when `regen` is true.
    fn restore_boot(&self, archive: &Path, regen: bool, log: &dyn Fn(&str)) -> Result<bool> {
        if !self.separate_boot() || !archive.is_dir() {
            return Ok(false);
        }
        self.stage_boot_additive(archive)?;
        self.commit_boot(archive)?;
        if regen {
            match self.tool(Tool::UpdateGrub, &[]) {
                Ok(o) if o.ok => {}
                Ok(o) => log(&format!("update-grub failed after restoring /boot: {}", short(&o.why(), 200))),
                Err(e) => log(&format!("update-grub could not run after restoring /boot: {}", e.message)),
            }
        }
        Ok(true)
    }

    /// Rebuild initramfs inside `target` whenever `table_fixes` modified `etc/crypttab`, so
    /// `/cryptroot/crypttab` inside every `initrd.img-*` matches the live LUKS2 device UUID.
    /// Bind-mounts `/dev`, `/proc`, `/sys`, and `/boot` (when separate), runs `update-initramfs -u -k all`
    /// in the target, always unmounts in reverse order, and re-applies `0o600` on `initrd.img-*`.
    fn rebuild_initramfs_in_target(&self, target: &Path, log: &dyn Fn(&str)) -> Result<()> {
        log("etc/crypttab changed during restore: rebuilding initramfs for all kernels");
        let mut mounts_to_bind: Vec<(PathBuf, PathBuf)> = vec![
            (PathBuf::from("/dev"), target.join("dev")),
            (PathBuf::from("/proc"), target.join("proc")),
            (PathBuf::from("/sys"), target.join("sys")),
        ];
        if self.separate_boot() {
            mounts_to_bind.push((self.cfg.path("/boot"), target.join("boot")));
        }
        let mut mounted: Vec<PathBuf> = Vec::new();
        let res = (|| -> Result<()> {
            for (src, dst) in &mounts_to_bind {
                store::ensure_dir(dst, 0o755).map_err(failed)?;
                self.must(Tool::Mount, &["--bind", &src.to_string_lossy(), &dst.to_string_lossy()])?;
                mounted.push(dst.clone());
            }
            if self.cfg.root == Path::new("/") {
                let out = std::process::Command::new("/usr/sbin/chroot")
                    .args([
                        target.to_string_lossy().as_ref(),
                        "/usr/sbin/update-initramfs",
                        "-u",
                        "-k",
                        "all",
                    ])
                    .env_clear()
                    .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                    .env("LC_ALL", "C.UTF-8")
                    .env("DEBIAN_FRONTEND", "noninteractive")
                    .output()
                    .map_err(|e| HelperError::failed(format!("chroot update-initramfs could not start: {e}")))?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let why = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
                    return Err(HelperError::failed(format!(
                        "chroot update-initramfs -u -k all failed: {}",
                        short(why, 300)
                    )));
                }
            } else {
                let out = self
                    .runner
                    .run_io(
                        Tool::UpdateInitramfs,
                        &["-u", "-k", "all"],
                        Io { dir: Some(target), ..Io::default() },
                    )
                    .map_err(HelperError::failed)?;
                if !out.ok {
                    return Err(HelperError::failed(format!(
                        "update-initramfs -u -k all failed: {}",
                        short(&out.why(), 300)
                    )));
                }
            }
            Ok(())
        })();
        for dst in mounted.into_iter().rev() {
            if let Err(e) = self.tool(Tool::Umount, &[&dst.to_string_lossy()]) {
                log(&format!("could not unmount {}: {}", dst.display(), e.message));
            }
        }
        if self.separate_boot() {
            tighten_initrd_perms(&self.cfg.path("/boot"));
        }
        tighten_initrd_perms(&target.join("boot"));
        res
    }

    /// Carry a scheduled restore out. `Err` = nothing was changed (the point was refused); every other
    /// outcome, good or bad, is in the result.
    pub fn restore(&self, id: &str, undo_id: Option<&str>, progress: OnProgress<'_>, log: &dyn Fn(&str)) -> Result<Restored> {
        self.restore_with(id, undo_id, CarryPolicy::Scheduled, progress, log)
    }

    /// `restore` with an explicit carry policy (the boot menu's emergency promote uses `Emergency`).
    pub fn restore_with(
        &self,
        id: &str,
        undo_id: Option<&str>,
        policy: CarryPolicy,
        progress: OnProgress<'_>,
        log: &dyn Fn(&str),
    ) -> Result<Restored> {
        if !is_id(id) || undo_id.is_some_and(|u| !is_id(u)) {
            return invalid("not a restore point id");
        }
        self.check_point(id)?;
        let free = self.space()?.1;
        if free < GB {
            return error(ErrorKind::NoSpace, format!("only {} free on the system disk: a restore needs room to work", gb(free)));
        }
        match self.kind {
            Kind::Copy => self.restore_copy(id, undo_id, progress, log),
            Kind::Btrfs => {
                let out = self.restore_btrfs(id, undo_id, policy, progress, log)?;
                if out.result["ok"] == true {
                    // The restored system starts normally: no failed-start counter, no one-time entry.
                    if let Err(e) = crate::bootmenu::esp_reset(&self.cfg) {
                        log(&format!("the boot counter could not be reset: {}", e.message));
                    }
                }
                Ok(out)
            }
        }
    }

    fn about(&self, id: &str) -> String {
        let d = self.get(id).and_then(|m| m["description"].as_str().map(str::to_string)).unwrap_or_else(|| id.into());
        short(&d, 80)
    }

    fn restore_copy(&self, id: &str, undo_id: Option<&str>, progress: OnProgress<'_>, log: &dyn Fn(&str)) -> Result<Restored> {
        let tables = self.table_fixes(id, &self.tree(id)?, &self.cfg.path("/"))?;
        let mut res = json!({
            "id": id, "description": self.about(id), "engine": self.kind.name(), "undo_id": undo_id,
            "ok": false, "changed": false,
        });
        let undo = match undo_id {
            Some(u) => u.to_string(),
            None => {
                let text = format!("Before restoring to: {}", self.about(id));
                match self.create(&text, "Undo", false, progress, &|| false) {
                    Ok(m) => m["id"].as_str().unwrap_or_default().to_string(),
                    Err(e) => {
                        res["message"] =
                            format!("The undo point could not be made ({}). Nothing was changed.", e.message).into();
                        return Ok(Restored { result: res, next_state_dir: None });
                    }
                }
            }
        };
        res["undo_id"] = undo.clone().into();
        progress("undo-made", 100.0, &undo);
        let crypttab_fixed = tables.iter().any(|(f, _, _)| f == "etc/crypttab");
        match self.apply_copy(id, progress, log).and_then(|msg| {
            self.apply_table_fixes(&self.cfg.state_dir(STATE), &self.cfg.path("/"), &tables, log)?;
            if crypttab_fixed {
                log("etc/crypttab changed during restore: rebuilding initramfs for all kernels");
                let out = self.tool(Tool::UpdateInitramfs, &["-u", "-k", "all"])?;
                if !out.ok {
                    return Err(HelperError::failed(format!(
                        "update-initramfs -u -k all failed: {}",
                        short(&out.why(), 300)
                    )));
                }
                tighten_initrd_perms(&self.cfg.path("/boot"));
            }
            Ok(msg)
        }) {
            Ok(msg) => {
                res["ok"] = true.into();
                res["changed"] = true.into();
                res["message"] = format!("Restored to {id}. {msg}.").into();
                self.log_change(&format!("restored {id} (undo point {undo})"));
            }
            Err(e) => {
                log(&format!("restore of {id} failed: {}; putting the undo point back", e.message));
                match self.apply_copy(&undo, progress, log) {
                    Ok(_) => {
                        res["message"] = format!(
                            "The restore did not finish ({}). Your system was put back; nothing was changed.",
                            e.message
                        )
                        .into();
                    }
                    Err(e2) => {
                        res["changed"] = true.into();
                        res["message"] = format!(
                            "The restore did not finish ({}) and putting the undo point {undo} back failed too ({}). \
                             Restore undo point {undo} from System Restore and restart.",
                            e.message, e2.message
                        )
                        .into();
                    }
                }
                self.log_change(&format!("restore of {id} failed: {}", res["message"].as_str().unwrap_or("")));
            }
        }
        Ok(Restored { result: res, next_state_dir: None })
    }

    /// Copy one point back over the running system; left-out and kept paths stay as they are.
    fn apply_copy(&self, id: &str, progress: OnProgress<'_>, log: &dyn Fn(&str)) -> Result<String> {
        self.check_point(id)?;
        let meta = self.get(id).unwrap_or_default();
        let mut extra: BTreeSet<String> = self.extra_excludes().into_iter().collect();
        extra.extend(meta["auto_excludes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)));
        extra.extend(self.personal_folders());
        let extra: Vec<String> = extra.into_iter().filter(|p| p.starts_with('/') && !p.contains("..")).collect();
        let mut args: Vec<String> = [
            "-aHAXx", "--numeric-ids", "--modify-window=-1", "--info=progress2", "--no-inc-recursive", "--stats", "--delete",
        ]
        .map(String::from)
        .to_vec();
        args.extend(self.create_excludes(&extra));
        args.extend(KEPT_ON_RESTORE.iter().map(|k| format!("--exclude={k}")));
        if self.flag("keep_identity") {
            args.extend(IDENTITY.iter().map(|k| format!("--exclude={k}")));
        }
        let root = self.cfg.path("/");
        args.push(format!("{}/", self.tree(id)?.display()));
        args.push(format!("{}/", root.to_string_lossy().trim_end_matches('/')));
        progress("restore", 0.0, &format!("Restoring system files from {id}"));
        let mut stats = Map::new();
        let mut last = 0;
        let mut watch = |line: Option<&str>| {
            if let Some(l) = line {
                if let Some((k, n)) = stat_line(l) {
                    stats.insert(k.into(), n.into());
                } else if let Some(p) = percent(l).filter(|p| *p != last) {
                    last = p;
                    progress("restore", f64::from(p), "");
                }
            }
            false
        };
        let list: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self
            .runner
            .run_io(Tool::Rsync, &list, Io { watch: Some(&mut watch), ..Io::default() })
            .map_err(HelperError::failed)?;
        if out.code != Some(0) {
            return Err(HelperError::failed(format!("rsync stopped: {}", out.why())));
        }
        self.restore_boot(&self.boot_archive(id)?, true, log)?;
        Ok(format!("{} files restored", stats.get("new_files").and_then(Value::as_u64).unwrap_or(0)))
    }

    // ---- btrfs

    fn btrfs(&self, args: &[&str]) -> Result<()> {
        self.must(Tool::Btrfs, args).map(drop)
    }

    /// The store as seen from the top-level volume.
    fn top_store(&self, top: &Path) -> PathBuf {
        let sub = self
            .store_mount()
            .and_then(|point| self.mounts.iter().rev().find(|m| m.point == point && m.fstype == "btrfs"))
            .map(|m| m.root.clone());
        top.join(sub.as_deref().map_or(nfua_btrfs::layout::STORE_TOPLEVEL_FALLBACK, |s| s.trim_matches('/')))
    }

    /// Undo point id recorded in an in-flight btrfs transaction journal (`.tx.json`), if any.
    pub fn tx_undo_id(&self, id: &str) -> Option<String> {
        if self.kind != Kind::Btrfs {
            return None;
        }
        let top = self.top_volume().ok()?;
        let tx = read_json(&self.top_store(&top).join(TX_JOURNAL))?;
        if tx["id"] == id {
            tx["undo_id"].as_str().filter(|u| is_id(u)).map(str::to_string)
        } else {
            None
        }
    }

    fn restore_btrfs(
        &self,
        id: &str,
        undo_hint: Option<&str>,
        policy: CarryPolicy,
        progress: OnProgress<'_>,
        log: &dyn Fn(&str),
    ) -> Result<Restored> {
        let top = self.top_volume()?;
        let store_dir = self.top_store(&top);
        let cur = top.join("@");
        let staging = top.join("@.nfua-new");
        let tx_path = store_dir.join(TX_JOURNAL);
        let src_entry = Self::entry_in(&store_dir, id).unwrap_or(Entry::Flat);
        let src = Self::snap_path(&store_dir, id, src_entry);
        let src_boot = match src_entry {
            Entry::Nested => store_dir.join(id).join("boot"),
            Entry::Flat => store_dir.join(format!("{BOOT_ARCHIVE}-{id}")),
        };
        let src_extra = store_dir.join(id).join("extra/debconf");
        let about = self.about(id);
        let mut res = json!({
            "id": id, "description": about, "engine": self.kind.name(), "ok": false, "changed": false, "undo_id": null,
        });

        // Check for an interrupted btrfs transaction in `@restore/.tx.json` so Attempt 2 resumes
        // cleanly from the recorded phase instead of re-swapping `@` and orphaning the real Undo point.
        let mut resumed_phase: Option<String> = None;
        let mut resumed_tx: Option<Value> = None;
        if let Some(tx) = read_json(&tx_path) {
            let tx_ok = tx["id"] == id && tx["undo_id"].as_str().is_some_and(is_id);
            if tx_ok {
                let phase = tx["phase"].as_str().unwrap_or("").to_string();
                let tx_uid = tx["undo_id"].as_str().unwrap_or("").to_string();
                let tx_undo = store_dir.join(&tx_uid);
                let marker_matches = |tree: &Path| {
                    read_json(&tree.join(STATE_REL).join(TX_MARKER))
                        .is_some_and(|m| m["id"] == id && m["undo_id"] == tx_uid)
                };
                match phase.as_str() {
                    "done" | "indexed" | "extras_restored" | "boot_committed" | "swapped" => {
                        log(&format!("resuming interrupted btrfs restore of {id} (undo {tx_uid}) from phase '{phase}'"));
                        resumed_phase = Some(phase);
                        resumed_tx = Some(tx);
                    }
                    "staged" | "boot_staged" => {
                        if marker_matches(&cur) {
                            // Power failed right after exchange(&cur, &staging), possibly before rename(&staging, &undo).
                            if !tx_undo.is_dir() && staging.is_dir() {
                                fs::rename(&staging, &tx_undo).map_err(failed)?;
                                // SAFETY: `sync` has no preconditions.
                                unsafe { libc::sync() };
                            }
                            if tx_undo.is_dir() {
                                let mut updated = tx.clone();
                                updated["phase"] = json!("swapped");
                                write_tx(&tx_path, &updated)?;
                                log(&format!("recovered post-exchange btrfs restore of {id} (undo {tx_uid}) into phase 'swapped'"));
                                resumed_phase = Some("swapped".into());
                                resumed_tx = Some(updated);
                            }
                        } else {
                            // Crash occurred before exchange(&cur, &staging): clean up staging and start fresh.
                            if fs::symlink_metadata(&staging).is_ok() {
                                let _ = self.delete_subvolume(&staging);
                            }
                            if let Ok(d) = Dir::open(&store_dir) {
                                d.remove_tree(OsStr::new(&format!("{BOOT_ARCHIVE}-{tx_uid}")));
                            }
                            remove_tx(&tx_path);
                        }
                    }
                    _ => remove_tx(&tx_path),
                }
            } else if let Some(other) = tx["id"].as_str().filter(|o| is_id(o) && *o != id) {
                // Another restore was cut short: its journal is the only way back, never overwritten.
                did_not_start(&mut res, &format!("the interrupted restore of {other} must finish first (it resumes at the next start)"));
                return Ok(Restored { result: res, next_state_dir: None });
            } else {
                remove_tx(&tx_path);
            }
        }

        if let (Some(phase), Some(mut tx)) = (resumed_phase, resumed_tx) {
            let uid = tx["undo_id"].as_str().unwrap_or_default().to_string();
            let undo = store_dir.join(&uid);
            let undo_boot = store_dir.join(format!("{BOOT_ARCHIVE}-{uid}"));
            let undo_boot_saved = tx["undo_boot_saved"] == true;
            let crypttab_fixed = tx["crypttab_fixed"] == true;
            let nested: Vec<String> = tx["nested"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let next = cur.join(STATE_REL);
            progress("undo-made", 100.0, &uid);

            if phase == "done" {
                let _ = fs::remove_file(next.join(TX_MARKER));
                remove_tx(&tx_path);
                res["ok"] = true.into();
                res["changed"] = true.into();
                res["undo_id"] = uid.into();
                res["message"] = format!("Restored to {id}.").into();
                return Ok(Restored { result: res, next_state_dir: Some(next) });
            }

            let mut moved: Vec<String> = tx["moved_nested"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let mut skipped = Vec::new();
            let mut boot_committed = matches!(phase.as_str(), "boot_committed" | "extras_restored" | "indexed");
            let resume_res = (|| -> Result<()> {
                if phase == "swapped" {
                    self.move_nested(&undo, &cur, &nested, &mut moved, &mut skipped, Some((&mut tx, &tx_path)), log);
                    if src_boot.is_dir() {
                        self.stage_boot_additive(&src_boot)?;
                        self.commit_boot(&src_boot)?;
                        boot_committed = true;
                    }
                    tx["phase"] = json!("boot_committed");
                    write_tx(&tx_path, &tx)?;
                }
                if matches!(phase.as_str(), "swapped" | "boot_committed") {
                    self.restore_extras(&top, &src_extra, log);
                    tx["phase"] = json!("extras_restored");
                    write_tx(&tx_path, &tx)?;
                }
                if matches!(phase.as_str(), "swapped" | "boot_committed" | "extras_restored") {
                    if crypttab_fixed && tx["initramfs_rebuilt"] != true {
                        self.rebuild_initramfs_in_target(&cur, log)?;
                        tx["initramfs_rebuilt"] = json!(true);
                        write_tx(&tx_path, &tx)?;
                    }
                    let mut more = Map::new();
                    more.insert("new_bytes".into(), Value::Null);
                    more.insert("nested_subvolumes".into(), json!(nested));
                    if undo_boot_saved {
                        more.insert("boot_archived".into(), true.into());
                    }
                    more.extend(undo_label(&uid, id));
                    let meta = self.meta(
                        &uid,
                        &format!("Before restoring to: {about}"),
                        "Undo",
                        false,
                        &undo,
                        undo_boot_saved.then_some(undo_boot.as_path()),
                        more,
                    );
                    self.put_in(&next, &meta, &packages(&undo))?;
                    log_line(&next, &format!("restored {id} (undo point {uid}; resumed from phase {phase})"));
                    tx["phase"] = json!("indexed");
                    write_tx(&tx_path, &tx)?;
                }
                // The old root may still be the mounted `/`: it is sealed read-only at the next start.
                self.queue_seal(&store_dir, &uid, log);
                let _ = fs::remove_file(next.join(TX_MARKER));
                tx["phase"] = json!("done");
                write_tx(&tx_path, &tx)?;
                remove_tx(&tx_path);
                Ok(())
            })();
            if let Err(e) = resume_res {
                if boot_committed && undo_boot_saved && undo_boot.is_dir() {
                    if let Err(e2) = self.restore_boot(&undo_boot, false, log) {
                        log(&format!("could not restore the separate /boot from the undo archive: {}", e2.message));
                    }
                }
                let why = format!("the restore did not finish ({})", e.message);
                let out = self.failed_swap(res, &why, &top, &store_dir, &uid, &undo, &cur, &moved, &nested, log);
                remove_tx(&tx_path);
                if out.result["changed"] != true {
                    if let Ok(d) = Dir::open(&store_dir) {
                        d.remove_tree(OsStr::new(&format!("{BOOT_ARCHIVE}-{uid}")));
                    }
                }
                return Ok(out);
            }
            let warnings: Vec<String> =
                skipped.iter().map(|(p, why)| format!("Nested subvolume {p} was left in undo point {uid} ({why}).")).collect();
            res["ok"] = true.into();
            res["changed"] = true.into();
            res["undo_id"] = uid.into();
            res["message"] = format!("Restored to {id}.").into();
            res["nested_moved"] = json!(moved);
            res["nested_skipped"] = json!(skipped.iter().map(|(p, r)| json!({"path": p, "reason": r})).collect::<Vec<_>>());
            res["warnings"] = json!(warnings);
            return Ok(Restored { result: res, next_state_dir: Some(next) });
        }

        let nested = self.nested(&cur.to_string_lossy()).unwrap_or_default();
        let uid = match undo_hint {
            Some(u) if !store_dir.join(u).exists() => u.to_string(),
            _ => self.new_id()?,
        };
        let undo = store_dir.join(&uid);
        let undo_boot = store_dir.join(format!("{BOOT_ARCHIVE}-{uid}"));
        let tables = self.table_fixes(id, &src, &cur)?;
        let crypttab_fixed = tables.iter().any(|(f, _, _)| f == "etc/crypttab");
        let drop_undo_boot = || {
            if let Ok(d) = Dir::open(&store_dir) {
                d.remove_tree(OsStr::new(&format!("{BOOT_ARCHIVE}-{uid}")));
            }
        };
        let undo_boot_saved = match self.archive_boot(&undo_boot, None) {
            Ok(b) => b,
            Err(e) => {
                drop_undo_boot();
                did_not_start(&mut res, &e.message);
                return Ok(Restored { result: res, next_state_dir: None });
            }
        };
        progress("restore", 0.0, &format!("Restoring the system to {id}"));
        let mut synthetic_running = false;
        let mut boot_staged = false;
        let mut tx = json!({
            "id": id,
            "undo_id": uid,
            "phase": "staged",
            "undo_boot_saved": undo_boot_saved,
            "has_src_boot": src_boot.is_dir(),
            "nested": nested,
            "moved_nested": [],
            "crypttab_fixed": crypttab_fixed,
            "initramfs_rebuilt": false,
        });
        let made = (|| -> Result<()> {
            self.private_dir(&store_dir)?;
            if fs::symlink_metadata(&staging).is_ok() {
                let mut orphan = store_dir.join(format!(".orphan-{uid}"));
                if fs::symlink_metadata(&orphan).is_ok() {
                    orphan = store_dir.join(format!(".orphan-{uid}-{}", store::unix_now()));
                }
                fs::rename(&staging, &orphan).map_err(failed)?;
            }
            self.btrfs(&["subvolume", "snapshot", &src.to_string_lossy(), &staging.to_string_lossy()])?;
            self.carry_over(&cur, &staging, policy, log)?;
            self.apply_table_fixes(&staging.join(STATE_REL), &staging, &tables, log)?;
            let staged_state = staging.join(STATE_REL);
            let staged_running = staged_state.join("running.json");
            if !staged_running.exists() {
                let host_running = self.state("running.json");
                if host_running.is_file() {
                    store::ensure_dir(&staged_state, 0o755).map_err(failed)?;
                    let body = fs::read(&host_running).map_err(failed)?;
                    store::write_atomic(&staged_running, &body, 0o644).map_err(failed)?;
                } else {
                    write_json(&staged_running, &json!({"id": id, "undo_id": uid}), 0o644)?;
                    synthetic_running = true;
                }
            }
            write_json(&staged_state.join(TX_MARKER), &json!({"id": id, "undo_id": uid}), 0o600)?;
            write_tx(&tx_path, &tx)?;
            // On separate ext4 /boot, stage the restored kernels/initrds additively (fsync)
            // BEFORE exchanging `@` so both old and new kernels exist during the swap window.
            if src_boot.is_dir() {
                self.stage_boot_additive(&src_boot)?;
                boot_staged = true;
            }
            tx["phase"] = json!("boot_staged");
            write_tx(&tx_path, &tx)?;
            // SAFETY: `sync` has no preconditions.
            unsafe { libc::sync() };
            Ok(())
        })();
        if let Err(e) = made {
            let _ = self.delete_subvolume(&staging);
            if boot_staged && undo_boot_saved && undo_boot.is_dir() {
                let _ = self.restore_boot(&undo_boot, false, log);
            }
            remove_tx(&tx_path);
            drop_undo_boot();
            did_not_start(&mut res, &e.message);
            return Ok(Restored { result: res, next_state_dir: None });
        }
        if let Err(e) = exchange(&cur, &staging) {
            let _ = self.delete_subvolume(&staging);
            if boot_staged && undo_boot_saved && undo_boot.is_dir() {
                let _ = self.restore_boot(&undo_boot, false, log);
            }
            remove_tx(&tx_path);
            drop_undo_boot();
            did_not_start(&mut res, &e.to_string());
            return Ok(Restored { result: res, next_state_dir: None });
        }
        if let Err(e) = fs::rename(&staging, &undo) {
            let back = exchange(&cur, &staging).map_err(failed).and_then(|()| {
                self.delete_subvolume(&staging)
            });
            if back.is_ok() {
                if boot_staged && undo_boot_saved && undo_boot.is_dir() {
                    let _ = self.restore_boot(&undo_boot, false, log);
                }
                remove_tx(&tx_path);
                drop_undo_boot();
                did_not_start(&mut res, &e.to_string());
                return Ok(Restored { result: res, next_state_dir: None });
            }
            // The old system is still named @.nfua-new: put it back as the undo point would be.
            let why = format!("the restore did not start ({e})");
            let out = self.failed_swap(res, &why, &top, &store_dir, &uid, &staging, &cur, &[], &nested, log);
            remove_tx(&tx_path);
            return Ok(out);
        }
        // SAFETY: `sync` has no preconditions.
        unsafe { libc::sync() };
        if let Err(e) = {
            tx["phase"] = json!("swapped");
            write_tx(&tx_path, &tx)
        } {
            log(&format!("could not update transaction journal to swapped: {}", e.message));
        }
        progress("undo-made", 100.0, &uid);

        let next = cur.join(STATE_REL);
        let mut moved = Vec::new();
        let mut skipped = Vec::new();
        let mut boot_restored = boot_staged;
        let after = (|| -> Result<()> {
            self.move_nested(&undo, &cur, &nested, &mut moved, &mut skipped, Some((&mut tx, &tx_path)), log);
            if src_boot.is_dir() {
                boot_restored = true;
                // Keep update-grub off: `/` is still the old `@` here, so running update-grub would bake
                // `subvol=@nfua-restore/<uid>` into `/boot/grub/grub.cfg` on separate-/boot (LUKS2) installs.
                self.commit_boot(&src_boot)?;
            }
            tx["phase"] = json!("boot_committed");
            write_tx(&tx_path, &tx)?;
            self.restore_extras(&top, &src_extra, log);
            tx["phase"] = json!("extras_restored");
            write_tx(&tx_path, &tx)?;
            if crypttab_fixed {
                self.rebuild_initramfs_in_target(&cur, log)?;
                tx["initramfs_rebuilt"] = json!(true);
                write_tx(&tx_path, &tx)?;
            }
            let mut more = Map::new();
            more.insert("new_bytes".into(), Value::Null);
            more.insert("nested_subvolumes".into(), json!(nested));
            if undo_boot_saved {
                more.insert("boot_archived".into(), true.into());
            }
            more.extend(undo_label(&uid, id));
            let meta = self.meta(
                &uid,
                &format!("Before restoring to: {about}"),
                "Undo",
                false,
                &undo,
                undo_boot_saved.then_some(undo_boot.as_path()),
                more,
            );
            self.put_in(&next, &meta, &packages(&undo))?;
            tx["phase"] = json!("indexed");
            write_tx(&tx_path, &tx)?;
            let left: Vec<&str> = skipped.iter().map(|(p, _)| p.as_str()).collect();
            let extra = if left.is_empty() { String::new() } else { format!("; left in the undo point: {}", left.join(", ")) };
            let list = if moved.is_empty() { "none".to_string() } else { moved.join(", ") };
            log_line(&next, &format!("restored {id} (undo point {uid}; nested subvolumes moved: {list}{extra})"));
            Ok(())
        })();
        if let Err(e) = after {
            if boot_restored && undo_boot_saved && undo_boot.is_dir() {
                if let Err(e2) = self.restore_boot(&undo_boot, false, log) {
                    log(&format!("could not restore the separate /boot from the undo archive: {}", e2.message));
                }
            }
            let why = format!("the restore did not finish ({})", e.message);
            let out = self.failed_swap(res, &why, &top, &store_dir, &uid, &undo, &cur, &moved, &nested, log);
            let _ = fs::remove_file(next.join(TX_MARKER));
            remove_tx(&tx_path);
            if out.result["changed"] != true {
                drop_undo_boot();
            }
            return Ok(out);
        }
        // The running desktop (or this early start) still writes to the old root through its mount:
        // never made read-only under it. The next start seals it once it is no longer `/`.
        self.queue_seal(&store_dir, &uid, log);
        let _ = fs::remove_file(next.join(TX_MARKER));
        tx["phase"] = json!("done");
        let _ = write_tx(&tx_path, &tx);
        remove_tx(&tx_path);
        // Only now: until the journal is done, the new root itself says a restore runs (the boot step
        // finds it there too, whatever the layout).
        if synthetic_running {
            let _ = fs::remove_file(next.join("running.json"));
        }
        let warnings: Vec<String> =
            skipped.iter().map(|(p, why)| format!("Nested subvolume {p} was left in undo point {uid} ({why}).")).collect();
        let mut msg = format!("Restored to {id}.");
        if !warnings.is_empty() {
            msg += &format!(" {} nested subvolume(s) left in undo point {uid}.", warnings.len());
        }
        res["ok"] = true.into();
        res["changed"] = true.into();
        res["undo_id"] = uid.clone().into();
        res["message"] = msg.into();
        res["nested_moved"] = json!(moved);
        res["nested_skipped"] = json!(skipped.iter().map(|(p, r)| json!({"path": p, "reason": r})).collect::<Vec<_>>());
        res["warnings"] = json!(warnings);
        Ok(Restored { result: res, next_state_dir: Some(next) })
    }

    /// The journal of a swap that did not finish, found in the snapshot store (outside both roots)
    /// without mounting anything. `None` in a trial start (found at the next normal one).
    pub fn interrupted_journal(&self) -> Option<Value> {
        if self.kind != Kind::Btrfs || self.trial.is_some() {
            return None;
        }
        let tx = read_json(&self.cfg.path(self.store_mount()?).join(TX_JOURNAL))?;
        (tx["phase"] != "done" && tx["id"].as_str().is_some_and(is_id)).then_some(tx)
    }

    /// Count one more discovery of the interrupted journal (`discovered`).
    pub fn mark_journal(&self, seen: u64) -> Result<()> {
        let path = self.cfg.path(self.store_mount().ok_or_else(|| HelperError::failed("no snapshot store"))?).join(TX_JOURNAL);
        let mut tx = read_json(&path).ok_or_else(|| HelperError::failed("the journal is gone"))?;
        tx["discovered"] = seen.into();
        write_tx(&path, &tx)
    }

    /// Remember an undo point to be made read-only once it is no longer the mounted root.
    fn queue_seal(&self, store_dir: &Path, uid: &str, log: &dyn Fn(&str)) {
        let path = store_dir.join(SEAL_QUEUE);
        let mut list = read_json(&path).and_then(|v| v["pending"].as_array().cloned()).unwrap_or_default();
        if !list.iter().any(|x| x == uid) {
            list.push(uid.into());
        }
        let done = store::ensure_dir(path.parent().unwrap_or(store_dir), 0o700).map_err(failed).and_then(|()| write_json(&path, &json!({"pending": list}), 0o600));
        if let Err(e) = done {
            log(&format!("the undo point {uid} stays writable for now: {}", e.message));
        }
    }

    /// `nfua-snapshot-sync` at the start: undo points that are no longer the mounted root (nor mounted
    /// anywhere) become read-only. Returns the ids sealed now.
    pub fn seal_pending(&self) -> Vec<String> {
        let Ok(store) = self.store() else { return Vec::new() };
        let path = store.join(SEAL_QUEUE);
        let Some(list) = read_json(&path).and_then(|v| v["pending"].as_array().cloned()) else { return Vec::new() };
        let root = self.subvols.info(&self.cfg.path("/")).ok();
        let (mut sealed, mut left) = (Vec::new(), Vec::new());
        for uid in list.iter().filter_map(Value::as_str).filter(|u| is_id(u)) {
            let tree = store.join(uid);
            if !fs::symlink_metadata(&tree).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let mounted = self.mounts.iter().any(|m| m.fstype == "btrfs" && m.root.trim_end_matches('/').ends_with(&format!("/{uid}")));
            let free = match (&root, self.subvols.info(&tree)) {
                (Some(r), Ok(i)) => i.treeid != r.treeid && !mounted,
                _ => false,
            };
            if free && self.subvols.set_readonly(&tree, true).is_ok() {
                sealed.push(uid.to_string());
            } else {
                left.push(Value::from(uid));
            }
        }
        if left.is_empty() {
            let _ = fs::remove_file(&path);
        } else {
            let _ = write_json(&path, &json!({"pending": left}), 0o600);
        }
        sealed
    }

    /// What a restore carries from the old `@` into the restored one, by policy.
    fn carry_list(&self, policy: CarryPolicy) -> Vec<&'static str> {
        let separate = |p: &str| self.mounts.iter().any(|m| m.point == p);
        let mut v: Vec<&'static str> = match policy {
            // A separate subvolume (/var/log on layout v1/v2) is not part of a snapshot at all.
            CarryPolicy::Scheduled => CARRY_EXTRA.iter().copied().filter(|p| !separate(p)).chain(KEPT_ON_RESTORE.iter().copied()).collect(),
            CarryPolicy::Emergency => EMERGENCY_STATE.to_vec(),
        };
        if self.flag("keep_identity") {
            v.extend(IDENTITY);
        }
        v
    }

    /// The restore system, the logs and (with `keep_identity`) the accounts of the old `@` go into the
    /// restored one. With the emergency policy every copy is best-effort and only logged.
    fn carry_over(&self, old: &Path, new: &Path, policy: CarryPolicy, log: &dyn Fn(&str)) -> Result<()> {
        for pat in self.carry_list(policy) {
            for rel in expand(old, pat) {
                let done = self.carry_one(old, new, &rel);
                match (done, policy) {
                    (Ok(()), _) => {}
                    (Err(e), CarryPolicy::Emergency) => log(&format!("could not carry /{rel} over: {}", e.message)),
                    (Err(e), CarryPolicy::Scheduled) => return Err(e),
                }
            }
        }
        let _ = fs::remove_file(new.join(STATE_REL).join("pending.json"));
        Ok(())
    }

    /// One path from the old `@` into the restored one, never through a link on either side: both
    /// parent folders are opened descriptor by descriptor (`O_NOFOLLOW`), missing ones are made with
    /// the old system's owner and mode. Identity files are copied here and their owner and mode
    /// checked; bigger trees go through `cp -a` addressed through the pinned folders.
    fn carry_one(&self, old: &Path, new: &Path, rel: &str) -> Result<()> {
        let fail = |e: std::io::Error| HelperError::failed(format!("could not carry /{rel} over: {e}"));
        let (src_root, dst_root) = (Dir::open(old).map_err(fail)?, Dir::open(new).map_err(fail)?);
        if IDENTITY.iter().any(|i| i.trim_start_matches('/') == rel) {
            return dst_root.copy_confined_from(&src_root, rel).map_err(fail);
        }
        let p = Path::new(rel);
        let name = p.file_name().ok_or_else(|| HelperError::failed(format!("/{rel} is not a plain path")))?;
        let parent = p.parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
        let (sp, dp) = if parent.is_empty() {
            (src_root.dup().map_err(fail)?, dst_root.dup().map_err(fail)?)
        } else {
            (src_root.below(&parent).map_err(fail)?, dst_root.mkdirs_like(&[&src_root], &parent).map_err(fail)?)
        };
        if let Ok(st) = dp.stat_at(name) {
            if dirfd::is_dir(&st) {
                if !dp.remove_tree(name).is_empty() {
                    return Err(HelperError::failed(format!("could not replace /{rel} in the restored system")));
                }
            } else {
                dp.unlink(name).map_err(fail)?;
            }
        }
        let n = name.to_string_lossy();
        let (from, to) = (format!("/proc/self/fd/{}/{n}", sp.fd()), format!("/proc/self/fd/{}/{n}", dp.fd()));
        let io = crate::runner::Io { fds: &[sp.fd(), dp.fd()], ..Default::default() };
        let out = self.runner.run_io(Tool::Cp, &["-a", "--reflink=auto", "--", &from, &to], io).map_err(HelperError::failed)?;
        if !out.ok {
            return Err(HelperError::failed(format!("could not carry /{rel} over: {}", short(&out.why(), 200))));
        }
        Ok(())
    }

    /// Debconf's database saved next to the snapshot goes back into `@var_cache`, so debconf matches the
    /// restored dpkg state. Atomic per file; `passwords.dat` stays root's alone. Best-effort, logged.
    fn restore_extras(&self, top: &Path, saved: &Path, log: &dyn Fn(&str)) {
        let target = top.join("@var_cache/debconf");
        if !saved.is_dir() || !fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
            return;
        }
        for f in nfua_btrfs::layout::ROLLED_BACK_OUTSIDE_ROOT {
            let Some(name) = Path::new(f).file_name() else { continue };
            let from = saved.join(name);
            if !fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
                continue;
            }
            let mode = if name == "passwords.dat" { 0o600 } else { 0o644 };
            let done = fs::read(&from).and_then(|b| store::write_atomic(&target.join(name), &b, mode));
            if let Err(e) = done {
                log(&format!("could not put the debconf database back ({}): {e}", name.to_string_lossy()));
            }
        }
    }

    /// Whether a nested subvolume of the old `@` may move: no link on the way, allow-listed or the whole
    /// chain root's and not writable by others. `None` = it is not there.
    fn nested_source_ok(old: &Path, rel: &str) -> Option<std::result::Result<(), String>> {
        if !plain_rel(rel) {
            return Some(Err("invalid relative path".into()));
        }
        let allowed = ALLOWED_NESTED.iter().any(|p| rel == *p || rel.starts_with(&format!("{p}/")));
        let parts: Vec<&str> = rel.split('/').collect();
        let mut here = old.to_path_buf();
        let mut chain = vec![here.clone()];
        for p in &parts {
            here = here.join(p);
            chain.push(here.clone());
        }
        let last = chain.len() - 1;
        for (i, p) in chain.iter().enumerate() {
            let m = match fs::symlink_metadata(p) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && i == last => return None,
                Err(e) => return Some(Err(e.to_string())),
            };
            if m.file_type().is_symlink() {
                return Some(Err("link along the source path".into()));
            }
            if !m.is_dir() {
                return Some(Err("not a folder along the source path".into()));
            }
            if !allowed && (m.uid() != 0 || m.mode() & 0o022 != 0) {
                return Some(Err("not allow-listed and not root's alone".into()));
            }
        }
        Some(Ok(()))
    }

    /// Nested subvolumes move from the old `@` to the restored one; unsafe ones stay in the undo point.
    #[allow(clippy::too_many_arguments)]
    fn move_nested(
        &self,
        old: &Path,
        new: &Path,
        nested: &[String],
        moved: &mut Vec<String>,
        skipped: &mut Vec<(String, String)>,
        mut tx_state: Option<(&mut Value, &Path)>,
        log: &dyn Fn(&str),
    ) {
        for rel in nested {
            if moved.iter().any(|m| rel == m || rel.starts_with(&format!("{m}/"))) {
                continue;
            }
            let shown: String = short(&rel.replace(char::is_control, "?"), 120);
            let mut skip = |why: String| {
                log(&format!("nested subvolume {shown} left in the undo point: {why}"));
                skipped.push((shown.clone(), why));
            };
            match Self::nested_source_ok(old, rel) {
                None => continue,
                Some(Err(why)) => {
                    skip(why);
                    continue;
                }
                Some(Ok(())) => {}
            }
            // The parent in the restored system: real folders only, made where missing.
            let (parent, leaf) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
            let mut dir = match Dir::open(new) {
                Ok(d) => d,
                Err(e) => {
                    skip(e.to_string());
                    continue;
                }
            };
            let mut bad = None;
            for p in parent.split('/').filter(|p| !p.is_empty()) {
                let n = OsStr::new(p);
                if !dir.exists(n).unwrap_or(false) && dir.mkdir(n, 0o755).is_err() {
                    bad = Some(format!("could not make {p}"));
                    break;
                }
                match dir.sub(n) {
                    Ok(d) => dir = d,
                    Err(e) => {
                        bad = Some(format!("unsafe destination parent ({e})"));
                        break;
                    }
                }
            }
            if let Some(why) = bad {
                skip(why);
                continue;
            }
            let name = OsStr::new(leaf);
            match dir.stat_at(name) {
                Ok(st) if dirfd::is_dir(&st) => {
                    let empty = dir.sub(name).and_then(|d| d.names()).is_ok_and(|n| n.is_empty());
                    if !empty || dir.rmdir(name).is_err() {
                        skip("not empty in the restored system".into());
                        continue;
                    }
                }
                Ok(_) => {
                    skip("not a folder in the restored system".into());
                    continue;
                }
                Err(_) => {}
            }
            match fs::rename(old.join(rel), new.join(rel)) {
                Ok(()) => {
                    moved.push(rel.clone());
                    if let Some((tx, tx_path)) = tx_state.as_mut() {
                        tx["moved_nested"] = json!(moved);
                        if let Err(e) = write_tx(tx_path, tx) {
                            log(&format!("could not persist moved nested subvolume {shown} in journal: {}", e.message));
                        }
                    }
                }
                Err(e) => skip(e.to_string()),
            }
        }
    }

    /// A step after the swap failed: the old `@` goes back. "Nothing was changed" only when that worked.
    #[allow(clippy::too_many_arguments)]
    fn failed_swap(
        &self,
        mut res: Value,
        why: &str,
        top: &Path,
        store_dir: &Path,
        uid: &str,
        undo: &Path,
        cur: &Path,
        moved: &[String],
        nested: &[String],
        log: &dyn Fn(&str),
    ) -> Restored {
        log(&format!("restore failed: {why}; putting the system back"));
        let id = res["id"].as_str().unwrap_or("").to_string();
        let why = {
            let mut c = why.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        };
        let Some(back) = self.put_back(store_dir, uid, undo, cur, moved, nested, log) else {
            res["message"] = format!("{why}. Your system was put back; nothing was changed.").into();
            self.log_change(&format!("restore of {id} failed and was put back: {why}"));
            return Restored { result: res, next_state_dir: None };
        };
        res["changed"] = true.into();
        let mut next_state_dir = None;
        if cur.is_dir() && undo.is_dir() {
            res["undo_id"] = uid.into();
            res["message"] = format!(
                "{why}, and putting the system back failed too ({back}). The computer starts from a half-restored \
                 system; the system as it was is kept as the undo point {uid}. Go back to it in System Restore, then restart."
            )
            .into();
            let next = cur.join(STATE_REL);
            let mut more = Map::new();
            more.insert("new_bytes".into(), Value::Null);
            more.insert("nested_subvolumes".into(), json!(nested));
            let undo_boot = store_dir.join(format!("{BOOT_ARCHIVE}-{uid}"));
            let has_boot = undo_boot.is_dir();
            if has_boot {
                more.insert("boot_archived".into(), true.into());
            }
            let meta = self.meta(
                uid,
                &format!("System before the failed restore to {id}"),
                "Undo",
                true,
                undo,
                has_boot.then_some(undo_boot.as_path()),
                more,
            );
            match self.put_in(&next, &meta, &packages(undo)) {
                Ok(()) => {
                    log_line(&next, &format!("restore of {id} failed and could not be put back: {why} / {back}"));
                    next_state_dir = Some(next);
                }
                Err(e) => log(&format!("could not list the undo point in the half-restored system: {}", e.message)),
            }
        } else if cur.is_dir() {
            // The old `@` was swapped back, but some nested subvolumes remained trapped in `.failed-<uid>`.
            res["undo_id"] = Value::Null;
            res["message"] = format!(
                "{why}. The old system was swapped back as @, but putting everything back was incomplete ({back})."
            )
            .into();
            res["warnings"] = json!([back]);
        } else {
            res["undo_id"] = uid.into();
            let rel = undo.strip_prefix(top).unwrap_or(undo).display().to_string();
            res["message"] = format!(
                "{why}, and putting the system back failed too ({back}). No system is set to start: from a live system, \
                 mount the btrfs top-level volume and rename {rel} to @."
            )
            .into();
        }
        self.log_change(&format!("restore of {id} failed and could NOT be put back: {why} / {back}"));
        Restored { result: res, next_state_dir }
    }

    /// Undo a half-done swap. `None` only when the old `@` is `@` again AND every nested subvolume
    /// moved back cleanly (nothing trapped in `.failed-<uid>`).
    #[allow(clippy::too_many_arguments)]
    fn put_back(
        &self,
        store_dir: &Path,
        uid: &str,
        undo: &Path,
        cur: &Path,
        moved: &[String],
        nested: &[String],
        log: &dyn Fn(&str),
    ) -> Option<String> {
        // Reconcile moved nested subvolumes from both the persisted list and what currently lives
        // in `cur` vs `undo` (handles crashes between fs::rename and journal write, or resume after move).
        let mut to_restore: Vec<String> = Vec::new();
        for rel in moved {
            if plain_rel(rel) && !to_restore.iter().any(|r| r == rel) {
                to_restore.push(rel.clone());
            }
        }
        for rel in nested {
            if !plain_rel(rel) {
                continue;
            }
            if to_restore.iter().any(|m| rel == m || rel.starts_with(&format!("{m}/"))) {
                continue;
            }
            let in_cur = fs::symlink_metadata(cur.join(rel)).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
            let in_undo = fs::symlink_metadata(undo.join(rel)).is_ok();
            if in_cur && !in_undo {
                to_restore.push(rel.clone());
            }
        }
        let mut stuck = Vec::new();
        for rel in to_restore.iter().rev() {
            let src = cur.join(rel);
            let dst = undo.join(rel);
            let src_exists = fs::symlink_metadata(&src).is_ok();
            let dst_exists = fs::symlink_metadata(&dst).is_ok();
            if !src_exists && dst_exists {
                continue;
            }
            if let Err(e) = fs::rename(&src, &dst) {
                log(&format!("nested subvolume {rel} could not be moved back: {e}"));
                stuck.push(rel.clone());
            }
        }
        let mut aside = None;
        if fs::symlink_metadata(cur).is_ok() {
            // Atomically exchange cur and undo so `@` never stops existing mid-rollback.
            if let Err(e) = exchange(cur, undo) {
                return Some(format!("the old @ could not be swapped back: {e}"));
            }
            let _ = self.private_dir(store_dir);
            let a = store_dir.join(format!(".failed-{uid}"));
            match fs::rename(undo, &a) {
                Ok(()) => aside = Some(a),
                Err(e) => log(&format!("the half-restored copy {} could not be moved aside: {e}", undo.display())),
            }
        } else if let Err(e) = fs::rename(undo, cur) {
            return Some(format!("the old @ could not be renamed back: {e}"));
        }
        if !stuck.is_empty() {
            let holder = aside
                .as_ref()
                .map(|a| a.display().to_string())
                .unwrap_or_else(|| undo.display().to_string());
            let msg = format!(
                "nested subvolumes ({}) could not be moved back and remain in {}",
                stuck.join(", "),
                holder
            );
            log(&msg);
            return Some(msg);
        }
        if let Some(a) = aside {
            if let Err(e) = self.delete_subvolume(&a) {
                log(&format!("the half-restored copy {} could not be removed: {}", a.display(), e.message));
            }
        }
        None
    }
}

/// The state folder inside a system tree.
const STATE_REL: &str = "var/lib/nfua-restore";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_one_part_at_a_time() {
        assert!(part_matches("*.wants", "multi-user.target.wants"));
        assert!(part_matches("nfua-restore-*", "nfua-restore-boot.service"));
        assert!(!part_matches("nfua-restore-*", "other.service"));
        assert!(!part_matches("*", ".."));
        let r = crate::testing::temp_root("rb-glob");
        r.write("/etc/systemd/system/multi-user.target.wants/nfua-restore-x.service", "");
        r.write("/etc/systemd/system/nfua-restore-boot.service", "");
        r.write("/etc/systemd/system/other.service", "");
        r.write("/etc/nfua-restore/restore.json", "{}");
        let base = r.path("/");
        assert_eq!(expand(&base, "/etc/systemd/system/*.wants/nfua-restore-*"), ["etc/systemd/system/multi-user.target.wants/nfua-restore-x.service"]);
        assert_eq!(expand(&base, "/etc/systemd/system/nfua-restore-*"), ["etc/systemd/system/nfua-restore-boot.service"]);
        assert_eq!(expand(&base, "/etc/nfua-restore/*"), ["etc/nfua-restore/restore.json"]);
        assert_eq!(expand(&base, "/var/log"), Vec::<String>::new());
        assert!(plain_rel("var/lib/docker") && !plain_rel("../x") && !plain_rel("/x") && !plain_rel("a//b"));
    }

    /// The restored tree (staging) has a link where a parent folder should be: the carry-over stops
    /// there; nothing outside the staged tree is removed or written. Identity files keep their mode.
    #[test]
    fn carry_over_never_leaves_the_staged_tree() {
        use crate::testing::{ok, MockRunner};
        let r = crate::testing::temp_root("rb-carry-confined");
        let (old, new) = (r.path("/old"), r.path("/new"));
        r.write("/old/etc/shadow", "u:TODAY:1::::::\n");
        fs::set_permissions(old.join("etc/shadow"), fs::Permissions::from_mode(0o640)).unwrap();
        r.write("/old/var/log/syslog", "today");
        r.write("/outside/shadow", "must stay");
        r.write("/outside-log/log/keep", "must stay");
        fs::create_dir_all(&new).unwrap();
        std::os::unix::fs::symlink(r.path("/outside"), new.join("etc")).unwrap();
        std::os::unix::fs::symlink(r.path("/outside-log"), new.join("var")).unwrap();
        let run = MockRunner::new(|_, _| ok(""));
        let p = Points::new(&r.config(), run.clone(), Arc::new(|| Ok((1 << 40, 1 << 39))));
        assert!(p.carry_one(&old, &new, "etc/shadow").is_err());
        assert!(p.carry_one(&old, &new, "var/log").is_err());
        assert_eq!(r.read("/outside/shadow"), "must stay");
        assert_eq!(r.read("/outside-log/log/keep"), "must stay");
        assert!(run.lines().is_empty(), "cp never ran");
        // A plain staged tree: identity copied with its mode; a tree goes through the pinned folders.
        fs::remove_file(new.join("etc")).unwrap();
        fs::remove_file(new.join("var")).unwrap();
        p.carry_one(&old, &new, "etc/shadow").unwrap();
        assert_eq!(r.read("/new/etc/shadow"), "u:TODAY:1::::::\n");
        assert_eq!(fs::metadata(new.join("etc/shadow")).unwrap().permissions().mode() & 0o777, 0o640);
        p.carry_one(&old, &new, "var/log").unwrap();
        let cp = run.lines().into_iter().find(|l| l.starts_with("Cp")).unwrap();
        assert!(cp.contains("/proc/self/fd/") && cp.ends_with("/log"), "{cp}");
    }
}

