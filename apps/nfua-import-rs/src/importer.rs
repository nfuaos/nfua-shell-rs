//! Staged, SHA-256 deduplicated, read-back-verified importer matching `nfua_import/importer.py`.

use crate::devices::Device;
use crate::gioio::{self, GioError};
use crate::media::{Bundle, ScannedFile};
use crate::plan::{self, Group, Plan};
use crate::safety;
use crate::settings::{self, Settings, APP, DISPLAY_NAME};
use crate::sha256::{open_nofollow, sha256_file};
use crate::state::State;
use nfua_common_rs::i18n;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const STAGE: &str = ".nfua-import-partial";
static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ImportProgress {
    pub index: usize,
    pub items: usize,
    pub bytes: u64,
    pub bytes_total: u64,
    pub current: String,
    pub imported: usize,
    pub duplicates: usize,
    pub failed: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone)]
pub struct ImportErrorEntry {
    pub item: String,
    pub why: String,
}

#[derive(Debug, Clone, Default)]
pub struct ImportResult {
    pub done: bool,
    pub cancelled: bool,
    pub locked: bool,
    pub imported: usize,
    pub duplicates: usize,
    pub failed: usize,
    pub deleted: usize,
    pub kept_on_device: usize,
    pub files: usize,
    pub bytes: u64,
    pub folders: Vec<PathBuf>,
    pub errors: Vec<ImportErrorEntry>,
    pub device: String,
    pub items: usize,
    pub seconds: f64,
}

impl ImportResult {
    pub fn to_json(&self) -> Value {
        json!({
            "done": self.done,
            "cancelled": self.cancelled,
            "locked": self.locked,
            "imported": self.imported,
            "duplicates": self.duplicates,
            "failed": self.failed,
            "deleted": self.deleted,
            "kept_on_device": self.kept_on_device,
            "files": self.files,
            "bytes": self.bytes,
            "folders": self.folders.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "errors": self.errors.iter().map(|e| json!({"item": e.item, "why": e.why})).collect::<Vec<_>>(),
            "device": self.device,
            "items": self.items,
            "seconds": self.seconds,
        })
    }
}

