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
    "/usr/libexec/nfua/nfua-helperd",
    "/usr/share/dbus-1/system-services/io.github.nfuaos.Restore1.service",
    "/etc/dbus-1/system.d/io.github.nfuaos.Restore1.conf",
    "/usr/share/dbus-1/system.d/io.github.nfuaos.Restore1.conf",
    "/usr/share/polkit-1/actions/io.github.nfuaos.restore.policy",
    "/etc/systemd/system/nfua-restore-*",
    "/etc/systemd/system/*.wants/nfua-restore-*",
    "/usr/lib/systemd/system/nfua-restore-*",
    "/etc/apt/apt.conf.d/80nfua-restore",
    "/boot/grub/grubenv",
    "/boot/grub/x86_64-efi/*",
    "/boot/grub/i386-pc/*",
    "/boot/grub/fonts/*",
    "/boot/grub/locale/*",
];

/// Carried from the old `@` into the restored one besides the kept paths.
const CARRY_EXTRA: &[&str] = &["/var/lib/nfua-restore", "/var/log"];

/// Nested subvolumes that always move to the restored `@`; others only when the whole chain is
/// root's and not writable by others.
const ALLOWED_NESTED: &[&str] = &["var/lib/docker", "var/lib/containers", "var/lib/machines", "var/lib/portables"];

