//! Archive jobs: list, extract, compress and test, with progress, pause, cancel and questions
//! back to the user (zip-bomb warning, name conflicts).
//!
//! The worker process runs these; [`protocol`] is its stdin/stdout language: one JSON job line
//! (an optional raw password line after it), NDJSON events out, JSON answers in.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use zeroize::Zeroizing;

use crate::budget::{self, Declared, Limits, Verdict};
use crate::codec::{self, EncodeOptions};
use crate::detect;
use crate::sink::{self, Conflict, Report, SafeTree, Special, SymlinkPolicy};
use crate::tar::{Kind, TarReader, TarWriter};
use crate::zip::{self, EntryMeta, ZipArchive, ZipWriter};
use crate::{sevenz, single, ArchiveFormat, Checked, Error, JobControl, Level, Progress, Result};

/// One member as a listing shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListEntry {
    pub name: String,
    pub size: u64,
    pub packed: u64,
    pub mtime: i64,
    pub is_dir: bool,
    pub is_link: bool,
    pub encrypted: bool,
}

/// What is in an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub format: ArchiveFormat,
    pub entries: Vec<ListEntry>,
    pub declared: Declared,
}

impl Listing {
    pub fn encrypted(&self) -> bool {
        self.entries.iter().any(|e| e.encrypted)
    }
}

fn format_of(archive: &Path) -> Result<ArchiveFormat> {
    detect::detect(archive)?.ok_or_else(|| Error::Unsupported("this is not an archive this app can open".into()))
}

/// Most members a listing holds (the same as the ZIP reader's own cap).
pub const MAX_LIST_ENTRIES: usize = 1_000_000;
/// Most name bytes a listing holds, all members together.
pub const MAX_LIST_NAME_BYTES: usize = 128 << 20;

/// Collects members up to the listing caps, so no archive can grow a listing without bound.
#[derive(Default)]
pub(crate) struct Collect {
    pub entries: Vec<ListEntry>,
    name_bytes: usize,
}

impl Collect {
    pub fn push(&mut self, e: ListEntry) -> Result<()> {
        self.name_bytes = self.name_bytes.saturating_add(e.name.len());
        if self.entries.len() >= MAX_LIST_ENTRIES || self.name_bytes > MAX_LIST_NAME_BYTES {
            return Err(Error::Refused(format!("The archive lists more than {MAX_LIST_ENTRIES} members or too many long names.")));
        }
        self.entries.push(e);
        Ok(())
    }
}

/// A tar member name as hardlinks refer to it.
fn link_key(name: &str) -> &str {
    let mut n = name;
    while let Some(rest) = n.strip_prefix("./") {
        n = rest;
    }
    n.trim_end_matches('/')
}

/// List an archive. Compressed tars are read once through; single files report one member of
/// unknown size.
pub fn list(archive: &Path, password: Option<&[u8]>) -> Result<Listing> {
    list_with(archive, password, &JobControl::new())
}

/// [`list`] that stops on `ctl`'s cancel.
pub fn list_with(archive: &Path, password: Option<&[u8]>, ctl: &JobControl) -> Result<Listing> {
    let format = format_of(archive)?;
    let packed = fs::metadata(archive)?.len();
    let mut out = Collect::default();
    let mut overlapping = false;
    // Hardlinks are written as copies: their bytes count toward the budget too.
    let mut link_bytes = 0u64;
    match format {
        ArchiveFormat::Zip => {
            let z = ZipArchive::open(archive)?;
            overlapping = z.overlapping();
            for e in z.entries() {
                out.push(ListEntry {
                    name: e.name.clone(),
                    size: e.size,
                    packed: e.packed,
                    mtime: e.mtime,
                    is_dir: e.is_dir,
                    is_link: e.is_symlink,
                    encrypted: e.encrypted,
                })?;
            }
        }
        f if f.is_tar() => {
            let inner: Box<dyn Read + Send> = match f.codec() {
                Some(c) => codec::decoder(c, Box::new(crate::open_regular(archive)?))?,
                None => Box::new(io::BufReader::new(crate::open_regular(archive)?)),
            };
            let mut r = TarReader::new(Checked { inner, ctl });
            let mut sizes: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
            while let Some(h) = r.next_entry()? {
                match &h.kind {
                    Kind::File => {
                        sizes.insert(link_key(&h.name).to_string(), h.size);
                    }
                    Kind::Hardlink(t) => {
                        let n = sizes.get(link_key(t)).copied().unwrap_or(0);
                        link_bytes = link_bytes.checked_add(n).ok_or_else(|| Error::Damaged("sizes overflow".into()))?;
                    }
                    _ => {}
                }
                out.push(ListEntry {
                    is_dir: h.kind == Kind::Dir,
                    is_link: matches!(h.kind, Kind::Symlink(_) | Kind::Hardlink(_)),
                    name: h.name,
                    size: h.size,
                    packed: 0,
                    mtime: h.mtime,
                    encrypted: false,
                })?;
            }
        }
        ArchiveFormat::SevenZ | ArchiveFormat::Rar => {
            for e in sevenz::list(archive, password, ctl)? {
                out.push(ListEntry {
                    name: e.name,
                    size: e.size,
                    packed: e.packed,
                    mtime: e.mtime,
                    is_dir: e.is_dir,
                    is_link: e.is_symlink,
                    encrypted: e.encrypted,
                })?;
            }
        }
        f => {
            // Check the stream starts sound, so a broken file fails before anything is written.
            let c = f.codec().ok_or_else(|| Error::Unsupported("unknown format".into()))?;
            let mut dec = codec::decoder(c, Box::new(crate::open_regular(archive)?))?;
            let mut probe = vec![0u8; 64 * 1024];
            dec.read(&mut probe).map_err(|e| Error::Damaged(e.to_string()))?;
            out.push(ListEntry { name: single::member_name(archive), packed, ..Default::default() })?;
        }
    }
    let entries = out.entries;
    let declared = Declared {
        total: declared_total(entries.iter().map(|e| e.size), link_bytes)?,
        largest: entries.iter().map(|e| e.size).max().unwrap_or(0),
        entries: entries.len() as u64,
        packed,
        overlapping,
    };
    Ok(Listing { format, entries, declared })
}

/// Sum of declared sizes; an overflow can only come from a lying archive.
fn declared_total(mut sizes: impl Iterator<Item = u64>, extra: u64) -> Result<u64> {
    sizes.try_fold(extra, u64::checked_add).ok_or_else(|| Error::Damaged("the declared sizes overflow".into()))
}

/// Which archive file a question is about: an answer only counts for this very file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArchiveId {
    pub dev: u64,
    pub ino: u64,
    pub mtime: i64,
    pub size: u64,
}

impl ArchiveId {
    pub fn of(meta: &fs::Metadata) -> Self {
        Self { dev: meta.dev(), ino: meta.ino(), mtime: meta.mtime(), size: meta.size() }
    }

    pub fn of_path(p: &Path) -> Result<Self> {
        Ok(Self::of(&fs::metadata(p)?))
    }
}

/// A question the job needs answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// Over the zip-bomb limits: extract anyway?
    Budget { report: budget::Report, id: ArchiveId },
    /// A top-level name already exists in the destination.
    Conflict { name: String, both_files: bool },
    /// A stream without declared size passed the limits (bytes written, compressed bytes read).
    Ratio { written: u64, consumed: u64, id: ArchiveId },
}

/// The user's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Continue,
    Abort,
    Resolve(Conflict),
}

/// Extract an archive.
#[derive(Debug)]
pub struct ExtractJob {
    pub archive: PathBuf,
    pub dest: PathBuf,
    pub password: Option<Zeroizing<Vec<u8>>>,
    pub symlinks: SymlinkPolicy,
    pub threads: usize,
    pub limits: Limits,
}