pub fn low_io() -> bool {
    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
    if tid > 0 {
        // IOPRIO_CLASS_IDLE = 3, IOPRIO_WHO_PROCESS = 1, ioprio = (3 << 13)
        let rc = unsafe { libc::syscall(libc::SYS_ioprio_set, 1i32, tid as i32, 3i32 << 13) };
        if rc == 0 {
            return true;
        }
    }
    if let Some(tool) = gioio::find_in_path("ionice") {
        if tid > 0 {
            if let Ok(st) = Command::new(tool)
                .args(["-c", "3", "-p", &tid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
            {
                return st.success();
            }
        }
    }
    false
}

struct SizeIndex {
    roots: Vec<PathBuf>,
    by_size: Option<HashMap<u64, Vec<PathBuf>>>,
    hash_of: HashMap<PathBuf, Option<String>>,
}

impl SizeIndex {
    fn new(roots: Vec<PathBuf>) -> Self {
        let mut uniq = Vec::new();
        for r in roots {
            let rp = safety::resolve_realpath(&r);
            if !uniq.contains(&rp) {
                uniq.push(rp);
            }
        }
        Self {
            roots: uniq,
            by_size: None,
            hash_of: HashMap::new(),
        }
    }

    fn build(&mut self) {
        let mut map: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        for root in &self.roots {
            let mut stack = vec![root.clone()];
            while let Some(dir) = stack.pop() {
                let Ok(rd) = fs::read_dir(&dir) else {
                    continue;
                };
                for ent in rd.flatten() {
                    let name = ent.file_name().to_string_lossy().into_owned();
                    let p = ent.path();
                    let Ok(meta) = fs::symlink_metadata(&p) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    if meta.file_type().is_dir() {
                        if name != STAGE && !name.starts_with('.') {
                            stack.push(p);
                        }
                        continue;
                    }
                    if meta.file_type().is_file() && meta.len() > 0 {
                        map.entry(meta.len())
                            .or_default()
                            .push(safety::resolve_realpath(&p));
                    }
                }
            }
        }
        self.by_size = Some(map);
    }

    fn find(&mut self, size: u64, digest: &str, skip: &HashSet<PathBuf>) -> Option<PathBuf> {
        if self.by_size.is_none() {
            self.build();
        }
        let cands = self
            .by_size
            .as_ref()
            .and_then(|m| m.get(&size))
            .cloned()
            .unwrap_or_default();
        for p in cands {
            let rp = safety::resolve_realpath(&p);
            if skip.contains(&rp) {
                continue;
            }
            let h = self
                .hash_of
                .entry(p.clone())
                .or_insert_with(|| sha256_file(&p).ok());
            if h.as_deref() == Some(digest) {
                return Some(p);
            }
        }
        None
    }

    fn add(&mut self, path: &Path, size: u64, digest: &str) {
        let rp = safety::resolve_realpath(path);
        if let Some(ref mut map) = self.by_size {
            map.entry(size).or_default().push(rp.clone());
        }
        self.hash_of.insert(rp, Some(digest.to_string()));
    }
}

fn numbered(name: &str, n: usize) -> String {
    if n < 2 {
        return name.to_string();
    }
    if let Some((a, b)) = name.rsplit_once('.') {
        format!("{a} ({n}).{b}")
    } else {
        format!("{name} ({n})")
    }
}

#[allow(dead_code)]
pub fn free_names(folder: &Path, names: &[String]) -> Vec<String> {
    free_names_from(folder, names, 1).1
}

fn free_names_from(folder: &Path, names: &[String], start_n: usize) -> (usize, Vec<String>) {
    let mut n = start_n.max(1);
    while names
        .iter()
        .any(|x| fs::symlink_metadata(folder.join(numbered(x, n))).is_ok())
    {
        n += 1;
    }
    (n, names.iter().map(|x| numbered(x, n)).collect())
}

/// Atomically move `src` to `dst` without overwriting an existing destination.
fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let c_src = std::ffi::CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_dst = std::ffi::CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            c_src.as_ptr(),
            libc::AT_FDCWD,
            c_dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if matches!(
        err.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    ) {
        if fs::symlink_metadata(dst).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        match fs::hard_link(src, dst) {
            Ok(()) => {
                let _ = fs::remove_file(src);
                return Ok(());
            }
            Err(le) if le.kind() == io::ErrorKind::AlreadyExists => {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            Err(le)
                if matches!(
                    le.raw_os_error(),
                    Some(libc::EPERM | libc::EOPNOTSUPP | libc::EXDEV | libc::ENOSYS)
                ) =>
            {
                if fs::symlink_metadata(dst).is_ok() {
                    return Err(io::Error::from_raw_os_error(libc::EEXIST));
                }
                return fs::rename(src, dst);
            }
            Err(le) => return Err(le),
        }
    }
    Err(err)
}

fn create_private_stage_dir(folder: &Path) -> Result<PathBuf, CopyErr> {
    let pid = std::process::id();
    for _ in 0..128 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage = folder.join(format!("{STAGE}-{pid}-{seq}"));
        match fs::DirBuilder::new().mode(0o700).create(&stage) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&stage)
                    .map_err(|e| CopyErr::Io(e.to_string()))?;
                if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
                    return Err(CopyErr::Io("staging directory is not a real folder".into()));
                }
                if (meta.permissions().mode() & 0o777) != 0o700 {
                    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))
                        .map_err(|e| CopyErr::Io(e.to_string()))?;
                }
                return Ok(stage);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(CopyErr::Io(e.to_string())),
        }
    }
    Err(CopyErr::Io("could not create private staging directory".into()))
}

fn fsync_file(path: &Path) -> io::Result<()> {
    let f = open_nofollow(path)?;
    f.sync_all()
}