const BOOT_LEFT_OUT: &[&str] = &["/efi", "/efi/*", "/lost+found"];
const LOG_MAX: u64 = 1024 * 1024;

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
    // Both names are valid C strings for the whole call.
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

    /// Copies the archived separate /boot of a point back, then updates the boot menu.
    fn restore_boot(&self, archive: &Path, log: &dyn Fn(&str)) -> Result<bool> {
        if !self.separate_boot() || !archive.is_dir() {
            return Ok(false);
        }
        let boot = self.cfg.path("/boot");
        store::ensure_dir(&boot, 0o755).map_err(failed)?;
        let mut a: Vec<String> =
            ["-aHAXx", "--numeric-ids", "--modify-window=-1", "--delete"].map(String::from).to_vec();
        a.extend(BOOT_LEFT_OUT.iter().map(|r| format!("--exclude={r}")));
        a.extend(KEPT_ON_RESTORE.iter().filter_map(|k| k.strip_prefix("/boot")).map(|r| format!("--exclude={r}")));
        a.push(format!("{}/", archive.display()));
        a.push(format!("{}/", boot.display()));
        let list: Vec<&str> = a.iter().map(String::as_str).collect();
        let out = self.tool(Tool::Rsync, &list)?;
        if out.code != Some(0) {
            return Err(HelperError::failed(format!("could not restore the separate /boot: {}", out.why())));
        }
        match self.tool(Tool::UpdateGrub, &[]) {
            Ok(o) if o.ok => {}
            Ok(o) => log(&format!("update-grub failed after restoring /boot: {}", short(&o.why(), 200))),
            Err(e) => log(&format!("update-grub could not run after restoring /boot: {}", e.message)),
        }
        Ok(true)
    }

    /// Carry a scheduled restore out. `Err` = nothing was changed (the point was refused); every other
    /// outcome, good or bad, is in the result.
    pub fn restore(&self, id: &str, undo_id: Option<&str>, progress: OnProgress<'_>, log: &dyn Fn(&str)) -> Result<Restored> {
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
            Kind::Btrfs => self.restore_btrfs(id, progress, log),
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
        match self.apply_copy(id, progress, log) {
            Ok(msg) => {
                self.apply_table_fixes(&self.cfg.state_dir(STATE), &self.cfg.path("/"), &tables, log)?;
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
        self.restore_boot(&self.boot_archive(id)?, log)?;
        Ok(format!("{} files restored", stats.get("new_files").and_then(Value::as_u64).unwrap_or(0)))
    }

    // ---- btrfs

    fn btrfs(&self, args: &[&str]) -> Result<()> {
        self.must(Tool::Btrfs, args).map(drop)
    }

    /// The store as seen from the top-level volume.
    fn top_store(&self, top: &Path) -> PathBuf {
        let sub = self.mounts.iter().rev().find(|m| m.point == SNAPSHOTS && m.fstype == "btrfs").map(|m| m.root.clone());
        top.join(sub.as_deref().map_or("@nfua-restore", |s| s.trim_matches('/')))
    }

    fn restore_btrfs(&self, id: &str, progress: OnProgress<'_>, log: &dyn Fn(&str)) -> Result<Restored> {
        let top = self.top_volume()?;
        let store_dir = self.top_store(&top);
        let cur = top.join("@");
        let staging = top.join("@.nfua-new");
        let nested = self.nested(&cur.to_string_lossy()).unwrap_or_default();
        let uid = self.new_id()?;
        let (undo, src) = (store_dir.join(&uid), store_dir.join(id));
        let (src_boot, undo_boot) = (store_dir.join(format!("{BOOT_ARCHIVE}-{id}")), store_dir.join(format!("{BOOT_ARCHIVE}-{uid}")));
        let tables = self.table_fixes(id, &src, &cur)?;
        let about = self.about(id);
        let mut res = json!({
            "id": id, "description": about, "engine": self.kind.name(), "ok": false, "changed": false, "undo_id": null,
        });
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
        let made = (|| -> Result<()> {
            match fs::symlink_metadata(&staging) {
                Ok(m) if m.is_dir() => self.btrfs(&["subvolume", "delete", &staging.to_string_lossy()])?,
                Ok(_) => fs::remove_file(&staging).map_err(failed)?,
                Err(_) => {}
            }
            self.btrfs(&["subvolume", "snapshot", &src.to_string_lossy(), &staging.to_string_lossy()])?;
            unsafe { libc::sync() };
            Ok(())
        })();
        if let Err(e) = made {
            drop_undo_boot();
            did_not_start(&mut res, &e.message);
            return Ok(Restored { result: res, next_state_dir: None });
        }
        if let Err(e) = exchange(&cur, &staging) {
            let _ = self.btrfs(&["subvolume", "delete", &staging.to_string_lossy()]);
            drop_undo_boot();
            did_not_start(&mut res, &e.to_string());
            return Ok(Restored { result: res, next_state_dir: None });
        }
        if let Err(e) = fs::rename(&staging, &undo) {
            let back = exchange(&cur, &staging).map_err(failed).and_then(|()| {
                self.btrfs(&["subvolume", "delete", &staging.to_string_lossy()])
            });
            if back.is_ok() {
                drop_undo_boot();
                did_not_start(&mut res, &e.to_string());
                return Ok(Restored { result: res, next_state_dir: None });
            }
            // The old system is still named @.nfua-new: put it back as the undo point would be.
            let why = format!("the restore did not start ({e})");
            return Ok(self.failed_swap(res, &why, &top, &store_dir, &uid, &staging, &cur, &[], &nested, log));
        }
        let next = cur.join(STATE_REL);
        let mut moved = Vec::new();
        let mut skipped = Vec::new();
        let mut boot_restored = false;
        let after = (|| -> Result<()> {
            self.carry_over(&undo, &cur)?;
            self.move_nested(&undo, &cur, &nested, &mut moved, &mut skipped, log);
            self.apply_table_fixes(&next, &cur, &tables, log)?;
            if src_boot.is_dir() {
                boot_restored = true;
                self.restore_boot(&src_boot, log)?;
            }
            let mut more = Map::new();
            more.insert("new_bytes".into(), Value::Null);
            more.insert("nested_subvolumes".into(), json!(nested));
            if undo_boot_saved {
                more.insert("boot_archived".into(), true.into());
            }
            let meta = self.meta(&uid, &format!("Before restoring to: {about}"), "Undo", false, &undo, more);
            self.put_in(&next, &meta, &packages(&undo))?;
            let left: Vec<&str> = skipped.iter().map(|(p, _)| p.as_str()).collect();
            let extra = if left.is_empty() { String::new() } else { format!("; left in the undo point: {}", left.join(", ")) };
            let list = if moved.is_empty() { "none".to_string() } else { moved.join(", ") };
            log_line(&next, &format!("restored {id} (undo point {uid}; nested subvolumes moved: {list}{extra})"));
            Ok(())
        })();
        if let Err(e) = after {
            if boot_restored && undo_boot_saved && undo_boot.is_dir() {
                if let Err(e2) = self.restore_boot(&undo_boot, log) {
                    log(&format!("could not restore the separate /boot from the undo archive: {}", e2.message));
                }
            }
            let why = format!("the restore did not finish ({})", e.message);
            let out = self.failed_swap(res, &why, &top, &store_dir, &uid, &undo, &cur, &moved, &nested, log);
            if out.result["changed"] != true {
                drop_undo_boot();
            }
            return Ok(out);
        }
        if let Err(e) = self.btrfs(&["property", "set", "-ts", &undo.to_string_lossy(), "ro", "true"]) {
            log(&format!("could not make the undo point read-only: {}", e.message));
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

    /// The restore system and the logs of the old `@` go into the restored one.
    fn carry_over(&self, old: &Path, new: &Path) -> Result<()> {
        for pat in CARRY_EXTRA.iter().chain(KEPT_ON_RESTORE) {
            for rel in expand(old, pat) {
                let (src, dst) = (old.join(&rel), new.join(&rel));
                match fs::symlink_metadata(&dst) {
                    Ok(m) if m.is_dir() => {
                        let parent = Dir::open(dst.parent().unwrap_or(new)).map_err(failed)?;
                        let name = dst.file_name().unwrap_or_default();
                        if !parent.remove_tree(name).is_empty() {
                            return Err(HelperError::failed(format!("could not replace /{rel} in the restored system")));
                        }
                    }
                    Ok(_) => fs::remove_file(&dst).map_err(failed)?,
                    Err(_) => {}
                }
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p).map_err(failed)?;
                }
                let out = self.tool(Tool::Cp, &["-a", "--reflink=auto", &src.to_string_lossy(), &dst.to_string_lossy()])?;
                if !out.ok {
                    return Err(HelperError::failed(format!("could not carry /{rel} over: {}", short(&out.why(), 200))));
                }
            }
        }
        for n in ["pending.json", "running.json"] {
            let _ = fs::remove_file(new.join(STATE_REL).join(n));
        }
        Ok(())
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
    fn move_nested(
        &self,
        old: &Path,
        new: &Path,
        nested: &[String],
        moved: &mut Vec<String>,
        skipped: &mut Vec<(String, String)>,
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
                Ok(()) => moved.push(rel.clone()),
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
        let Some(back) = self.put_back(store_dir, uid, undo, cur, moved, log) else {
            res["message"] = format!("{why}. Your system was put back; nothing was changed.").into();
            self.log_change(&format!("restore of {id} failed and was put back: {why}"));
            return Restored { result: res, next_state_dir: None };
        };
        res["changed"] = true.into();
        res["undo_id"] = uid.into();
        let mut next_state_dir = None;
        if cur.is_dir() {
            res["message"] = format!(
                "{why}, and putting the system back failed too ({back}). The computer starts from a half-restored \
                 system; the system as it was is kept as the undo point {uid}. Go back to it in System Restore, then restart."
            )
            .into();
            let next = cur.join(STATE_REL);
            let mut more = Map::new();
            more.insert("new_bytes".into(), Value::Null);
            more.insert("nested_subvolumes".into(), json!(nested));
            let meta = self.meta(uid, &format!("System before the failed restore to {id}"), "Undo", true, undo, more);
            match self.put_in(&next, &meta, &packages(undo)) {
                Ok(()) => {
                    log_line(&next, &format!("restore of {id} failed and could not be put back: {why} / {back}"));
                    next_state_dir = Some(next);
                }
                Err(e) => log(&format!("could not list the undo point in the half-restored system: {}", e.message)),
            }
        } else {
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

    /// Undo a half-done swap. `None` when the old `@` is `@` again, else what went wrong.
    fn put_back(&self, store_dir: &Path, uid: &str, undo: &Path, cur: &Path, moved: &[String], log: &dyn Fn(&str)) -> Option<String> {
        let mut stuck = Vec::new();
        for rel in moved.iter().rev() {
            if let Err(e) = fs::rename(cur.join(rel), undo.join(rel)) {
                log(&format!("nested subvolume {rel} could not be moved back: {e}"));
                stuck.push(rel.clone());
            }
        }
        let mut aside = None;
        if fs::symlink_metadata(cur).is_ok() {
            let a = store_dir.join(format!(".failed-{uid}"));
            if let Err(e) = fs::rename(cur, &a) {
                return Some(format!("the half-restored @ could not be moved aside: {e}"));
            }
            aside = Some(a);
        }
        if let Err(e) = fs::rename(undo, cur) {
            if let Some(a) = &aside {
                let _ = fs::rename(a, cur);
            }
            return Some(format!("the old @ could not be renamed back: {e}"));
        }
        match aside {
            Some(a) if !stuck.is_empty() => log(&format!(
                "the half-restored copy {} is kept: it still holds the nested subvolumes {}",
                a.display(),
                stuck.join(", ")
            )),
            Some(a) => {
                if let Err(e) = self.btrfs(&["subvolume", "delete", &a.to_string_lossy()]) {
                    log(&format!("the half-restored copy {} could not be removed: {}", a.display(), e.message));
                }
            }
            None => {}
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
}
