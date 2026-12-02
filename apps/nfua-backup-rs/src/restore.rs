//! Safe restore engine with conflict resolution, symlink-escape protection,
//! atomic replacement, and undo-copy support mirroring `nfua_backup.restore`.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{self as unix_fs, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::fmt_util::{now_unix, LocalTm};
use crate::safety;
use crate::settings::{self, SETTINGS_EXTRA, SETTINGS_ITEMS};

pub const CONFLICTS: &[&str] = &["keep_both", "replace", "skip"];

/// Never restored back into their original place inside `$HOME`.
pub const OWN: &[&str] = &[
    ".config/nfua/backup",
    ".local/state/nfua/backup",
    ".config/systemd/user/nfua-backup.timer",
    ".config/systemd/user/nfua-backup.service",
    ".config/systemd/user/nfua-backup.timer.d",
];

pub fn own_file(dst: &Path, home: &Path) -> bool {
    let Ok(rel) = dst.strip_prefix(home) else {
        return false;
    };
    let rel_s = rel.to_string_lossy();
    OWN.iter()
        .any(|o| rel_s == *o || rel_s.starts_with(&format!("{o}/")))
}

/// Validate a snapshot-relative item path (`home/...` or `root/...`, no `.` / `..` / NUL).
pub fn check_item(item: &str) -> Result<String, String> {
    if item.contains('\0') {
        return Err(format!("not a path inside a version: {item:?}"));
    }
    let clean = item.trim_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if clean.is_empty()
        || !matches!(parts[0], "home" | "root")
        || parts.iter().any(|&p| matches!(p, "" | "." | ".."))
    {
        return Err(format!("not a path inside a version: {item:?}"));
    }
    Ok(clean.to_string())
}

/// Compute destination path for `item` (to original place or into `to`).
pub fn destination(item: &str, to: Option<&Path>, home: Option<&Path>) -> Result<PathBuf, String> {
    let clean = check_item(item)?;
    let (kind, rest) = match clean.split_once('/') {
        Some((k, r)) => (k, r),
        None => (clean.as_str(), ""),
    };
    if let Some(t) = to {
        let sub = t.join(kind);
        return Ok(if rest.is_empty() { sub } else { sub.join(rest) });
    }
    if kind == "home" {
        let h = home
            .map(Path::to_path_buf)
            .unwrap_or_else(settings::home);
        return Ok(if rest.is_empty() { h } else { h.join(rest) });
    }
    Ok(PathBuf::from(format!("/{rest}")))
}

fn inside(root_real: &Path, path: &Path) -> bool {
    let real = safety::realpath_lenient(path);
    real == root_real || real.starts_with(root_real)
}

fn check_dest_safety(
    dest_root: &Path,
    dst: &Path,
    is_dir: bool,
    walk_root: Option<&Path>,
) -> Result<(), String> {
    if dst.as_os_str().as_bytes().contains(&0) {
        return Err("invalid NUL byte in destination path".to_string());
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new("/"));
    if !inside(dest_root, parent) || (is_dir && !inside(dest_root, dst)) {
        return Err(format!("destination escapes restore root: {}", dst.display()));
    }
    if is_dir
        && fs::symlink_metadata(dst)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(format!("destination is a symlink: {}", dst.display()));
    }
    let rw = walk_root.unwrap_or(dest_root);
    let target_check = if is_dir { dst } else { parent };
    if let Ok(rel) = target_check.strip_prefix(rw) {
        let mut cur = rw.to_path_buf();
        for comp in rel.components() {
            if let std::path::Component::Normal(part) = comp {
                cur.push(part);
                if fs::symlink_metadata(&cur)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    return Err(format!("destination parent is a symlink: {}", cur.display()));
                }
            }
        }
    }
    Ok(())
}

/// Generate conflict-avoiding `name (restored YYYY-MM-DD).ext` path.
pub fn both_name(path: &Path, when: f64) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let (stem, ext) = split_ext_like_python(&name);
    let tm = LocalTm::from_unix(when.floor() as i64);
    let tag = format!("{:04}-{:02}-{:02}", tm.year, tm.month, tm.day);
    let mut cand = parent.join(format!("{stem} (restored {tag}){ext}"));
    let mut i = 2u32;
    while fs::symlink_metadata(&cand).is_ok() {
        cand = parent.join(format!("{stem} (restored {tag} {i}){ext}"));
        i += 1;
    }
    cand
}

fn split_ext_like_python(name: &str) -> (&str, &str) {
    // Matches os.path.splitext + dotfile special-case in restore.py
    if let Some(dot) = name.rfind('.') {
        let stem = &name[..dot];
        if stem.is_empty() || stem.chars().all(|c| c == '.') {
            return (name, "");
        }
        return (stem, &name[dot..]);
    }
    (name, "")
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(x), Ok(y)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    let xm = x.mtime() as f64 + (x.mtime_nsec() as f64) * 1e-9;
    let ym = y.mtime() as f64 + (y.mtime_nsec() as f64) * 1e-9;
    x.len() == y.len() && (xm - ym).abs() < 2.0
}