fn fsync_dir(path: &Path) -> io::Result<()> {
    let c_path = match std::ffi::CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = io::Error::last_os_error();
        if matches!(
            e.raw_os_error(),
            Some(libc::EINVAL | libc::EACCES | libc::EPERM | libc::EROFS)
        ) {
            return Ok(());
        }
        return Err(e);
    }
    let rc = unsafe { libc::fsync(fd) };
    let err = if rc != 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    unsafe {
        libc::close(fd);
    }
    if let Some(e) = err {
        if !matches!(
            e.raw_os_error(),
            Some(libc::EINVAL | libc::EBADF | libc::EROFS | libc::EOPNOTSUPP)
        ) {
            return Err(e);
        }
    }
    Ok(())
}

fn copy_timestamps(src_meta: &fs::Metadata, dst_fd: libc::c_int) {
    let times = [
        libc::timespec {
            tv_sec: src_meta.atime(),
            tv_nsec: src_meta.atime_nsec(),
        },
        libc::timespec {
            tv_sec: src_meta.mtime(),
            tv_nsec: src_meta.mtime_nsec(),
        },
    ];
    unsafe {
        libc::futimens(dst_fd, times.as_ptr());
    }
}

#[derive(Debug)]
enum CopyErr {
    Io(String),
    Gio(GioError),
    Refused(String),
    Cancelled,
}

fn copy_one(dev: &Device, f: &ScannedFile, dest: &Path) -> Result<(), CopyErr> {
    if dev.path.is_some() {
        if let Some(ref src_path) = f.path {
            let mut src = open_nofollow(src_path).map_err(|e| CopyErr::Io(e.to_string()))?;
            let meta = src.metadata().map_err(|e| CopyErr::Io(e.to_string()))?;
            if !meta.file_type().is_file() {
                return Err(CopyErr::Io("source is not a regular file".into()));
            }
            let mut dst = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(dest)
                .map_err(|e| CopyErr::Io(e.to_string()))?;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = src.read(&mut buf).map_err(|e| CopyErr::Io(e.to_string()))?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])
                    .map_err(|e| CopyErr::Io(e.to_string()))?;
            }
            dst.flush().map_err(|e| CopyErr::Io(e.to_string()))?;
            copy_timestamps(&meta, dst.as_raw_fd());
            dst.sync_all().map_err(|e| CopyErr::Io(e.to_string()))?;
            if let Some(parent) = dest.parent() {
                let _ = fsync_dir(parent);
            }
            return Ok(());
        }
    }
    gioio::copy(&f.uri, dest).map_err(CopyErr::Gio)?;
    fsync_file(dest).map_err(|e| CopyErr::Io(e.to_string()))?;
    if let Some(parent) = dest.parent() {
        let _ = fsync_dir(parent);
    }
    Ok(())
}

fn source_hash(dev: &Device, f: &ScannedFile) -> Result<String, String> {
    if dev.path.is_some() {
        if let Some(ref p) = f.path {
            return sha256_file(p).map_err(|e| e.to_string());
        }
    }
    gioio::sha256(&f.uri).map_err(|e| e.message)
}

fn same_local_file(a: &Path, b: &Path) -> bool {
    if safety::resolve_realpath(a) == safety::resolve_realpath(b) {
        return true;
    }
    if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
        return ma.dev() == mb.dev() && ma.ino() == mb.ino();
    }
    false
}

struct StagedItem<'a> {
    file: &'a ScannedFile,
    stage_path: PathBuf,
    digest: String,
    dup: Option<PathBuf>,
    final_path: Option<PathBuf>,
}