/// What an extraction did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    /// Top-level names now in the destination.
    pub names: Vec<String>,
    pub report: Report,
}

/// Extract into a private stage, then publish into the destination. Every failure, cancel or
/// "abort" leaves the destination as it was.
pub fn extract(job: &ExtractJob, ctl: &JobControl, ask: &mut dyn FnMut(Ask) -> Answer) -> Result<Extracted> {
    let dest_fd = sink::open_root(&job.dest)?;
    let (stage, stage_fd) = sink::create_stage(dest_fd.as_raw_fd())?;
    let staged = stage_fd.try_clone().map_err(Error::from).and_then(|fd| extract_into(&job.archive, fd, job, ctl, ask));
    let res = staged.and_then(|report| {
        let names = sink::publish(dest_fd.as_raw_fd(), &stage, &stage_fd, ctl, &mut |name, both| {
            match ask(Ask::Conflict { name: name.to_string(), both_files: both }) {
                Answer::Resolve(c) => c,
                Answer::Continue => Conflict::KeepBoth,
                Answer::Abort => Conflict::Abort,
            }
        })?;
        Ok(Extracted { names, report })
    });
    if res.is_err() {
        let _ = sink::remove_private_dir(dest_fd.as_raw_fd(), &stage, &stage_fd);
    }
    match res {
        Err(_) if ctl.is_cancelled() => Err(Error::Cancelled),
        r => r,
    }
}

/// Extract `archive` into the private directory `stage` (a descriptor; nothing is reached by
/// its name). The worker process runs only this part: publishing is the caller's.
pub fn extract_into(
    archive: &Path,
    stage: OwnedFd,
    job: &ExtractJob,
    ctl: &JobControl,
    ask: &mut dyn FnMut(Ask) -> Answer,
) -> Result<Report> {
    let id = ArchiveId::of_path(archive)?;
    let pw = job.password.as_ref().map(|p| p.as_slice());
    let listing = list_with(archive, pw, ctl)?;
    let free = budget::free_space_fd(stage.as_raw_fd());
    match budget::preflight(listing.declared, &job.limits, free) {
        Verdict::Ok => {}
        Verdict::Impossible { need, free } => {
            return Err(Error::Refused(format!(
                "Not enough free space: {} needed, {} free.",
                budget::human(need),
                budget::human(free)
            )));
        }
        Verdict::NeedsConfirm(report) => {
            if ask(Ask::Budget { report, id }) != Answer::Continue {
                return Err(Error::Cancelled);
            }
        }
    }
    // Single files: the size is unknown; the free space bounds them and the ratio watch asks.
    let approved = if listing.format.is_single() { free.unwrap_or(u64::MAX) } else { listing.declared.total };
    ctl.set_total(listing.declared.total);
    let mut tree = SafeTree::from_fd(stage, job.symlinks);
    tree.set_total_cap(approved.saturating_add(1 << 20));
    match listing.format {
        ArchiveFormat::Zip => extract_zip(archive, pw, job.threads.max(1), &mut tree, ctl)?,
        f if f.is_tar() => extract_tar(archive, f, &mut tree, ctl)?,
        ArchiveFormat::SevenZ | ArchiveFormat::Rar => {
            let entries = sevenz::list(archive, pw, ctl)?;
            sevenz::extract(archive, &entries, pw, &mut tree, ctl)?;
        }
        f => {
            let c = f.codec().ok_or_else(|| Error::Unsupported("unknown format".into()))?;
            single::extract(archive, c, &mut tree, &job.limits, id, ctl, ask)?;
        }
    }
    let report = tree.finish(ctl)?;
    // The answers were about this file: refuse if it was swapped while it was read.
    if ArchiveId::of_path(archive)? != id {
        return Err(Error::Refused("The archive changed while it was being extracted.".into()));
    }
    ctl.checkpoint()?;
    Ok(report)
}

/// Read a (compressed) stream to its very end so the codec checks its trailer and checksum.
fn drain_to_end(r: &mut dyn Read, ctl: &JobControl) -> Result<()> {
    let mut r = Checked { inner: r, ctl };
    io::copy(&mut r, &mut io::sink()).map_err(|e| match Error::from(e) {
        Error::Cancelled => Error::Cancelled,
        Error::Io(e) => Error::Damaged(e.to_string()),
        e => e,
    })?;
    Ok(())
}

fn tar_source(archive: &Path, f: ArchiveFormat) -> Result<Box<dyn Read + Send>> {
    Ok(match f.codec() {
        Some(c) => codec::decoder(c, Box::new(crate::open_regular(archive)?))?,
        None => Box::new(io::BufReader::with_capacity(1 << 20, crate::open_regular(archive)?)),
    })
}

fn extract_tar(archive: &Path, f: ArchiveFormat, tree: &mut SafeTree, ctl: &JobControl) -> Result<()> {
    let mut r = TarReader::new(Checked { inner: tar_source(archive, f)?, ctl });
    while let Some(h) = r.next_entry()? {
        ctl.checkpoint()?;
        match h.kind {
            Kind::File => {
                let size = h.size;
                tree.write_file(&h.name, &mut r.data(), Some(size), Some(h.mode), h.mtime, ctl)?;
            }
            Kind::Dir => tree.mkdir(&h.name, Some(h.mode), h.mtime)?,
            Kind::Symlink(t) => tree.symlink(&h.name, &t, h.mtime),
            Kind::Hardlink(t) => tree.hardlink(&h.name, &t),
            Kind::Special(s) => tree.special(&h.name, s),
            Kind::Other => tree.special(&h.name, Special::Other),
        }
    }
    drain_to_end(&mut r.into_inner().inner, ctl)
}

/// ZIP members are decompressed on `threads` threads at once (each reads the archive with
/// positioned reads); the tree creates and commits files on this thread, strictly in archive
/// order, so duplicate names always end with the later member whichever thread finished first.
fn extract_zip(archive: &Path, pw: Option<&[u8]>, threads: usize, tree: &mut SafeTree, ctl: &JobControl) -> Result<()> {
    let z = ZipArchive::open(archive)?;
    let entries = z.entries().to_vec();
    for e in entries.iter().filter(|e| e.is_dir) {
        tree.mkdir(&e.name, e.mode, e.mtime)?;
    }
    // Symlink members: their data is the target.
    for (i, e) in entries.iter().enumerate().filter(|(_, e)| e.is_symlink) {
        let mut t = String::new();
        z.reader(i, pw)?.take(4096).read_to_string(&mut t).map_err(|_| Error::Damaged(e.name.clone()))?;
        tree.symlink(&e.name, &t, e.mtime);
    }
    let files: Vec<usize> = (0..entries.len()).filter(|&i| !entries[i].is_dir && !entries[i].is_symlink).collect();
    type Done = (usize, String, sink::PartFile, Result<()>);
    let (job_tx, job_rx) = mpsc::sync_channel::<(usize, String, sink::PartFile)>(threads * 2);
    let job_rx = std::sync::Mutex::new(job_rx);
    let (done_tx, done_rx) = mpsc::channel::<Done>();
    // The first failure stops the other workers without touching the user's cancel flag.
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| -> Result<()> {
        for _ in 0..threads {
            let (job_rx, done_tx, z, stop) = (&job_rx, done_tx.clone(), &z, &stop);
            s.spawn(move || loop {
                let next = job_rx.lock().ok().and_then(|rx| rx.recv().ok());
                let Some((i, rel, mut pf)) = next else { break };
                let r = (|| -> Result<()> {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(Error::Cancelled);
                    }
                    let mut src = Progress { inner: z.reader(i, pw)?, ctl };
                    io::copy(&mut src, &mut pf).map_err(|e| match e.kind() {
                        _ if crate::is_cancel(&e) || ctl.is_cancelled() => Error::Cancelled,
                        io::ErrorKind::InvalidData => Error::Damaged(format!("{rel}: {e}")),
                        _ => Error::Io(e),
                    })?;
                    Ok(())
                })();
                if done_tx.send((i, rel, pf, r)).is_err() {
                    break;
                }
            });
        }
        drop(done_tx);
        let mut first_err: Option<Error> = None;
        // Sent but not committed yet, in archive order; finished ones wait in `ready`.
        let mut order: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
        let mut ready: BTreeMap<usize, Done> = BTreeMap::new();
        let finish = |tree: &mut SafeTree, (i, rel, pf, r): Done, err: &mut Option<Error>| {
            let e = &entries[i];
            let r = r.and_then(|()| tree.commit_file(&rel, pf, Some(e.size), e.mode, e.mtime).map(|_| ()));
            if let Err(x) = r {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                // Keep the first real error, not the "stopped" of the workers after it.
                if err.is_none() || matches!(err, Some(Error::Cancelled)) && !matches!(x, Error::Cancelled) {
                    *err = Some(x);
                }
            }
        };
        let mut pending = files.iter();
        loop {
            while first_err.is_none() && order.len() < threads * 2 {
                let Some(&i) = pending.next() else { break };
                if let Err(e) = ctl.checkpoint() {
                    first_err = Some(e);
                    break;
                }
                match tree.begin_file(&entries[i].name, Some(entries[i].size)) {
                    Ok(Some((rel, pf))) => {
                        ctl.set_current(&rel);
                        if job_tx.send((i, rel, pf)).is_err() {
                            break;
                        }
                        order.push_back(i);
                    }
                    Ok(None) => {}
                    Err(e) => first_err = Some(e),
                }
            }
            if order.is_empty() {
                break;
            }
            match done_rx.recv() {
                Ok(d) => {
                    ready.insert(d.0, d);
                    while let Some(d) = order.front().and_then(|i| ready.remove(i)) {
                        order.pop_front();
                        finish(tree, d, &mut first_err);
                    }
                }
                Err(_) => break,
            }
        }
        drop(job_tx);
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    })
}

