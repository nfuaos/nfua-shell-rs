//! Explorer's side of archive jobs: hand compress / extract / test to the sandboxed
//! `nfua-arcworker` process and map its progress onto a [`FileJobHandle`], so the existing copy
//! progress dialog shows speed, ETA, Pause and Cancel.
//!
//! Nothing of an archive is parsed in Explorer's own process: the worker lists it, checks the
//! zip-bomb limits and asks; the question waits on the job handle until the progress dialog
//! (or the main loop) shows the red warning, and the answer names the very archive file and
//! amount it was about. The worker writes only into a private stage that Explorer then
//! publishes. Without the worker (only in unit tests) the same core code runs on a thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nfua_archive_core::budget::Limits;
use nfua_archive_core::client;
use nfua_archive_core::job::CompressJob;
use nfua_archive_core::sink::Conflict;
use nfua_archive_core::job::Listing;
use nfua_archive_core::{ArchiveFormat, JobControl, Level};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::archive_text::localize;
use crate::fs_ops::{ArchiveQuestion, ConflictAction, FileJobHandle};

/// What the Compress dialog (or a menu shortcut) chose.
#[derive(Debug, Clone)]
pub struct ArchiveOpts {
    pub format: ArchiveFormat,
    pub level: Level,
    /// 0 = automatic (the worker decides from the CPUs it may use).
    pub threads: usize,
    pub password: Option<Zeroizing<Vec<u8>>>,
    pub encrypt_names: bool,
    pub store_symlinks: bool,
    pub one_file_system: bool,
}

impl ArchiveOpts {
    pub fn quick(format: ArchiveFormat) -> Self {
        Self {
            format,
            level: Level::Normal,
            threads: 0,
            password: None,
            encrypt_names: false,
            store_symlinks: true,
            one_file_system: true,
        }
    }
}

/// `~/.config/nfua/archive.conf`.
pub fn limits() -> Limits {
    Limits::load(&nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config).join("nfua/archive.conf"))
}

/// The installed worker, else this program in worker mode (`--arcworker`). Unit tests (whose
/// harness cannot be a worker) run jobs in this process instead.
pub fn worker() -> Result<Option<client::Worker>, String> {
    let local = nfua_common_rs::paths::home_dir().join(".local/bin");
    match client::find_worker(&[local]) {
        Some(w) => Ok(Some(w)),
        None if cfg!(test) => Ok(None),
        None => client::Worker::this_program().map(Some).ok_or_else(|| localize("The archive worker cannot be started.")),
    }
}

/// The handle's pause / cancel flags, as the worker client reads them.
struct HandleCtl<'a>(&'a FileJobHandle);

impl client::Control for HandleCtl<'_> {
    fn paused(&self) -> bool {
        self.0.paused.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }
}

/// Errors are stored in the language the user reads.
fn record_error(h: &FileJobHandle, msg: String) {
    if let Ok(mut e) = h.errors.lock() {
        e.push(localize(&msg));
    }
}

/// Worker progress onto the handle.
fn show_progress(h: &FileJobHandle, ev: &Value) {
    if let Some((done, total, file, bps)) = client::progress_of(ev) {
        h.done_bytes.store(done, Ordering::Relaxed);
        if total > 0 {
            h.total_bytes.store(total, Ordering::Relaxed);
        }
        h.speed_bps.store(bps, Ordering::Relaxed);
        if let (false, Ok(mut c)) = (file.is_empty(), h.current_file.lock()) {
            *c = file;
        }
        h.scanning.store(false, Ordering::Relaxed);
    }
}