fn verify_before_delete(dev: &Device, staged: &[StagedItem<'_>]) -> Result<(bool, Option<String>), String> {
    for x in staged {
        let dest = x.final_path.as_ref().or(x.dup.as_ref());
        let Some(dest_path) = dest else {
            return Ok((false, Some("destination file verification failed".into())));
        };
        if dev.path.is_some() {
            if let Some(ref src_p) = x.file.path {
                if same_local_file(dest_path, src_p) {
                    return Ok((false, Some("destination is identical to source".into())));
                }
            }
        }
        fsync_file(dest_path).map_err(|e| e.to_string())?;
        if let Some(parent) = dest_path.parent() {
            fsync_dir(parent).map_err(|e| e.to_string())?;
        }
        let dh = sha256_file(dest_path).map_err(|e| e.to_string())?;
        if dh != x.digest {
            return Ok((false, Some("destination file verification failed".into())));
        }
        let sh = source_hash(dev, x.file)?;
        if sh != x.digest {
            return Ok((false, None));
        }
    }
    Ok((true, None))
}

fn remove_source(dev: &Device, f: &ScannedFile) -> Result<(), String> {
    if dev.path.is_some() {
        if let Some(ref p) = f.path {
            safety::check_write(p)?;
            fs::remove_file(p).map_err(|e| e.to_string())?;
            return Ok(());
        }
    }
    gioio::remove(&f.uri).map_err(|e| e.message)
}

pub fn run<F>(
    dev: &Device,
    plan: &Plan,
    s: &Settings,
    mut progress: Option<F>,
    cancel: Option<Arc<AtomicBool>>,
    st: Option<&mut State>,
    delete_override: Option<bool>,
) -> Result<ImportResult, String>
where
    F: FnMut(ImportProgress),
{
    safety::require()?;
    let mut owned_state;
    let st = match st {
        Some(existing) => existing,
        None => {
            owned_state = State::load();
            &mut owned_state
        }
    };
    let delete = delete_override.unwrap_or(s.delete_after);
    let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let t0 = Instant::now();
    low_io();

    let work: Vec<(&Group, &Bundle)> = plan
        .groups
        .iter()
        .flat_map(|g| g.bundles.iter().filter(|b| b.selected).map(move |b| (g, b)))
        .collect();
    let total_bytes: u64 = work.iter().map(|(_, b)| b.size).sum();

    let mut res = ImportResult {
        device: dev.id.clone(),
        items: work.len(),
        ..Default::default()
    };

    let mut sizes = SizeIndex::new(vec![plan.dest.photo.clone(), plan.dest.video.clone()]);
    let mut stages: HashMap<PathBuf, PathBuf> = HashMap::new();
    // Target folders this run created: removed again at the end if nothing landed in them
    // (every item a duplicate, or the import was cancelled / failed).
    let mut created: Vec<PathBuf> = Vec::new();
    let pid = std::process::id();

    let mut tell = |i: usize, current: &str, r: &ImportResult| {
        if let Some(ref mut cb) = progress {
            cb(ImportProgress {
                index: i,
                items: r.items,
                bytes: r.bytes,
                bytes_total: total_bytes,
                current: current.to_string(),
                imported: r.imported,
                duplicates: r.duplicates,
                failed: r.failed,
                deleted: r.deleted,
            });
        }
    };

    for (i, (g, b)) in work.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            res.cancelled = true;
            break;
        }
        tell(i, &b.main.name, &res);

        let tg = plan::targets(g, s, &plan.dest);
        let folder = plan::target_path_for_kind(&tg, &b.kind).clone();
        let mut staged: Vec<StagedItem<'_>> = Vec::new();

        let bundle_outcome: Result<(), CopyErr> = (|| {
            safety::check_write(&folder).map_err(CopyErr::Refused)?;
            if !folder.exists() && !created.contains(&folder) {
                created.push(folder.clone());
            }
            fs::create_dir_all(&folder).map_err(|e| CopyErr::Io(e.to_string()))?;
            let stage = if let Some(existing) = stages.get(&folder) {
                existing.clone()
            } else {
                let sdir = create_private_stage_dir(&folder)?;
                stages.insert(folder.clone(), sdir.clone());
                sdir
            };

            for (n, f) in b.files.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CopyErr::Cancelled);
                }
                let sp = stage.join(format!("{pid}-{n}-{}", f.name));
                staged.push(StagedItem {
                    file: f,
                    stage_path: sp.clone(),
                    digest: String::new(),
                    dup: None,
                    final_path: None,
                });
                copy_one(dev, f, &sp)?;
                let got = fs::metadata(&sp)
                    .map_err(|e| CopyErr::Io(e.to_string()))?
                    .len();
                if f.size > 0 && got != f.size {
                    return Err(CopyErr::Io(format!(
                        "copy of {} has {got} bytes, the device says {}",
                        f.name, f.size
                    )));
                }
                let digest = sha256_file(&sp).map_err(|e| CopyErr::Io(e.to_string()))?;
                let mut skip = HashSet::new();
                if dev.path.is_some() {
                    if let Some(ref src_p) = f.path {
                        skip.insert(safety::resolve_realpath(src_p));
                    }
                }
                let dup = st
                    .known(&digest, &skip)
                    .or_else(|| sizes.find(got, &digest, &skip));
                let last = staged.last_mut().unwrap();
                last.digest = digest;
                last.dup = dup;
                res.bytes += got;
                tell(i, &f.name, &res);
            }

            let fresh_indices: Vec<usize> = staged
                .iter()
                .enumerate()
                .filter(|(_, x)| x.dup.is_none())
                .map(|(idx, _)| idx)
                .collect();
            let fresh_names: Vec<String> = fresh_indices
                .iter()
                .map(|&idx| staged[idx].file.name.clone())
                .collect();
            if !fresh_indices.is_empty() {
                let mut next_n = 1usize;
                const MAX_RENAME_ATTEMPTS: usize = 10_000;
                let mut placed_ok = false;
                for _attempt in 0..MAX_RENAME_ATTEMPTS {
                    let (used_n, assigned) = free_names_from(&folder, &fresh_names, next_n);
                    let mut moved: Vec<(usize, PathBuf)> = Vec::new();
                    let mut collision = false;
                    for (idx, nm) in fresh_indices.iter().copied().zip(assigned) {
                        let final_p = folder.join(&nm);
                        match rename_noreplace(&staged[idx].stage_path, &final_p) {
                            Ok(()) => moved.push((idx, final_p)),
                            Err(e)
                                if e.kind() == io::ErrorKind::AlreadyExists
                                    || e.raw_os_error() == Some(libc::EEXIST) =>
                            {
                                collision = true;
                                break;
                            }
                            Err(e) => {
                                for (midx, mp) in moved.into_iter().rev() {
                                    let _ = rename_noreplace(&mp, &staged[midx].stage_path);
                                }
                                return Err(CopyErr::Io(e.to_string()));
                            }
                        }
                    }
                    if collision {
                        for (midx, mp) in moved.into_iter().rev() {
                            if let Err(re) = rename_noreplace(&mp, &staged[midx].stage_path) {
                                return Err(CopyErr::Io(format!(
                                    "rollback failed after collision: {re}"
                                )));
                            }
                        }
                        next_n = used_n.saturating_add(1);
                        continue;
                    }
                    for (idx, final_p) in moved {
                        let sz = fs::metadata(&final_p)
                            .map_err(|e| CopyErr::Io(e.to_string()))?
                            .len();
                        st.add_hash(&staged[idx].digest, &final_p, sz);
                        sizes.add(&final_p, sz, &staged[idx].digest);
                        staged[idx].final_path = Some(final_p);
                        res.files += 1;
                    }
                    placed_ok = true;
                    break;
                }
                if !placed_ok {
                    return Err(CopyErr::Io(
                        "could not find a free filename after retries".into(),
                    ));
                }
            }

            for x in &staged {
                if x.final_path.is_none() && x.dup.is_some() {
                    let _ = fs::remove_file(&x.stage_path);
                }
                st.mark(&dev.id, &dev.name, &dev.kind, &x.file.rel, x.file.size);
            }

            if !fresh_indices.is_empty() {
                let _ = fsync_dir(&folder);
                res.imported += 1;
                if !res.folders.contains(&folder) {
                    res.folders.push(folder.clone());
                }
            } else {
                res.duplicates += 1;
            }
            Ok(())
        })();

        match bundle_outcome {
            Ok(()) => {}
            Err(CopyErr::Cancelled) => {
                for x in &staged {
                    let _ = fs::remove_file(&x.stage_path);
                }
                res.cancelled = true;
                break;
            }
            Err(CopyErr::Refused(why)) => {
                for x in &staged {
                    let _ = fs::remove_file(&x.stage_path);
                }
                res.failed += 1;
                res.errors.push(ImportErrorEntry {
                    item: b.key.clone(),
                    why,
                });
                break;
            }
            Err(CopyErr::Gio(e)) => {
                for x in &staged {
                    let _ = fs::remove_file(&x.stage_path);
                }
                res.failed += 1;
                let locked = e.is_locked() && dev.kind == "iphone";
                res.errors.push(ImportErrorEntry {
                    item: b.key.clone(),
                    why: e.message,
                });
                if locked {
                    res.locked = true;
                    break;
                }
                continue;
            }
            Err(CopyErr::Io(why)) => {
                for x in &staged {
                    let _ = fs::remove_file(&x.stage_path);
                }
                res.failed += 1;
                res.errors.push(ImportErrorEntry {
                    item: b.key.clone(),
                    why,
                });
                continue;
            }
        }

        if delete {
            let ok = match verify_before_delete(dev, &staged) {
                Ok((true, _)) => true,
                Ok((false, why)) => {
                    if let Some(w) = why {
                        res.errors.push(ImportErrorEntry {
                            item: b.key.clone(),
                            why: format!("not deleted: {w}"),
                        });
                    }
                    false
                }
                Err(why) => {
                    res.errors.push(ImportErrorEntry {
                        item: b.key.clone(),
                        why: format!("not deleted: {why}"),
                    });
                    false
                }
            };
            if ok {
                let mut del_err = None;
                for x in &staged {
                    if let Err(e) = remove_source(dev, x.file) {
                        del_err = Some(e);
                        break;
                    }
                }
                if let Some(why) = del_err {
                    res.kept_on_device += 1;
                    res.errors.push(ImportErrorEntry {
                        item: b.key.clone(),
                        why: format!("not deleted: {why}"),
                    });
                } else {
                    res.deleted += 1;
                }
            } else {
                res.kept_on_device += 1;
            }
        }

        tell(i + 1, "", &res);
    }

    // Cleanup per-run staging dirs
    let prefix = format!("{pid}-");
    for (_, stage) in stages {
        if let Ok(rd) = fs::read_dir(&stage) {
            for ent in rd.flatten() {
                if ent.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = fs::remove_file(ent.path());
                }
            }
        }
        let _ = fs::remove_dir(&stage);
    }
    for folder in &created {
        // `remove_dir` only removes an empty folder: imported files always stay.
        let _ = fs::remove_dir(folder);
    }

    if res.imported > 0 || res.duplicates > 0 {
        st.finish(&dev.id, &dev.name, &dev.kind);
    }
    if let Err(why) = st.save() {
        res.errors.push(ImportErrorEntry {
            item: String::new(),
            why: format!("could not remember this import: {why}"),
        });
    }

    res.done = !res.cancelled && !res.locked && res.failed == 0;
    res.seconds = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;
    Ok(res)
}

