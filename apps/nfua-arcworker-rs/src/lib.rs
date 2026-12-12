//! `nfua-arcworker`: runs one archive job (extract, compress, test, list) for Explorer or the
//! NFUA Archive viewer, in its own process.
//!
//! - Confined with Landlock before it reads a single byte of the archive: the archive or the
//!   sources are readable, and the only writable place is the private stage or work folder its
//!   caller made and handed over as descriptor 3. It never publishes into the destination
//!   itself. Without Landlock it refuses to run, with no switch to run unconfined. `no_new_privs`,
//!   not dumpable, no core dumps, never runs as root.
//! - Its own process group and `PR_SET_PDEATHSIG`: `SIGSTOP` / `SIGCONT` to the group pause it
//!   and 7-Zip together, and neither outlives the caller.
//! - Places itself off the cores of a running game (and `nfua-sched` fences it by name).
//! - Speaks JSON lines (see `nfua_archive_core::job::protocol`), reading its input unbuffered
//!   so a password exists only in one locked, wiped buffer: progress every 200 ms, questions
//!   (zip-bomb warning, ratio) answered by the caller, one final `done` or `error`. `SIGTERM`
//!   cancels, also while a question waits.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_archive_core::budget::Limits;
use nfua_archive_core::client::{entry_json, LIST_CHUNK};
use nfua_archive_core::job::{self, protocol, Answer, Ask};
use nfua_archive_core::{place, sandbox, Error, JobControl};
use serde_json::json;

static TERM: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, Ordering::SeqCst);
}

fn limits_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("/nonexistent"));
    base.join("nfua").join("archive.conf")
}

fn harden() -> Result<(), String> {
    // SAFETY: plain libc calls on this process.
    unsafe {
        if libc::geteuid() == 0 {
            return Err("refusing to run archive jobs as root".into());
        }
        let core = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
        libc::setrlimit(libc::RLIMIT_CORE, &core);
        libc::prctl(libc::PR_SET_NAME, c"nfua-arcworker".as_ptr() as libc::c_ulong, 0, 0, 0);
        // No ptrace attach or core dump, password or not.
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        // Own group (a no-op when the caller already made one), and gone with the caller. The
        // parent is read before the death signal is armed: if it changed in between, the
        // caller died in that window and the signal will never come.
        libc::setpgid(0, 0);
        let parent = libc::getppid();
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0);
        if parent == 1 || libc::getppid() != parent {
            return Err("the caller is gone".into());
        }
        // No SA_RESTART: a blocked read returns EINTR and sees the flag.
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_term as *const () as usize;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
    Ok(())
}

/// Standard input read straight from descriptor 0, a byte at a time when asked: no buffer
/// outside the caller's, and a cancel (or `SIGTERM`) ends a wait.
struct RawStdin<'a> {
    ctl: &'a JobControl,
}

impl Read for RawStdin<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if TERM.load(Ordering::SeqCst) || self.ctl.is_cancelled() {
                return Err(nfua_archive_core::cancelled_io());
            }
            let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut p, 1, 100) };
            if r == 0 || r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `buf` is valid for `buf.len()` bytes.
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// How long a cancelled job gets to stop on its own after `SIGTERM` before the worker exits.
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Leave at once after a `SIGTERM` the job did not honour: the private folder is emptied, the
/// caller is told, and the process ends without unwinding the stuck job thread.
fn die_cancelled(out: &Out, private: Option<std::os::fd::RawFd>) -> ! {
    if let Some(fd) = private {
        // SAFETY: the descriptor stays open for the life of the process; borrowed here only.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        if let Ok(owned) = fd.try_clone_to_owned() {
            let _ = nfua_archive_core::sink::empty_dir(&owned);
        }
    }
    // Never wait on the lock: the stuck thread may hold it.
    if let Ok(mut o) = out.try_lock() {
        protocol::emit(&mut *o, protocol::error_event(&Error::Cancelled));
        let _ = o.flush();
    }
    // SAFETY: ends the process without running destructors of the other threads.
    unsafe { libc::_exit(1) }
}

