//! Staged, SHA-256 deduplicated, read-back-verified importer matching `nfua_import/importer.py`.

use crate::devices::Device;
use crate::gioio::{self, GioError};
use crate::media::{Bundle, ScannedFile};
use crate::plan::{self, Group, Plan};
use crate::safety;
use crate::settings::{self, Settings, APP, DISPLAY_NAME};
use crate::sha256::{open_nofollow, sha256_file};
use crate::state::State;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const STAGE: &str = ".nfua-import-partial";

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

pub fn free_names(folder: &Path, names: &[String]) -> Vec<String> {
    let mut n = 1usize;
    while names
        .iter()
        .any(|x| fs::symlink_metadata(folder.join(numbered(x, n))).is_ok())
    {
        n += 1;
    }
    names.iter().map(|x| numbered(x, n)).collect()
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
            let mut dst = File::create(dest).map_err(|e| CopyErr::Io(e.to_string()))?;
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
        if dev.kind == "folder" {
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
    let mut stages: HashSet<PathBuf> = HashSet::new();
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
            let stage = folder.join(STAGE);
            fs::create_dir_all(&stage).map_err(|e| CopyErr::Io(e.to_string()))?;
            stages.insert(stage.clone());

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
                if dev.kind == "folder" {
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
            let assigned = free_names(&folder, &fresh_names);

            for (idx, nm) in fresh_indices.iter().copied().zip(assigned.into_iter()) {
                let final_p = folder.join(&nm);
                fs::rename(&staged[idx].stage_path, &final_p)
                    .map_err(|e| CopyErr::Io(e.to_string()))?;
                let sz = fs::metadata(&final_p)
                    .map_err(|e| CopyErr::Io(e.to_string()))?
                    .len();
                st.add_hash(&staged[idx].digest, &final_p, sz);
                sizes.add(&final_p, sz, &staged[idx].digest);
                staged[idx].final_path = Some(final_p);
                res.files += 1;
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

    // Cleanup staging dirs
    let prefix = format!("{pid}-");
    for stage in stages {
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
            DISPLAY_NAME,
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