pub fn result_text(res: &ImportResult) -> String {
    let mut parts = Vec::new();
    let n = res.imported;
    parts.push(format!("{n} item{} imported", if n == 1 { "" } else { "s" }));
    if res.duplicates > 0 {
        parts.push(format!("{} already on this PC", res.duplicates));
    }
    if res.deleted > 0 {
        parts.push(format!("{} deleted from the device", res.deleted));
    }
    if res.kept_on_device > 0 {
        parts.push(format!(
            "{} kept on the device (copy not verified)",
            res.kept_on_device
        ));
    }
    if res.failed > 0 {
        parts.push(format!("{} failed", res.failed));
    }
    parts.join(", ")
}

pub fn result_text_ui(res: &ImportResult) -> String {
    if i18n::current_locale() != "uk" {
        return result_text(res);
    }
    let mut parts = Vec::new();
    let n = res.imported;
    parts.push(format!(
        "імпортовано {}",
        plan::plural_uk(n, "елемент", "елементи", "елементів")
    ));
    if res.duplicates > 0 {
        parts.push(format!(
            "{} уже на цьому ПК",
            plan::fmt_num_u64(res.duplicates as u64)
        ));
    }
    if res.deleted > 0 {
        parts.push(format!(
            "{} видалено з пристрою",
            plan::fmt_num_u64(res.deleted as u64)
        ));
    }
    if res.kept_on_device > 0 {
        parts.push(format!(
            "{} залишено на пристрої (копію не перевірено)",
            plan::fmt_num_u64(res.kept_on_device as u64)
        ));
    }
    if res.failed > 0 {
        parts.push(format!(
            "{} не вдалося",
            plan::fmt_num_u64(res.failed as u64)
        ));
    }
    parts.join(", ")
}