/// Check every member without writing anything.
pub fn test(archive: &Path, password: Option<&[u8]>, ctl: &JobControl) -> Result<u64> {
    let format = format_of(archive)?;
    match format {
        ArchiveFormat::Zip => {
            let z = ZipArchive::open(archive)?;
            let mut n = 0;
            for (i, e) in z.entries().iter().enumerate() {
                if e.is_dir {
                    continue;
                }
                ctl.set_current(&e.name);
                let mut r = Progress { inner: z.reader(i, password)?, ctl };
                n += io::copy(&mut r, &mut io::sink()).map_err(|e| match Error::from(e) {
                    Error::Cancelled => Error::Cancelled,
                    e => Error::Damaged(e.to_string()),
                })?;
            }
            Ok(n)
        }
        f if f.is_tar() => {
            // Every header and every data block, then the codec's own trailer.
            let mut r = TarReader::new(Progress { inner: tar_source(archive, f)?, ctl });
            let mut n = 0u64;
            while let Some(h) = r.next_entry()? {
                ctl.set_current(&h.name);
                n = n.saturating_add(h.size);
            }
            drain_to_end(&mut r.into_inner().inner, ctl)?;
            Ok(n)
        }
        ArchiveFormat::SevenZ | ArchiveFormat::Rar => sevenz::test(archive, password, ctl).map(|()| 0),
        f => single::test(archive, f.codec().ok_or_else(|| Error::Unsupported("unknown format".into()))?, ctl),
    }
}

// ---------------------------------------------------------------------------
// Compress
// ---------------------------------------------------------------------------

/// Create an archive.
#[derive(Debug)]
pub struct CompressJob {
    pub sources: Vec<PathBuf>,
    /// Wanted output path; a taken name becomes `name (2).ext`.
    pub output: PathBuf,
    pub format: ArchiveFormat,
    pub level: Level,
    pub threads: usize,
    pub password: Option<Zeroizing<Vec<u8>>>,
    pub encrypt_names: bool,
    pub store_symlinks: bool,
    pub one_file_system: bool,
}

/// One item to pack.
#[derive(Debug, Clone)]
struct Item {
    path: PathBuf,
    name: String,
    kind: ItemKind,
    size: u64,
    mode: u32,
    mtime: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ItemKind {
    File,
    Dir,
    Symlink(String),
}

/// Walk the sources without following symlinks, skipping special files, other file systems
/// (when asked) and the output itself.
fn walk(job: &CompressJob, avoid: Option<(u64, u64)>) -> Result<Vec<Item>> {
    let mut out = Vec::new();
    for src in &job.sources {
        let meta = fs::symlink_metadata(src)?;
        let dev = meta.dev();
        let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| Error::Refused("a source has no name".into()))?;
        let mut stack = vec![(src.clone(), name)];
        while let Some((path, name)) = stack.pop() {
            let m = fs::symlink_metadata(&path)?;
            if avoid == Some((m.dev(), m.ino())) {
                continue;
            }
            let ft = m.file_type();
            let base = Item { path: path.clone(), name: name.clone(), kind: ItemKind::File, size: 0, mode: m.mode() & 0o777, mtime: m.mtime() };
            if ft.is_symlink() {
                if job.store_symlinks {
                    let t = fs::read_link(&path)?.to_string_lossy().into_owned();
                    out.push(Item { kind: ItemKind::Symlink(t), ..base });
                }
            } else if ft.is_dir() {
                if job.one_file_system && m.dev() != dev {
                    continue;
                }
                out.push(Item { kind: ItemKind::Dir, ..base });
                let mut kids: Vec<_> = fs::read_dir(&path)?.flatten().collect();
                kids.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
                for k in kids {
                    let kn = k.file_name().to_string_lossy().into_owned();
                    stack.push((k.path(), format!("{name}/{kn}")));
                }
            } else if ft.is_file() {
                out.push(Item { size: m.len(), ..base });
            }
        }
    }
    Ok(out)
}

/// Prefix of the private work directory a compress job writes in, next to the output.
pub const WORK_PREFIX: &str = ".nfua-compress-";