/// Shared writer for events (the progress thread and the job both write).
type Out = Arc<Mutex<io::Stdout>>;

fn emit(out: &Out, v: serde_json::Value) {
    if let Ok(mut o) = out.lock() {
        protocol::emit(&mut *o, v);
    }
}

fn report_json(r: &nfua_archive_core::sink::Report) -> serde_json::Value {
    json!({
        "ev": "done", "files": r.files, "bytes": r.bytes,
        "rejected": r.rejected.len(), "skipped_special": r.skipped_special,
        "skipped_links": r.skipped_links, "skipped_hardlinks": r.skipped_hardlinks,
        "renamed": r.renamed.len(), "mode_failed": r.mode_failed.len(),
    })
}

/// The `sandbox` event once confined, or why the job may not run. Landlock is required: no
/// environment variable, flag or build of this program runs a job unconfined.
fn sandbox_verdict(st: io::Result<sandbox::Status>) -> Result<serde_json::Value, Error> {
    match st {
        Ok(sandbox::Status::Enforced(abi)) => Ok(json!({"ev": "sandbox", "landlock": abi})),
        Ok(sandbox::Status::Unavailable) => Err(Error::Refused("this kernel has no Landlock; archive jobs need it".into())),
        Err(e) => Err(Error::Refused(format!("sandbox: {e}"))),
    }
}