pub fn notify_send(summary: &str, body: &str, urgent: bool) -> bool {
    let cmd = match std::env::var("NFUA_IMPORT_NOTIFY") {
        Ok(c) if !c.is_empty() => c,
        _ => {
            if safety::in_harness() {
                return false;
            }
            match gioio::find_in_path("notify-send") {
                Some(c) => c,
                None => return false,
            }
        }
    };
    Command::new(cmd)
        .args([
            "-a",
            i18n::tr(DISPLAY_NAME),
            "-i",
            APP,
            "-u",
            if urgent { "critical" } else { "normal" },
            summary,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn open_folder_external(folder: &Path) {
    let cmd = match std::env::var("NFUA_IMPORT_OPEN") {
        Ok(c) if !c.is_empty() => c,
        _ => {
            if safety::in_harness() {
                return;
            }
            "xdg-open".to_string()
        }
    };
    let mut c = Command::new(cmd);
    c.arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in std::env::vars() {
        if k.starts_with("NFUA_IMPORT_") {
            c.env_remove(&k);
        }
    }
    // Reap the opener in the background: a dropped `Child` is never waited for and would stay
    // a zombie for the life of the window.
    if let Ok(mut child) = c.spawn() {
        let _ = std::thread::Builder::new()
            .name("open-folder-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

pub fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[allow(dead_code)]
pub fn default_settings_ref() -> Settings {
    settings::load()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rename_noreplace_never_overwrites_and_private_stage_perms() {
        let root = std::env::temp_dir().join(format!(
            "nfua-import-sec-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let stage = create_private_stage_dir(&root).unwrap();
        let st_mode = fs::symlink_metadata(&stage).unwrap().permissions().mode() & 0o777;
        assert_eq!(st_mode, 0o700);

        let src = stage.join("a.jpg");
        let dst = root.join("IMG_1.jpg");
        fs::write(&src, b"NEW").unwrap();
        fs::write(&dst, b"EXISTING").unwrap();

        let err = rename_noreplace(&src, &dst).unwrap_err();
        assert!(
            err.kind() == io::ErrorKind::AlreadyExists || err.raw_os_error() == Some(libc::EEXIST)
        );
        assert_eq!(fs::read(&dst).unwrap(), b"EXISTING");

        let dst2 = root.join("IMG_1 (2).jpg");
        rename_noreplace(&src, &dst2).unwrap();
        assert_eq!(fs::read(&dst2).unwrap(), b"NEW");

        // verify_before_delete must refuse deleting a "card" file whose dup points to itself
        let mut dev = crate::devices::folder_device(&root);
        dev.kind = "card".into();
        let digest = sha256_file(&dst2).unwrap();
        let sf = ScannedFile {
            rel: "IMG_1 (2).jpg".into(),
            name: "IMG_1 (2).jpg".into(),
            size: 3,
            mtime: None,
            uri: format!("file://{}", dst2.display()),
            path: Some(dst2.clone()),
            time: None,
            time_src: None,
        };
        let staged = vec![StagedItem {
            file: &sf,
            stage_path: stage.join("unused"),
            digest,
            dup: Some(dst2.clone()),
            final_path: None,
        }];
        let (ok, why) = verify_before_delete(&dev, &staged).unwrap();
        assert!(!ok);
        assert_eq!(why.as_deref(), Some("destination is identical to source"));

        let _ = fs::remove_dir_all(&root);
    }
}