/// Move the finished `work/archive.part` to the wanted name in `dir_fd`, or `name (2).ext` when
/// that is taken. Never replaces anything.
pub fn publish_archive(work_fd: &OwnedFd, dir_fd: &OwnedFd, output: &Path) -> Result<PathBuf> {
    use std::ffi::CString;
    let dir = output.parent().unwrap_or(Path::new("."));
    let wanted = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let full_ext = [".tar.gz", ".tar.zst", ".tar.xz", ".tar.bz2"].iter().find(|e| wanted.ends_with(*e));
    let from = CString::new(sevenz::WORK_OUT).map_err(|_| Error::Refused("bad name".into()))?;
    for n in 1..10_000u32 {
        let name = match (n, full_ext) {
            (1, _) => wanted.clone(),
            (n, Some(ext)) => format!("{} ({n}){ext}", &wanted[..wanted.len() - ext.len()]),
            (n, None) => sink::numbered(&wanted, n),
        };
        let to = CString::new(name.as_bytes()).map_err(|_| Error::Refused("bad name".into()))?;
        // SAFETY: valid descriptors and C strings.
        let r = unsafe { libc::renameat2(work_fd.as_raw_fd(), from.as_ptr(), dir_fd.as_raw_fd(), to.as_ptr(), libc::RENAME_NOREPLACE) };
        if r == 0 {
            return Ok(dir.join(name));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
    }
    Err(Error::Refused("no free name for the archive".into()))
}

/// Pack the sources. Returns the archive's final path.
pub fn compress(job: &CompressJob, ctl: &JobControl) -> Result<PathBuf> {
    let dir = job.output.parent().unwrap_or(Path::new("."));
    let dir_fd = sink::open_root(dir)?;
    let (work, work_fd) = sink::create_private_dir(dir_fd.as_raw_fd(), WORK_PREFIX)?;
    let res = compress_into(job, &dir.join(&work), &work_fd, ctl).and_then(|()| {
        ctl.checkpoint()?;
        publish_archive(&work_fd, &dir_fd, &job.output)
    });
    let _ = sink::remove_private_dir(dir_fd.as_raw_fd(), &work, &work_fd);
    res.map_err(|e| if ctl.is_cancelled() { Error::Cancelled } else { e })
}

/// Pack the sources into `work/archive.part`. `work` is a private directory (`work_fd` its
/// descriptor) that nothing else writes to; the worker process runs only this part.
pub fn compress_into(job: &CompressJob, work: &Path, work_fd: &OwnedFd, ctl: &JobControl) -> Result<()> {
    if !job.format.can_write() {
        return Err(Error::Unsupported(format!("{} archives cannot be created", job.format.extension())));
    }
    if job.password.is_some() && !job.format.can_encrypt() {
        return Err(Error::Unsupported("only ZIP (AES-256) and 7z archives take a password".into()));
    }
    let wm = File::from(work_fd.try_clone()?).metadata()?;
    // The work directory may sit inside a source folder: never pack it.
    let items = walk(job, Some((wm.dev(), wm.ino())))?;
    ctl.set_total(items.iter().map(|i| i.size).fold(0u64, u64::saturating_add));
    let threads = job.threads.max(1);
    let opts = EncodeOptions { level: job.level, threads };
    if job.format == ArchiveFormat::SevenZ {
        let base = job.sources.first().and_then(|s| s.parent()).unwrap_or(Path::new("/"));
        if job.sources.iter().any(|s| s.parent() != Some(base)) {
            return Err(Error::Refused("7z: pick items from one folder".into()));
        }
        let names: Vec<String> = job.sources.iter().filter_map(|s| s.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
        sevenz::create(work, base, &names, job.level.sevenz(), threads, job.password.as_ref().map(|p| p.as_slice()), job.encrypt_names, ctl)?;
        return Ok(());
    }
    let out = std::ffi::CString::new(sevenz::WORK_OUT).map_err(|_| Error::Refused("bad name".into()))?;
    // SAFETY: valid descriptor and C string.
    let fd = unsafe {
        libc::openat(
            work_fd.as_raw_fd(),
            out.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: a fresh descriptor nobody else owns.
    let mut file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    match job.format {
        ArchiveFormat::Zip => compress_zip(&items, &mut file, job, threads, ctl)?,
        f if f.is_tar() => {
            let sink: Box<dyn Write + Send + '_> = Box::new(io::BufWriter::with_capacity(1 << 20, &mut file));
            match f.codec() {
                Some(c) => {
                    let enc = codec::encoder(c, sink, opts)?;
                    let mut w = TarWriter::new(enc);
                    write_tar(&mut w, &items, ctl)?;
                    w.finish()?.finish()?;
                }
                None => {
                    let mut w = TarWriter::new(sink);
                    write_tar(&mut w, &items, ctl)?;
                    w.finish()?.flush()?;
                }
            }
        }
        f => {
            let c = f.codec().ok_or_else(|| Error::Unsupported("unknown format".into()))?;
            let src = items.iter().find(|i| i.kind == ItemKind::File).ok_or_else(|| Error::Refused("pick one file".into()))?;
            if items.len() != 1 {
                return Err(Error::Refused("a single compressed file holds exactly one file".into()));
            }
            single::compress(&src.path, &mut file, c, opts, ctl)?;
        }
    }
    file.sync_all()?;
    Ok(())
}

fn write_tar<W: Write>(w: &mut TarWriter<W>, items: &[Item], ctl: &JobControl) -> Result<()> {
    for it in items {
        ctl.checkpoint()?;
        ctl.set_current(&it.name);
        match &it.kind {
            ItemKind::Dir => w.append_dir(&it.name, it.mode, it.mtime)?,
            ItemKind::Symlink(t) => w.append_symlink(&it.name, t, it.mtime)?,
            ItemKind::File => {
                let mut f = Progress { inner: crate::open_regular(&it.path)?, ctl };
                w.append_file(&it.name, it.mode, it.mtime, it.size, &mut f)?;
            }
        }
    }
    Ok(())
}

/// Files up to this size are compressed on worker threads; larger ones stream.
const SMALL_FILE: u64 = 8 << 20;

fn compress_zip(items: &[Item], file: &mut File, job: &CompressJob, threads: usize, ctl: &JobControl) -> Result<()> {
    let level = job.level.deflate();
    let pw = job.password.as_ref().map(|p| p.as_slice());
    let mut w = ZipWriter::new(io::BufWriter::with_capacity(1 << 20, file.try_clone()?));
    let meta = |it: &Item| EntryMeta { mode: it.mode, mtime: it.mtime };
    // Small files: compressed on a pool, written in order.
    let (tx, rx) = mpsc::sync_channel::<(usize, &Item)>(threads * 2);
    let rx = std::sync::Mutex::new(rx);
    let (dtx, drx) = mpsc::channel::<(usize, Result<zip::PreparedEntry>)>();
    std::thread::scope(|s| -> Result<()> {
        for _ in 0..threads {
            let (rx, dtx) = (&rx, dtx.clone());
            s.spawn(move || loop {
                let next = rx.lock().ok().and_then(|r| r.recv().ok());
                let Some((i, it)) = next else { break };
                let r = crate::open_regular(&it.path).map_err(Error::from).and_then(|f| {
                    let mut p = Progress { inner: f, ctl };
                    zip::prepare(&mut p, level, pw)
                });
                if dtx.send((i, r)).is_err() {
                    break;
                }
            });
        }
        drop(dtx);
        let mut ready: BTreeMap<usize, Result<zip::PreparedEntry>> = BTreeMap::new();
        let mut next_write = 0usize;
        let mut sent = 0usize;
        let small = |it: &Item| it.kind == ItemKind::File && it.size <= SMALL_FILE;
        let result = (|| -> Result<()> {
            while next_write < items.len() {
                ctl.checkpoint()?;
                // Keep the pool busy with the small files ahead.
                while sent < items.len() && sent < next_write + threads * 4 {
                    if small(&items[sent]) && tx.send((sent, &items[sent])).is_err() {
                        break;
                    }
                    sent += 1;
                }
                let it = &items[next_write];
                ctl.set_current(&it.name);
                match &it.kind {
                    ItemKind::Dir => w.add_dir(&it.name, meta(it))?,
                    ItemKind::Symlink(t) => match pw {
                        Some(p) => w.add_symlink_encrypted(&it.name, t, meta(it), p)?,
                        None => w.add_symlink(&it.name, t, meta(it))?,
                    },
                    ItemKind::File if small(it) => {
                        let entry = loop {
                            if let Some(r) = ready.remove(&next_write) {
                                break r?;
                            }
                            let (i, r) = drx.recv().map_err(|_| Error::Cancelled)?;
                            ready.insert(i, r);
                        };
                        w.add_prepared(&it.name, meta(it), entry)?;
                    }
                    ItemKind::File => {
                        let mut f = Progress { inner: crate::open_regular(&it.path)?, ctl };
                        w.add_stream(&it.name, meta(it), &mut f, level, pw)?;
                    }
                }
                next_write += 1;
            }
            Ok(())
        })();
        drop(tx);
        if result.is_err() {
            ctl.cancel();
        }
        result
    })?;
    let mut out = w.finish()?;
    out.flush()?;
    let mut f = out.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    f.flush()?;
    let _ = f.stream_position();
    Ok(())
}

// ---------------------------------------------------------------------------
// Worker protocol
// ---------------------------------------------------------------------------

pub mod protocol {
    //! `nfua-arcworker` speaks JSON lines: the job, then (when `"password": true`) one raw line
    //! with the password; events go out as NDJSON, answers come back as JSON lines.
    //!
    //! The worker never writes outside one private directory its caller made and handed over as
    //! an inherited descriptor (`stage_fd` for extract, `work_fd` for compress); the caller
    //! publishes the result. Input is read without any buffer the worker does not own, so the
    //! password exists only in one locked, wiped buffer.

    use std::io::{self, Read, Write};
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    use std::path::PathBuf;

    use serde_json::{json, Value};
    use zeroize::Zeroizing;

    use super::{Answer, ArchiveId, Ask, CompressJob, ExtractJob};
    use crate::budget::Limits;
    use crate::sink::{Conflict, SymlinkPolicy};
    use crate::{ArchiveFormat, Error, Level};

    /// Longest job or answer line accepted.
    pub const MAX_LINE: usize = 64 * 1024;
    /// Longest password accepted.
    pub const MAX_PASSWORD: usize = 1024;

    /// A parsed job.
    #[derive(Debug)]
    pub enum Job {
        /// Extract into the private stage directory at descriptor `stage_fd` (`job.dest` unused).
        Extract { job: ExtractJob, stage_fd: RawFd },
        /// Pack into `work/archive.part`; `work_fd` is the private work directory.
        Compress { job: CompressJob, work: PathBuf, work_fd: RawFd },
        Test { archive: PathBuf, password: Option<Zeroizing<Vec<u8>>> },
        List { archive: PathBuf, password: Option<Zeroizing<Vec<u8>>> },
    }

    impl Job {
        /// Paths the worker may read (for the sandbox); the only writable place is the
        /// directory of [`Job::write_fd`].
        pub fn read_paths(&self) -> Vec<PathBuf> {
            match self {
                Job::Extract { job, .. } => vec![job.archive.clone()],
                Job::Compress { job, .. } => job.sources.clone(),
                Job::Test { archive, .. } | Job::List { archive, .. } => vec![archive.clone()],
            }
        }

        pub fn write_fd(&self) -> Option<RawFd> {
            match self {
                Job::Extract { stage_fd, .. } => Some(*stage_fd),
                Job::Compress { work_fd, .. } => Some(*work_fd),
                _ => None,
            }
        }

        pub fn password(&self) -> Option<&[u8]> {
            match self {
                Job::Extract { job, .. } => job.password.as_deref().map(Vec::as_slice),
                Job::Compress { job, .. } => job.password.as_deref().map(Vec::as_slice),
                Job::Test { password, .. } | Job::List { password, .. } => password.as_deref().map(Vec::as_slice),
            }
        }
    }

    /// Pages kept out of swap while a secret lives in them; unlocked on drop. Drop it only after
    /// the secret itself has been wiped.
    #[derive(Debug)]
    pub struct LockedPages {
        ptr: usize,
        len: usize,
    }

    impl LockedPages {
        /// Lock `len` bytes at `ptr`; `None` when the kernel refuses (no memlock allowance).
        pub fn lock(ptr: *const u8, len: usize) -> Option<Self> {
            // SAFETY: the caller's live allocation of at least `len` bytes.
            (len > 0 && unsafe { libc::mlock(ptr.cast(), len) } == 0).then_some(Self { ptr: ptr as usize, len })
        }
    }

    impl Drop for LockedPages {
        fn drop(&mut self) {
            // SAFETY: unlocks exactly what `lock` locked.
            unsafe { libc::munlock(self.ptr as *const libc::c_void, self.len) };
        }
    }

    /// Read one `\n`-terminated line byte by byte (nothing is read past it), at most `max`
    /// bytes; `Ok(false)` at the end of input.
    pub fn read_line_raw(input: &mut dyn Read, out: &mut Vec<u8>, max: usize) -> io::Result<bool> {
        let mut b = [0u8; 1];
        loop {
            match input.read(&mut b) {
                Ok(0) => return Ok(!out.is_empty()),
                Ok(_) if b[0] == b'\n' => return Ok(true),
                Ok(_) => {
                    if out.len() >= max {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
                    }
                    out.push(b[0]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn path(v: &Value, k: &str) -> Result<PathBuf, String> {
        v.get(k).and_then(Value::as_str).filter(|s| s.starts_with('/')).map(PathBuf::from).ok_or_else(|| format!("missing absolute path {k}"))
    }

    /// An inherited descriptor number that is an open directory.
    fn dir_fd(v: &Value, k: &str) -> Result<RawFd, String> {
        let fd = v.get(k).and_then(Value::as_i64).filter(|&n| (3..1024).contains(&n)).ok_or_else(|| format!("missing {k}"))? as RawFd;
        // SAFETY: zeroed stat is a valid out-buffer; fstat only looks at the descriptor.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(format!("{k} is not an open directory"));
        }
        Ok(fd)
    }

    /// Take over an inherited descriptor [`read_job`] checked.
    pub fn own_fd(fd: RawFd) -> OwnedFd {
        // SAFETY: inherited for this job only and checked to be open; owned from here on.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Read the job line (and the password line) from `input`. The password goes straight into
    /// one preallocated buffer, locked in memory when the kernel allows (`LockedPages`).
    pub fn read_job(input: &mut dyn Read, limits: Limits) -> Result<(Job, Option<LockedPages>), String> {
        let mut line = Vec::new();
        read_line_raw(input, &mut line, MAX_LINE).map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_slice(&line).map_err(|e| format!("bad job: {e}"))?;
        let mut lock = None;
        let password = if v.get("password").and_then(Value::as_bool) == Some(true) {
            let mut raw = Zeroizing::new(Vec::with_capacity(MAX_PASSWORD + 1));
            lock = LockedPages::lock(raw.as_ptr(), raw.capacity());
            read_line_raw(input, &mut raw, MAX_PASSWORD).map_err(|e| e.to_string())?;
            while raw.last() == Some(&b'\r') {
                raw.pop();
            }
            if raw.is_empty() {
                return Err("empty password".into());
            }
            Some(raw)
        } else {
            None
        };
        let threads = v.get("threads").and_then(Value::as_u64).unwrap_or(0) as usize;
        let threads = if threads == 0 { crate::default_threads() } else { threads };
        let job = match v.get("op").and_then(Value::as_str) {
            Some("extract") => Job::Extract {
                job: ExtractJob {
                    archive: path(&v, "archive")?,
                    dest: PathBuf::new(),
                    password,
                    // Links are only made when explicitly asked, and then only strict ones.
                    symlinks: if v.get("symlinks").and_then(Value::as_str) == Some("safe") { SymlinkPolicy::SafeRelative } else { SymlinkPolicy::Skip },
                    threads,
                    limits,
                },
                stage_fd: dir_fd(&v, "stage_fd")?,
            },
            Some("compress") => Job::Compress {
                job: CompressJob {
                    sources: v
                        .get("sources")
                        .and_then(Value::as_array)
                        .ok_or("missing sources")?
                        .iter()
                        .map(|s| s.as_str().filter(|s| s.starts_with('/')).map(PathBuf::from).ok_or("bad source"))
                        .collect::<Result<_, _>>()?,
                    output: path(&v, "output")?,
                    format: v.get("format").and_then(Value::as_str).and_then(ArchiveFormat::from_key).ok_or("bad format")?,
                    level: v.get("level").and_then(Value::as_str).and_then(Level::from_key).unwrap_or_default(),
                    threads,
                    password,
                    encrypt_names: v.get("encrypt_names").and_then(Value::as_bool).unwrap_or(false),
                    store_symlinks: v.get("store_symlinks").and_then(Value::as_bool).unwrap_or(true),
                    one_file_system: v.get("one_file_system").and_then(Value::as_bool).unwrap_or(true),
                },
                work: path(&v, "work")?,
                work_fd: dir_fd(&v, "work_fd")?,
            },
            Some("test") => Job::Test { archive: path(&v, "archive")?, password },
            Some("list") => Job::List { archive: path(&v, "archive")?, password },
            _ => return Err("unknown op".into()),
        };
        Ok((job, lock))
    }

    /// Write one event line.
    pub fn emit(out: &mut dyn Write, ev: Value) {
        let _ = writeln!(out, "{ev}");
        let _ = out.flush();
    }

    pub fn progress(done: u64, total: u64, file: &str, bps: u64) -> Value {
        json!({"ev": "progress", "done": done, "total": total, "file": file, "bps": bps})
    }

    fn id_json(id: &ArchiveId) -> Value {
        json!({"dev": id.dev, "ino": id.ino, "mtime": id.mtime, "size": id.size})
    }

    /// The bytes an answer to `a` has to name to count (what the question showed).
    fn asked_bytes(a: &Ask) -> Option<(ArchiveId, u64)> {
        match a {
            Ask::Budget { report, id } => Some((*id, report.declared.total)),
            Ask::Ratio { written, id, .. } => Some((*id, *written)),
            Ask::Conflict { .. } => None,
        }
    }

    pub fn ask_event(a: &Ask) -> Value {
        match a {
            Ask::Budget { report, id } => json!({
                "ev": "ask", "kind": "budget", "text": report.summary(),
                "total": report.declared.total, "packed": report.declared.packed, "entries": report.declared.entries,
                "id": id_json(id), "bytes": report.declared.total,
            }),
            Ask::Conflict { name, both_files } => json!({"ev": "ask", "kind": "conflict", "name": name, "replaceable": both_files}),
            Ask::Ratio { written, consumed, id } => json!({
                "ev": "ask", "kind": "ratio", "written": written, "consumed": consumed,
                "text": crate::budget::ratio_summary(*written, *consumed),
                "id": id_json(id), "bytes": written,
            }),
        }
    }

    /// The answer a caller sends: "continue" to a budget or ratio question repeats the archive
    /// and the bytes it was shown, so it can never approve a different file or amount.
    pub fn answer_line(ev: &Value, answer: &str) -> Value {
        let mut a = json!({ "answer": answer });
        if answer == "continue" {
            a["id"] = ev.get("id").cloned().unwrap_or(Value::Null);
            a["bytes"] = ev.get("bytes").cloned().unwrap_or(Value::Null);
        }
        a
    }

    /// Parse an answer line to `asked`; anything unreadable, or a "continue" bound to another
    /// archive or amount, is "abort".
    pub fn parse_answer(line: &str, asked: &Ask) -> Answer {
        let v: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
        match v.get("answer").and_then(Value::as_str) {
            Some("continue") => match asked_bytes(asked) {
                Some((id, bytes)) if v.get("id") == Some(&id_json(&id)) && v.get("bytes").and_then(Value::as_u64) == Some(bytes) => Answer::Continue,
                Some(_) => Answer::Abort,
                None => Answer::Continue,
            },
            Some("skip") => Answer::Resolve(Conflict::Skip),
            Some("keep_both") => Answer::Resolve(Conflict::KeepBoth),
            Some("replace") => Answer::Resolve(Conflict::Replace),
            _ => Answer::Abort,
        }
    }

    pub fn error_event(e: &Error) -> Value {
        let kind = match e {
            Error::Io(_) => "io",
            Error::Damaged(_) => "damaged",
            Error::Unsupported(_) => "unsupported",
            Error::WrongPassword => "wrong_password",
            Error::Cancelled => "cancelled",
            Error::Refused(_) => "refused",
        };
        json!({"ev": "error", "kind": kind, "message": e.to_string()})
    }

    /// Wait for the answer to `a` on `input` (which may fail with a cancel to stop waiting).
    pub fn read_answer(input: &mut dyn Read, a: &Ask) -> Answer {
        let mut line = Vec::new();
        match read_line_raw(input, &mut line, MAX_LINE) {
            Ok(true) => parse_answer(&String::from_utf8_lossy(&line), a),
            _ => Answer::Abort,
        }
    }

    /// Read a job from a byte slice (tests).
    pub fn read_job_from(bytes: &[u8]) -> Result<Job, String> {
        read_job(&mut io::Cursor::new(bytes), Limits::default()).map(|(j, _)| j)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!("nfua-arc-job-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tree_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                let rel = p.strip_prefix(dir).unwrap().display().to_string();
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    out.push((rel + "/", Vec::new()));
                    stack.push(p);
                } else if ft.is_symlink() {
                    out.push((rel, fs::read_link(&p).unwrap().display().to_string().into_bytes()));
                } else {
                    out.push((rel, fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    fn sample_src(root: &Path) -> PathBuf {
        let src = root.join("Звіт_2026");
        fs::create_dir_all(src.join("вкладено/глибше")).unwrap();
        fs::write(src.join("їжак ґанок є.txt"), "привіт").unwrap();
        fs::write(src.join("вкладено/emoji 🎉.bin"), vec![7u8; 100_000]).unwrap();
        let mut x: u64 = 1;
        let big: Vec<u8> = (0..300_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        fs::write(src.join("вкладено/глибше/random.dat"), big).unwrap();
        fs::write(src.join("empty"), "").unwrap();
        std::os::unix::fs::symlink("їжак ґанок є.txt", src.join("link")).unwrap();
        src
    }

    fn job(src: &Path, out: &Path, format: ArchiveFormat) -> CompressJob {
        CompressJob {
            sources: vec![src.to_path_buf()],
            output: out.to_path_buf(),
            format,
            level: Level::Normal,
            threads: 4,
            password: None,
            encrypt_names: false,
            store_symlinks: true,
            one_file_system: true,
        }
    }

    fn ex(archive: &Path, dest: &Path) -> ExtractJob {
        ExtractJob {
            archive: archive.to_path_buf(),
            dest: dest.to_path_buf(),
            password: None,
            symlinks: SymlinkPolicy::SafeRelative,
            threads: 4,
            limits: Limits::default(),
        }
    }

    #[test]
    fn plain_tar_round_trip_and_conflicts() {
        let t = Tmp::new("tar");
        let src = sample_src(&t.0);
        let ctl = JobControl::new();
        let out = compress(&job(&src, &t.0.join("a.tar"), ArchiveFormat::Tar), &ctl).unwrap();
        assert_eq!(out, t.0.join("a.tar"));
        // The name is taken now: the next one gets a number.
        let out2 = compress(&job(&src, &t.0.join("a.tar"), ArchiveFormat::Tar), &ctl).unwrap();
        assert_eq!(out2, t.0.join("a (2).tar"));
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let r = extract(&ex(&out, &dest), &ctl, &mut |_| Answer::Abort).unwrap();
        assert_eq!(r.names, ["Звіт_2026"]);
        assert_eq!(tree_of(&dest.join("Звіт_2026")), tree_of(&src));
        // Again: the name exists; keep both.
        let r = extract(&ex(&out, &dest), &ctl, &mut |a| match a {
            Ask::Conflict { .. } => Answer::Resolve(Conflict::KeepBoth),
            _ => Answer::Abort,
        })
        .unwrap();
        assert_eq!(r.names, ["Звіт_2026 (2)"]);
        // Abort leaves the destination as it was, with no stage left.
        let before = tree_of(&dest);
        assert!(matches!(extract(&ex(&out, &dest), &ctl, &mut |_| Answer::Abort), Err(Error::Cancelled)));
        assert_eq!(tree_of(&dest), before);
        assert!(fs::read_dir(&t.0).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(WORK_PREFIX)));
    }

    #[test]
    fn zip_bomb_asks_instead_of_refusing() {
        let t = Tmp::new("bomb");
        let src = sample_src(&t.0);
        let ctl = JobControl::new();
        let arc = compress(&job(&src, &t.0.join("b.tar"), ArchiveFormat::Tar), &ctl).unwrap();
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        // Over the (lowered) limits: the user is asked, "abort" writes nothing.
        let mut j = ex(&arc, &dest);
        j.limits.max_total = 1000;
        let mut asked = None;
        let r = extract(&j, &ctl, &mut |a| {
            asked.get_or_insert(a);
            Answer::Abort
        });
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        let Some(Ask::Budget { report: rep, id }) = asked else { panic!("no budget question") };
        assert_eq!(id, ArchiveId::of_path(&arc).unwrap());
        assert!(rep.summary().contains("expands to"), "{}", rep.summary());
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "nothing written, no stage left");
        // "I understand" + Extract anyway.
        let r = extract(&j, &ctl, &mut |_| Answer::Continue).unwrap();
        assert_eq!(r.names, ["Звіт_2026"]);
        // A member lying about its size is damage, found before anything is written.
        let mut bytes = fs::read(&arc).unwrap();
        bytes.truncate(bytes.len() / 2);
        let cut = t.0.join("cut.tar");
        fs::write(&cut, &bytes).unwrap();
        let dest2 = t.0.join("dest2");
        fs::create_dir(&dest2).unwrap();
        assert!(matches!(extract(&ex(&cut, &dest2), &ctl, &mut |_| Answer::Continue), Err(Error::Damaged(_))));
        assert_eq!(fs::read_dir(&dest2).unwrap().count(), 0);
    }

    #[test]
    fn cancel_mid_extract_leaves_nothing() {
        let t = Tmp::new("cancel");
        let src = sample_src(&t.0);
        let ctl = JobControl::new();
        let arc = compress(&job(&src, &t.0.join("c.tar"), ArchiveFormat::Tar), &ctl).unwrap();
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let ctl2 = JobControl::new();
        let stop = std::thread::scope(|s| {
            let h = s.spawn(|| extract(&ex(&arc, &dest), &ctl2, &mut |_| Answer::Continue));
            while ctl2.done_bytes.load(std::sync::atomic::Ordering::Relaxed) == 0 && !h.is_finished() {
                std::thread::yield_now();
            }
            ctl2.cancel();
            h.join().unwrap()
        });
        if stop.is_err() {
            assert!(matches!(stop, Err(Error::Cancelled)), "{stop:?}");
            assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "stage and partial files removed");
        }
    }

    #[test]
    fn protocol_parses_jobs_and_answers() {
        let dir = std::env::temp_dir();
        let fd = File::open(&dir).unwrap();
        let n = fd.as_raw_fd();
        let job = format!("{{\"op\":\"compress\",\"sources\":[\"/a\"],\"output\":\"/b/x.zip\",\"work\":\"/b/w\",\"work_fd\":{n},\"format\":\"zip\",\"level\":\"maximum\",\"password\":true}}\nhunter2\n{{\"answer\":\"skip\"}}\n");
        let mut input = io::Cursor::new(job.as_bytes());
        let (j, _lock) = protocol::read_job(&mut input, Limits::default()).unwrap();
        let protocol::Job::Compress { job: c, work_fd, .. } = &j else { panic!() };
        assert_eq!((c.format, c.level, *work_fd), (ArchiveFormat::Zip, Level::Maximum, n));
        assert_eq!(j.password(), Some(&b"hunter2"[..]));
        // Nothing past the password line was read: the answer is still there.
        let ask = Ask::Conflict { name: "x".into(), both_files: true };
        assert_eq!(protocol::read_answer(&mut input, &ask), Answer::Resolve(Conflict::Skip));
        assert!(protocol::read_job_from(b"{\"op\":\"extract\",\"archive\":\"rel\",\"stage_fd\":3}\n").is_err(), "relative paths refused");
        assert!(protocol::read_job_from(b"{\"op\":\"extract\",\"archive\":\"/a\",\"stage_fd\":1}\n").is_err(), "stdio is no stage");
        assert!(protocol::read_job_from(b"{\"op\":\"extract\",\"archive\":\"/a\",\"dest\":\"/d\"}\n").is_err(), "no writable path by name");
        assert!(protocol::read_job_from(b"{\"op\":\"test\",\"archive\":\"/a\",\"password\":true}\n\n").is_err(), "empty password");
        let long = format!("{{\"op\":\"test\",\"archive\":\"/a\",\"password\":true}}\n{}\n", "p".repeat(protocol::MAX_PASSWORD + 1));
        assert!(protocol::read_job_from(long.as_bytes()).is_err(), "over-long password");
        assert_eq!(protocol::parse_answer("{\"answer\":\"replace\"}", &ask), Answer::Resolve(Conflict::Replace));
        assert_eq!(protocol::parse_answer("garbage", &ask), Answer::Abort);
        let ev = protocol::error_event(&Error::WrongPassword);
        assert_eq!(ev["kind"], "wrong_password");
        drop(fd);
    }

    #[test]
    fn approval_is_bound_to_the_archive_and_the_amount() {
        let id = ArchiveId { dev: 1, ino: 2, mtime: 3, size: 4 };
        let report = budget::Report { declared: Declared { total: 5000, ..Default::default() }, reasons: vec![] };
        let ask = Ask::Budget { report, id };
        let ev = protocol::ask_event(&ask);
        let ok = protocol::answer_line(&ev, "continue").to_string();
        assert_eq!(protocol::parse_answer(&ok, &ask), Answer::Continue);
        // The same answer for another file, or for another amount, approves nothing.
        let other = Ask::Budget { report: budget::Report { declared: Declared { total: 5000, ..Default::default() }, reasons: vec![] }, id: ArchiveId { ino: 9, ..id } };
        assert_eq!(protocol::parse_answer(&ok, &other), Answer::Abort);
        let more = Ask::Budget { report: budget::Report { declared: Declared { total: 9000, ..Default::default() }, reasons: vec![] }, id };
        assert_eq!(protocol::parse_answer(&ok, &more), Answer::Abort);
        assert_eq!(protocol::parse_answer("{\"answer\":\"continue\"}", &ask), Answer::Abort, "a bare continue");
        let ratio = Ask::Ratio { written: 64 << 20, consumed: 10, id };
        let ev = protocol::ask_event(&ratio);
        assert_eq!(protocol::parse_answer(&protocol::answer_line(&ev, "continue").to_string(), &ratio), Answer::Continue);
    }

    #[test]
    fn declared_sizes_that_overflow_are_damage() {
        assert!(matches!(declared_total([u64::MAX, 1].into_iter(), 0), Err(Error::Damaged(_))));
        assert!(matches!(declared_total([u64::MAX].into_iter(), 1), Err(Error::Damaged(_))));
        assert_eq!(declared_total([1, 2].into_iter(), 3).unwrap(), 6);
    }

    #[test]
    fn hostile_tar_metadata_fails_listing_without_growing_memory() {
        let t = Tmp::new("paxbomb");
        // A chain of PAX records far over the per-entry budget, compressed tiny.
        let mut raw = TarWriter::new(Vec::new());
        for i in 0..400 {
            raw.append_file(&format!("{}/{i}", "d".repeat(200)), 0o644, 0, 0, &mut &b""[..]).unwrap();
        }
        let mut tar = raw.finish().unwrap();
        let mut bomb = Vec::new();
        for _ in 0..64 {
            let rec = format!("{} comment={}\n", 65_000 + 16, "c".repeat(65_000 + 16 - 16 - 8 - 1));
            let mut h = [0u8; 512];
            h[..3].copy_from_slice(b"pax");
            for (at, v) in [(100, "0000644\0"), (108, "0000000\0"), (116, "0000000\0"), (136, "00000000000\0")] {
                h[at..at + v.len()].copy_from_slice(v.as_bytes());
            }
            let size = format!("{:011o}\0", rec.len());
            h[124..136].copy_from_slice(size.as_bytes());
            h[156] = b'x';
            h[148..156].copy_from_slice(b"        ");
            let sum: u32 = h.iter().map(|&b| b as u32).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            bomb.extend_from_slice(&h);
            bomb.extend_from_slice(rec.as_bytes());
            bomb.resize(bomb.len().div_ceil(512) * 512, 0);
        }
        bomb.append(&mut tar);
        let mut enc = codec::encoder(codec::Codec::Gzip, Box::new(Vec::new()), EncodeOptions { level: Level::Normal, threads: 1 }).unwrap();
        enc.write_all(&bomb).unwrap();
        let _ = enc.finish();
        let p = t.0.join("bomb.tar");
        fs::write(&p, &bomb).unwrap();
        assert!(matches!(list(&p, None), Err(Error::Damaged(_))), "refused while parsing");
    }

    #[test]
    fn tarball_hardlinks_fit_the_budget() {
        let t = Tmp::new("hardlinks");
        let data = vec![9u8; 3 << 20];
        let mut w = TarWriter::new(Vec::new());
        w.append_file("pkg/big.bin", 0o644, 0, data.len() as u64, &mut &data[..]).unwrap();
        w.append_hardlink("pkg/copy1.bin", "pkg/big.bin", 0).unwrap();
        w.append_hardlink("pkg/copy2.bin", "./pkg/big.bin", 0).unwrap();
        let arc = t.0.join("h.tar");
        fs::write(&arc, w.finish().unwrap()).unwrap();
        let l = list(&arc, None).unwrap();
        assert_eq!(l.declared.total, 3 * data.len() as u64, "hardlink copies are counted");
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let r = extract(&ex(&arc, &dest), &JobControl::new(), &mut |_| Answer::Abort).unwrap();
        assert_eq!(r.report.files, 3);
        assert_eq!(fs::read(dest.join("pkg/copy2.bin")).unwrap(), data);
    }

    #[test]
    fn single_file_bomb_asks_and_abort_writes_nothing() {
        let t = Tmp::new("zstbomb");
        let src = t.0.join("zeros.img");
        fs::write(&src, vec![0u8; 70 << 20]).unwrap();
        let ctl = JobControl::new();
        let Ok(arc) = compress(&job(&src, &t.0.join("zeros.img.zst"), ArchiveFormat::Zst), &ctl) else {
            return; // no zstd on this machine
        };
        assert!(fs::metadata(&arc).unwrap().len() < 1 << 20);
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let mut j = ex(&arc, &dest);
        j.limits.ratio_floor = 0;
        let mut asked = None;
        let r = extract(&j, &ctl, &mut |a| {
            asked.get_or_insert(a);
            Answer::Abort
        });
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        let Some(Ask::Ratio { written, consumed, id }) = asked else { panic!("no ratio question: {asked:?}") };
        assert!(written >= 64 << 20 && consumed > 0 && written / consumed > 200, "{written} {consumed}");
        assert_eq!(id, ArchiveId::of_path(&arc).unwrap());
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "nothing written, no stage left");
        // Over the total limit asks too; "continue" unpacks it all.
        let mut j = ex(&arc, &dest);
        j.limits.max_total = 1 << 20;
        let mut asks = 0;
        let r = extract(&j, &ctl, &mut |a| {
            assert!(matches!(a, Ask::Ratio { .. }), "{a:?}");
            asks += 1;
            Answer::Continue
        })
        .unwrap();
        assert_eq!((asks, r.names.as_slice()), (1, &["zeros.img".to_string()][..]));
        assert_eq!(fs::metadata(dest.join("zeros.img")).unwrap().len(), 70 << 20);
    }

    #[test]
    fn replace_then_abort_through_a_job_keeps_the_originals() {
        let t = Tmp::new("replace-abort");
        let src = t.0.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), "from the archive").unwrap();
        fs::write(src.join("b.txt"), "from the archive").unwrap();
        let ctl = JobControl::new();
        let mut c = job(&src.join("a.txt"), &t.0.join("x.tar"), ArchiveFormat::Tar);
        c.sources.push(src.join("b.txt"));
        let arc = compress(&c, &ctl).unwrap();
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("a.txt"), "original a").unwrap();
        fs::write(dest.join("b.txt"), "original b").unwrap();
        let r = extract(&ex(&arc, &dest), &ctl, &mut |a| match a {
            Ask::Conflict { name, .. } if name == "a.txt" => Answer::Resolve(Conflict::Replace),
            _ => Answer::Abort,
        });
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "original a");
        assert_eq!(fs::read_to_string(dest.join("b.txt")).unwrap(), "original b");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2, "no stage left");
    }

    #[test]
    fn zip_duplicates_end_with_the_later_member_whatever_finishes_first() {
        let t = Tmp::new("zipdup");
        let mut x: u64 = 7;
        let big: Vec<u8> = (0..(6 << 20))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let mut w = ZipWriter::new(io::Cursor::new(Vec::new()));
        let meta = EntryMeta { mode: 0o644, mtime: 0 };
        w.add_stream("dup", meta, &mut &big[..], 9, None).unwrap();
        w.add_stream("dup", meta, &mut &b"later"[..], 9, None).unwrap();
        let arc = t.0.join("d.zip");
        fs::write(&arc, w.finish().unwrap().into_inner()).unwrap();
        for i in 0..4 {
            let dest = t.0.join(format!("dest{i}"));
            fs::create_dir(&dest).unwrap();
            let mut j = ex(&arc, &dest);
            j.threads = 8;
            let mut j2 = j;
            j2.limits.max_total = u64::MAX;
            extract(&j2, &JobControl::new(), &mut |_| Answer::Continue).unwrap();
            assert_eq!(fs::read(dest.join("dup")).unwrap(), b"later");
        }
    }

    #[test]
    fn tar_test_checks_the_compressed_trailer() {
        let t = Tmp::new("trailer");
        let src = sample_src(&t.0);
        let ctl = JobControl::new();
        let arc = compress(&job(&src, &t.0.join("t.tar.gz"), ArchiveFormat::TarGz), &ctl).unwrap();
        assert!(test(&arc, None, &ctl).is_ok());
        let mut b = fs::read(&arc).unwrap();
        let n = b.len();
        b[n - 8] ^= 0xff; // the gzip CRC
        fs::write(&arc, &b).unwrap();
        assert!(list(&arc, None).is_ok(), "the listing stops at the tar end marker");
        assert!(matches!(test(&arc, None, &ctl), Err(Error::Damaged(_))), "but Test reads to the end");
    }

    #[test]
    fn extraction_writes_only_through_the_stage_descriptor() {
        let t = Tmp::new("stagefd");
        let src = sample_src(&t.0);
        let ctl = JobControl::new();
        let arc = compress(&job(&src, &t.0.join("s.tar"), ArchiveFormat::Tar), &ctl).unwrap();
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let dfd = sink::open_root(&dest).unwrap();
        let (stage, sfd) = sink::create_stage(dfd.as_raw_fd()).unwrap();
        // The stage's name now leads somewhere else: the job neither notices nor cares.
        fs::rename(dest.join(&stage), t.0.join("real-stage")).unwrap();
        fs::create_dir(dest.join(&stage)).unwrap();
        let rep = extract_into(&arc, sfd.try_clone().unwrap(), &ex(&arc, &dest), &ctl, &mut |_| Answer::Abort).unwrap();
        assert!(rep.files > 0);
        assert_eq!(tree_of(&t.0.join("real-stage/Звіт_2026")), tree_of(&src));
        assert_eq!(fs::read_dir(dest.join(&stage)).unwrap().count(), 0);
    }
}