pub fn __nfua_applet_main() -> ExitCode {
    let out: Out = Arc::new(Mutex::new(io::stdout()));
    if let Err(e) = harden() {
        emit(&out, protocol::error_event(&Error::Refused(e)));
        return ExitCode::from(2);
    }
    let ctl = Arc::new(JobControl::new());
    let mut input = RawStdin { ctl: &ctl };
    // `_lock` is declared first so it is dropped last: the password is wiped, then unlocked.
    let (_lock, job) = match protocol::read_job(&mut input, Limits::load(&limits_path())) {
        Ok((j, l)) => (l, j),
        Err(e) => {
            emit(&out, protocol::error_event(&Error::Refused(e)));
            return ExitCode::from(2);
        }
    };
    // The private folder, taken over before anything else can open descriptors.
    let private = job.write_fd().map(protocol::own_fd);

    // Place first (threads inherit it), then confine.
    let mut placer = place::Placer::new(Path::new(place::STATE_PATH), Path::new("/sys"));
    let mut threads = placer.threads();
    if let Some(p) = placer.tick() {
        let _ = place::apply(&p);
        threads = p.threads;
    }
    let read = job.read_paths();
    let read_refs: Vec<&Path> = read.iter().map(PathBuf::as_path).collect();
    let write: Vec<i32> = private.iter().map(AsRawFd::as_raw_fd).collect();
    match sandbox_verdict(sandbox::confine(&read_refs, &write)) {
        Ok(ev) => emit(&out, ev),
        Err(e) => {
            emit(&out, protocol::error_event(&e));
            return ExitCode::from(2);
        }
    }

    let finished = Arc::new(AtomicBool::new(false));
    let private_raw = private.as_ref().map(AsRawFd::as_raw_fd);
    // Progress, cancel-on-SIGTERM and placement updates, every 200 ms.
    let ticker = {
        let (ctl, out, finished) = (Arc::clone(&ctl), Arc::clone(&out), Arc::clone(&finished));
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut last_place = Instant::now();
            let mut term_at: Option<Instant> = None;
            while !finished.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(200));
                if TERM.load(Ordering::SeqCst) {
                    ctl.cancel();
                    let at = *term_at.get_or_insert_with(Instant::now);
                    if at.elapsed() >= TERM_GRACE && !finished.load(Ordering::SeqCst) {
                        // The job did not reach a cancel point in time (stuck in a system
                        // call): end now rather than outlive the caller.
                        die_cancelled(&out, private_raw);
                    }
                }
                let done = ctl.done_bytes.load(Ordering::Relaxed);
                let secs = start.elapsed().as_secs_f64().max(0.001);
                emit(&out, protocol::progress(done, ctl.total_bytes.load(Ordering::Relaxed), &ctl.current(), (done as f64 / secs) as u64));
                if last_place.elapsed() >= Duration::from_secs(1) {
                    last_place = Instant::now();
                    if let Some(p) = placer.tick() {
                        let _ = place::apply(&p);
                        emit(&out, json!({"ev": "placement", "game": p.game_running, "cpus": p.cpus}));
                    }
                }
            }
        })
    };

    // The question goes out, then the answer is awaited without holding the writer, so
    // progress keeps flowing and a cancel ends the wait.
    let mut answers = RawStdin { ctl: &ctl };
    let mut ask = |a: Ask| -> Answer {
        if matches!(a, Ask::Conflict { .. }) {
            // The caller publishes; the worker never sees name clashes.
            return Answer::Abort;
        }
        emit(&out, protocol::ask_event(&a));
        protocol::read_answer(&mut answers, &a)
    };
    // The job (and its one password buffer) is moved in here and wiped at the end of its arm.
    let result: Result<serde_json::Value, Error> = match job {
        protocol::Job::Extract { job: mut j, .. } => {
            j.threads = j.threads.min(threads).max(1);
            match private.as_ref().map(OwnedFd::try_clone) {
                Some(Ok(stage)) => job::extract_into(&j.archive.clone(), stage, &j, &ctl, &mut ask).map(|r| report_json(&r)),
                Some(Err(e)) => Err(e.into()),
                None => Err(Error::Refused("no stage folder".into())),
            }
        }
        protocol::Job::Compress { job: mut j, work, .. } => {
            j.threads = j.threads.min(threads).max(1);
            match private.as_ref() {
                Some(w) => job::compress_into(&j, &work, w, &ctl).map(|()| json!({"ev": "done"})),
                None => Err(Error::Refused("no work folder".into())),
            }
        }
        protocol::Job::Test { archive, password } => {
            job::test(&archive, password.as_deref().map(Vec::as_slice), &ctl).map(|n| json!({"ev": "done", "tested_bytes": n}))
        }
        protocol::Job::List { archive, password } => job::list_with(&archive, password.as_deref().map(Vec::as_slice), &ctl).map(|l| {
            for chunk in l.entries.chunks(LIST_CHUNK) {
                emit(&out, json!({"ev": "entries", "entries": chunk.iter().map(entry_json).collect::<Vec<_>>()}));
            }
            let d = l.declared;
            json!({
                "ev": "done", "format": l.format.extension(),
                "declared": {"total": d.total, "largest": d.largest, "entries": d.entries, "packed": d.packed, "overlapping": d.overlapping},
            })
        }),
    };
    finished.store(true, Ordering::SeqCst);
    let _ = ticker.join();
    let code = match result {
        Ok(v) => {
            emit(&out, v);
            ExitCode::SUCCESS
        }
        Err(e) => {
            // Nothing half-made stays behind, even if the caller is gone.
            if let Some(fd) = &private {
                let _ = nfua_archive_core::sink::empty_dir(fd);
            }
            let e = if TERM.load(Ordering::SeqCst) || ctl.is_cancelled() { Error::Cancelled } else { e };
            emit(&out, protocol::error_event(&e));
            ExitCode::from(1)
        }
    };
    if let Ok(mut o) = out.lock() {
        let _ = o.flush();
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_landlock_means_no_job() {
        assert!(matches!(sandbox_verdict(Ok(sandbox::Status::Unavailable)), Err(Error::Refused(_))));
        assert!(matches!(sandbox_verdict(Err(io::Error::other("x"))), Err(Error::Refused(_))));
        assert_eq!(sandbox_verdict(Ok(sandbox::Status::Enforced(6))).unwrap()["landlock"], 6);
    }
}