/// Put a zip-bomb / ratio question on the handle and wait for the user's answer (the progress
/// dialog or the main loop shows it). A cancel ends the wait with "no".
pub fn ask_on_handle(h: &FileJobHandle, ev: &Value) -> bool {
    let text = localize(ev.get("text").and_then(Value::as_str).unwrap_or("This archive is over the limits."));
    if let Ok(mut q) = h.archive_question.lock() {
        *q = Some(ArchiveQuestion { text, answer: None });
    }
    let answer = loop {
        if h.cancelled.load(Ordering::SeqCst) {
            break false;
        }
        if let Some(a) = h.archive_question.lock().ok().and_then(|q| q.as_ref().and_then(|q| q.answer)) {
            break a;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    if let Ok(mut q) = h.archive_question.lock() {
        *q = None;
    }
    answer
}

/// Compress `sources` into `output` (a taken name gets a number). Returns the archive's path.
pub fn compress(h: &FileJobHandle, sources: &[PathBuf], output: &Path, opts: &ArchiveOpts) -> Result<PathBuf, String> {
    let job = CompressJob {
        sources: sources.to_vec(),
        output: output.to_path_buf(),
        format: opts.format,
        level: opts.level,
        threads: opts.threads,
        password: opts.password.clone(),
        encrypt_names: opts.encrypt_names,
        store_symlinks: opts.store_symlinks,
        one_file_system: opts.one_file_system,
    };
    match worker()? {
        Some(w) => client::compress(&w, &job, &HandleCtl(h), &mut |ev| show_progress(h, ev)),
        None => in_process::compress(h, job),
    }
}

/// Folders `create_dir_all(dest)` would make, outermost first.
fn missing_dirs(dest: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = dest.ancestors().take_while(|p| !p.as_os_str().is_empty() && !p.exists()).map(Path::to_path_buf).collect();
    out.reverse();
    out
}

/// What an extraction left in the destination.
#[derive(Debug, Clone, Default)]
pub struct Extracted {
    /// Top-level names now in `dest`.
    pub names: Vec<String>,
    /// `dest` (or a folder above it) did not exist and was made for this job.
    pub made: Option<PathBuf>,
}

/// Extract `archive` into `dest` (created when missing, and removed again when the job fails
/// or is cancelled). Zip-bomb questions wait on the handle ([`ask_on_handle`]). Name clashes
/// follow `conflict` (keep both by default; Replace swaps files and undoes cleanly).
pub fn extract(h: &FileJobHandle, archive: &Path, dest: &Path, password: Option<&[u8]>, conflict: Option<ConflictAction>) -> Result<Extracted, String> {
    let made = missing_dirs(dest);
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let conflict = match conflict {
        Some(ConflictAction::Replace) => Conflict::Replace,
        Some(ConflictAction::Skip) => Conflict::Skip,
        Some(ConflictAction::KeepBoth) | None => Conflict::KeepBoth,
    };
    let res = match worker() {
        Ok(Some(w)) => client::Extract { exe: &w, archive, dest, password, threads: 0 }
            .run(&HandleCtl(h), &mut |ev| ask_on_handle(h, ev), conflict, &mut |ev| show_progress(h, ev))
            .map(|r| {
                note_report(h, &r.done);
                r.names
            }),
        Ok(None) => in_process::extract(h, archive, dest, password, conflict),
        Err(e) => Err(e),
    };
    match res {
        Ok(names) => Ok(Extracted { names, made: made.first().cloned() }),
        Err(e) => {
            // Never leave an empty folder made for a job that did not happen.
            for d in made.iter().rev() {
                let _ = std::fs::remove_dir(d);
            }
            Err(e)
        }
    }
}

/// Members the extraction did not write as asked go to the job's notes.
fn note_report(h: &FileJobHandle, done: &Value) {
    let n = |k: &str| done.get(k).and_then(Value::as_u64).unwrap_or(0);
    if n("mode_failed") > 0 {
        record_error(h, format!("{} file(s): permissions could not be set on this drive", n("mode_failed")));
    }
}

/// Check an archive without writing anything; `ctl` pauses and cancels.
pub fn test(archive: &Path, password: Option<&[u8]>, ctl: &JobControl) -> Result<u64, client::ListError> {
    match worker().map_err(client::ListError::Other)? {
        Some(w) => client::test(&w, archive, password, ctl, &mut |_| {}),
        None => nfua_archive_core::job::test(archive, password, ctl).map_err(list_error),
    }
    .map_err(localize_list_error)
}

/// List an archive in the sandboxed worker (never in this process outside unit tests).
pub fn list(archive: &Path, password: Option<&[u8]>, ctl: &JobControl) -> Result<Listing, client::ListError> {
    match worker().map_err(client::ListError::Other)? {
        Some(w) => client::list(&w, archive, password, ctl),
        None => nfua_archive_core::job::list_with(archive, password, ctl).map_err(list_error),
    }
    .map_err(localize_list_error)
}

fn localize_list_error(e: client::ListError) -> client::ListError {
    match e {
        client::ListError::Other(m) => client::ListError::Other(localize(&m)),
        e => e,
    }
}

fn list_error(e: nfua_archive_core::Error) -> client::ListError {
    match e {
        nfua_archive_core::Error::WrongPassword => client::ListError::WrongPassword,
        e => client::ListError::Other(e.to_string()),
    }
}

/// A listing or test running on its own thread, so the window keeps drawing.
pub struct Background<T> {
    pub ctl: Arc<JobControl>,
    rx: std::sync::mpsc::Receiver<T>,
}

impl<T: Send + 'static> Background<T> {
    pub fn start(f: impl FnOnce(&JobControl) -> T + Send + 'static) -> Self {
        let ctl = Arc::new(JobControl::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let c = Arc::clone(&ctl);
        std::thread::spawn(move || {
            let _ = tx.send(f(&c));
        });
        Self { ctl, rx }
    }

    /// The result once it is there.
    pub fn poll(&self) -> Option<Result<T, ()>> {
        match self.rx.try_recv() {
            Ok(v) => Some(Ok(v)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
        }
    }

    /// Cancel it and wait (bounded) for the worker to be gone.
    pub fn cancel_and_wait(self, limit: Duration) {
        self.ctl.cancel();
        let _ = self.rx.recv_timeout(limit);
    }
}

/// Record a job error on the handle (used by the job thread).
pub fn fail(h: &FileJobHandle, e: String) {
    record_error(h, e);
}

/// Unit tests only: the same jobs on a thread of this process, through the same core code.
mod in_process {
    use super::*;
    use nfua_archive_core::job::{self, Answer, Ask, ExtractJob};
    use nfua_archive_core::sink::SymlinkPolicy;
    use nfua_archive_core::JobControl;

    /// Mirror a [`JobControl`] onto the handle while `f` runs on this thread.
    fn with_bridge<T>(h: &FileJobHandle, f: impl FnOnce(&JobControl) -> T) -> T {
        let ctl = JobControl::new();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    ctl.set_paused(h.paused.load(Ordering::SeqCst));
                    if h.cancelled.load(Ordering::SeqCst) {
                        ctl.cancel();
                    }
                    h.done_bytes.store(ctl.done_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let r = f(&ctl);
            stop.store(true, Ordering::SeqCst);
            r
        })
    }

    pub fn compress(h: &FileJobHandle, mut job: CompressJob) -> Result<PathBuf, String> {
        if job.threads == 0 {
            job.threads = nfua_archive_core::default_threads();
        }
        with_bridge(h, |ctl| job::compress(&job, ctl)).map_err(|e| e.to_string())
    }

    pub fn extract(h: &FileJobHandle, archive: &Path, dest: &Path, password: Option<&[u8]>, conflict: Conflict) -> Result<Vec<String>, String> {
        let job = ExtractJob {
            archive: archive.to_path_buf(),
            dest: dest.to_path_buf(),
            password: password.map(|p| Zeroizing::new(p.to_vec())),
            symlinks: SymlinkPolicy::Skip,
            threads: nfua_archive_core::default_threads(),
            limits: limits(),
        };
        let mut ask = |a: Ask| match a {
            Ask::Budget { report, .. } => {
                let ev = serde_json::json!({ "text": report.summary() });
                if ask_on_handle(h, &ev) { Answer::Continue } else { Answer::Abort }
            }
            Ask::Ratio { written, consumed, .. } => {
                let ev = serde_json::json!({ "text": nfua_archive_core::budget::ratio_summary(written, consumed) });
                if ask_on_handle(h, &ev) { Answer::Continue } else { Answer::Abort }
            }
            Ask::Conflict { .. } => Answer::Resolve(conflict),
        };
        with_bridge(h, |ctl| job::extract(&job, ctl, &mut ask)).map(|r| r.names).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_ops::JobKind;

    #[test]
    fn questions_wait_on_the_handle_and_cancel_ends_them() {
        let h = Arc::new(FileJobHandle::new(JobKind::Extract, &[PathBuf::from("/a.zip")], Path::new("/d")));
        let ev = serde_json::json!({"text": "This archive expands to 20 GB"});
        let (h2, ev2) = (Arc::clone(&h), ev.clone());
        let t = std::thread::spawn(move || ask_on_handle(&h2, &ev2));
        while h.pending_question().is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(h.pending_question().as_deref(), Some("This archive expands to 20 GB"));
        h.answer_question(true);
        assert!(t.join().unwrap());
        assert!(h.pending_question().is_none(), "cleared once answered");
        // Cancel while waiting is a "no".
        let h2 = Arc::clone(&h);
        let t = std::thread::spawn(move || ask_on_handle(&h2, &ev));
        while h.pending_question().is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        h.cancelled.store(true, Ordering::SeqCst);
        assert!(!t.join().unwrap());
    }

    #[test]
    fn a_failed_extraction_leaves_no_folder_it_made() {
        let root = std::env::temp_dir().join(format!("nfua-explorer-arcjob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("bad.zip"), b"PK\x03\x04 not really").unwrap();
        let dest = root.join("new/deeper");
        let h = FileJobHandle::new(JobKind::Extract, &[root.join("bad.zip")], &dest);
        assert!(extract(&h, &root.join("bad.zip"), &dest, None, None).is_err());
        assert!(!root.join("new").exists(), "the folders made for it are gone");
        let _ = std::fs::remove_dir_all(&root);
    }
}