fn walk_items(snap: &Path, items: &[String]) -> Result<Vec<(String, PathBuf, String)>, String> {
    let mut out = Vec::new();
    for item in items {
        let clean = check_item(item)?;
        let src = snap.join(&clean);
        let Ok(meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            out.push((clean, src, String::new()));
            continue;
        }
        out.push((clean.clone(), src.clone(), ".".to_string()));
        walk_dir_sorted(&clean, &src, &src, &mut out);
    }
    Ok(out)
}

fn walk_dir_sorted(
    item: &str,
    root_src: &Path,
    cur: &Path,
    out: &mut Vec<(String, PathBuf, String)>,
) {
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false) {
                dirs.push((name, p, true));
            } else {
                files.push((name, p));
            }
        } else if meta.is_dir() {
            dirs.push((name, p, false));
        } else {
            files.push((name, p));
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, p, is_link) in &dirs {
        if *is_link {
            let rel = p
                .strip_prefix(root_src)
                .map(|r| r.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((item.to_string(), p.clone(), rel));
        }
    }
    for (_, p) in &files {
        let rel = p
            .strip_prefix(root_src)
            .map(|r| r.to_string_lossy().to_string())
            .unwrap_or_default();
        out.push((item.to_string(), p.clone(), rel));
    }
    for (_, p, is_link) in &dirs {
        if !*is_link {
            let rel = p
                .strip_prefix(root_src)
                .map(|r| r.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((item.to_string(), p.clone(), rel));
            walk_dir_sorted(item, root_src, p, out);
        }
    }
}

/// Perform a real or dry-run restore matching `nfua_backup.restore.run`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    snap: &Path,
    items: &[String],
    to: Option<&Path>,
    conflict: &str,
    when_opt: Option<f64>,
    dry: bool,
    home_opt: Option<&Path>,
    save_to: Option<&Path>,
) -> Result<Map<String, Value>, String> {
    if !CONFLICTS.contains(&conflict) {
        return Err(format!("conflict must be one of {}", CONFLICTS.join(", ")));
    }
    if !dry {
        safety::require()?;
    }
    let when = when_opt.unwrap_or_else(now_unix);
    let h = home_opt
        .map(safety::realpath_lenient)
        .unwrap_or_else(settings::home);
    let to_real = to.map(safety::realpath_lenient);

    let mut new_cnt = 0u64;
    let mut replaced_cnt = 0u64;
    let mut both_cnt = 0u64;
    let mut skipped_cnt = 0u64;
    let mut same_cnt = 0u64;
    let mut failed_cnt = 0u64;
    let mut folders_cnt = 0u64;
    let mut bytes_cnt = 0u64;
    let mut errors: Vec<String> = Vec::new();
    let mut examples: Vec<Value> = Vec::new();
    let mut saved_to_used: Option<String> = None;

    let walked = walk_items(snap, items)?;
    for (item_clean, src, rel) in walked {
        let kind = item_clean.split('/').next().unwrap_or("home");
        let base = destination(&item_clean, to_real.as_deref(), Some(&h))?;
        let dst_raw = if rel.is_empty() || rel == "." {
            base
        } else {
            base.join(&rel)
        };
        let dst = safety::normalize_lexical(&dst_raw);
        if to_real.is_none() && own_file(&dst, &h) {
            continue;
        }

        let step: Result<(), String> = (|| {
            let (dest_root, walk_root) = if let Some(ref tr) = to_real {
                let subtree = tr.join(kind);
                let is_link = fs::symlink_metadata(&subtree)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_link || !inside(tr, &subtree) {
                    return Err(format!(
                        "destination subtree escapes target: {}",
                        subtree.display()
                    ));
                }
                let r = safety::realpath_lenient(&subtree);
                (r.clone(), r)
            } else if kind == "home" {
                (safety::realpath_lenient(&h), h.clone())
            } else {
                (PathBuf::from("/"), PathBuf::from("/"))
            };

            let src_meta = fs::symlink_metadata(&src).map_err(|e| e.to_string())?;
            let is_link = src_meta.file_type().is_symlink();
            let is_dir = src_meta.is_dir() && !is_link;
            check_dest_safety(&dest_root, &dst, is_dir, Some(&walk_root))?;

            if is_link {
                let link_target = fs::read_link(&src).map_err(|e| e.to_string())?;
                if link_target.as_os_str().as_bytes().contains(&0) {
                    return Err("invalid symlink target".to_string());
                }
                if to_real.is_some() || kind == "home" {
                    let parent_real =
                        safety::realpath_lenient(dst.parent().unwrap_or_else(|| Path::new("/")));
                    let resolved = parent_real.join(&link_target);
                    if !inside(&dest_root, &resolved) {
                        return Err(format!(
                            "symlink escapes restore destination: {} -> {}",
                            dst.display(),
                            link_target.display()
                        ));
                    }
                }
            }

            if is_dir {
                if !dry {
                    safety::check_write(&dst)?;
                    fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
                }
                folders_cnt += 1;
                return Ok(());
            }

            let parent = dst.parent().unwrap_or_else(|| Path::new("/"));
            if !dry {
                safety::check_write(&dst)?;
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }

            if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
                if same_file(&src, &dst) {
                    same_cnt += 1;
                    return Ok(());
                }
                if conflict == "skip" {
                    skipped_cnt += 1;
                    return Ok(());
                }
                if conflict == "keep_both" {
                    let target = both_name(&dst, when);
                    if examples.len() < 20 {
                        examples.push(json!({
                            "from": src.to_string_lossy(),
                            "to": target.to_string_lossy(),
                            "what": "keep_both",
                        }));
                    }
                    if !dry {
                        safety::check_write(&target)?;
                        atomic_copy(&src, &target).map_err(|e| e.to_string())?;
                    }
                    both_cnt += 1;
                } else {
                    if dst_meta.is_dir() && !dst_meta.file_type().is_symlink() {
                        skipped_cnt += 1;
                        if errors.len() < 50 {
                            errors.push(format!("a folder is in the way: {}", dst.display()));
                        }
                        return Ok(());
                    }
                    if !dry {
                        if let Some(sv) = save_to {
                            let rel_save = dst
                                .strip_prefix(&h)
                                .map(Path::to_path_buf)
                                .unwrap_or_else(|_| {
                                    PathBuf::from(dst.to_string_lossy().trim_start_matches('/'))
                                });
                            let keep = sv.join(rel_save);
                            safety::check_write(&keep)?;
                            if let Some(kp) = keep.parent() {
                                fs::create_dir_all(kp).map_err(|e| e.to_string())?;
                            }
                            atomic_copy(&dst, &keep).map_err(|e| e.to_string())?;
                            saved_to_used = Some(sv.to_string_lossy().to_string());
                        }
                        atomic_copy(&src, &dst).map_err(|e| e.to_string())?;
                    }
                    replaced_cnt += 1;
                }
            } else {
                if !dry {
                    atomic_copy(&src, &dst).map_err(|e| e.to_string())?;
                }
                new_cnt += 1;
            }
            if !is_link {
                bytes_cnt += src_meta.len();
            }
            Ok(())
        })();

        if let Err(e) = step {
            failed_cnt += 1;
            if errors.len() < 50 {
                errors.push(format!("{}: {e}", dst.display()));
            }
        }
    }

    let mut out = Map::new();
    out.insert("new".into(), json!(new_cnt));
    out.insert("replaced".into(), json!(replaced_cnt));
    out.insert("both".into(), json!(both_cnt));
    out.insert("skipped".into(), json!(skipped_cnt));
    out.insert("same".into(), json!(same_cnt));
    out.insert("failed".into(), json!(failed_cnt));
    out.insert("folders".into(), json!(folders_cnt));
    out.insert("bytes".into(), json!(bytes_cnt));
    out.insert("errors".into(), json!(errors));
    out.insert("examples".into(), json!(examples));
    if let Some(sv) = saved_to_used {
        out.insert("saved_to".into(), json!(sv));
    }
    Ok(out)
}

fn atomic_copy(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let base: String = dst
        .file_name()
        .map(|n| n.to_string_lossy().chars().take(40).collect())
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| "file".to_string());
    let mut seq = 0u32;
    let tmp = loop {
        let cand = parent.join(format!(
            ".{base}.{}.{seq}.nfua-restore",
            std::process::id()
        ));
        if fs::symlink_metadata(&cand).is_err() {
            break cand;
        }
        seq = seq.wrapping_add(1);
    };

    let src_meta = fs::symlink_metadata(src)?;
    let res: io::Result<()> = (|| {
        if src_meta.file_type().is_symlink() {
            let target = fs::read_link(src)?;
            unix_fs::symlink(&target, &tmp)?;
        } else {
            let mode = src_meta.permissions().mode() & 0o7777;
            let mut df = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&tmp)?;
            let mut sf = File::open(src)?;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = sf.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                df.write_all(&buf[..n])?;
            }
            df.flush()?;
            df.sync_all()?;
            drop(df);
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
            copy_times(&src_meta, &tmp);
        }
        fs::rename(&tmp, dst)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn copy_times(meta: &fs::Metadata, dst: &Path) {
    let Ok(cpath) = CString::new(dst.as_os_str().as_bytes()) else {
        return;
    };
    let times = [
        libc::timespec {
            tv_sec: meta.atime() as libc::time_t,
            tv_nsec: meta.atime_nsec() as libc::c_long,
        },
        libc::timespec {
            tv_sec: meta.mtime() as libc::time_t,
            tv_nsec: meta.mtime_nsec() as libc::c_long,
        },
    ];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0);
    }
}

/// List settings items present in a version (for "Restore settings").
pub fn settings_items(exists: &mut dyn FnMut(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for &p in SETTINGS_ITEMS {
        let rel = format!("home/{p}");
        if exists(&rel) {
            out.push(rel);
        }
    }
    for &(_, p, _) in SETTINGS_EXTRA {
        let rel = format!("home/{p}");
        if exists(&rel) {
            out.push(rel);
        }
    }
    out
}
