//! The UI side of `nfua-arcworker`: start it, feed it one job, follow its events, pause and
//! cancel it, and publish what it made.
//!
//! - The worker runs in its own process group (so pausing it pauses 7-Zip too) with
//!   `PR_SET_PDEATHSIG`, a scrubbed environment (no display, session bus or runtime dir) and
//!   exactly one inherited descriptor: the private stage or work folder it may write in.
//! - Signals go to the group only while the worker has not been reaped, so a recycled PID is
//!   never hit. Cancel sends `SIGCONT` then `SIGTERM`, and `SIGKILL` if it does not end soon.
//! - Event lines are capped; publishing (moving the result into place) happens here, in the
//!   caller, so the sandboxed worker never needs write access to the destination.

use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::job::{self, ListEntry, Listing};
use crate::sink::{self, Conflict};
use crate::{ArchiveFormat, JobControl};

/// Longest event line accepted from the worker.
pub const MAX_EVENT_LINE: usize = 8 << 20;
/// Members per `entries` event of a listing.
pub const LIST_CHUNK: usize = 512;
/// The descriptor number the stage or work folder has in the worker.
pub const CHILD_FD: RawFd = 3;
/// How long a cancelled worker gets before it is killed.
const KILL_AFTER: Duration = Duration::from_secs(5);

/// Environment variables the worker keeps; everything else (display, session bus, runtime
/// dir, agent sockets) is dropped.
const KEEP_ENV: &[&str] = &["PATH", "HOME", "XDG_CONFIG_HOME", "LANG", "TZ", "NFUA_TEST_MODE"];

/// How to start the worker: the `nfua-arcworker` program, or a program that runs it when
/// started as `nfua-arcworker --arcworker` (the multi-call binary picks the applet by `argv[0]`,
/// the single apps by the flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    pub exe: PathBuf,
    pub self_hosted: bool,
}

impl Worker {
    pub fn program(exe: impl Into<PathBuf>) -> Self {
        Self { exe: exe.into(), self_hosted: false }
    }

    /// This very program, started in worker mode.
    pub fn this_program() -> Option<Self> {
        std::env::current_exe().ok().map(|exe| Self { exe, self_hosted: true })
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.exe);
        if self.self_hosted {
            c.arg0("nfua-arcworker").arg(WORKER_FLAG);
        }
        c
    }
}

/// The flag that makes a program embedding the worker run it.
pub const WORKER_FLAG: &str = "--arcworker";

/// What the caller's job handle offers.
pub trait Control: Sync {
    fn paused(&self) -> bool;
    fn cancelled(&self) -> bool;
}

impl Control for JobControl {
    fn paused(&self) -> bool {
        self.is_paused()
    }

    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }
}

/// Read one line of at most `max` bytes; `Ok(None)` at the end of output.
fn read_event(r: &mut dyn BufRead, buf: &mut Vec<u8>, max: usize) -> io::Result<Option<()>> {
    buf.clear();
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if buf.is_empty() { None } else { Some(()) });
        }
        let (take, end) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i, true),
            None => (chunk.len(), false),
        };
        if buf.len() + take > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the archive worker sent an over-long line"));
        }
        buf.extend_from_slice(&chunk[..take]);
        r.consume(take + usize::from(end));
        if end {
            return Ok(Some(()));
        }
    }
}

/// Start `exe` with `job` (plus the password line) and `inherit` as descriptor 3, and follow
/// it until it ends. `on_event` sees every event and returns the answer line for questions.
/// Returns the final `done` event.
pub fn run(
    exe: &Worker,
    job: &Value,
    password: Option<&[u8]>,
    inherit: Option<&OwnedFd>,
    ctl: &dyn Control,
    on_event: &mut dyn FnMut(&Value) -> Option<Value>,
) -> Result<Value, String> {
    let mut cmd = exe.command();
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    let parent = std::process::id() as libc::pid_t;
    let src = inherit.map(AsRawFd::as_raw_fd);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0) != 0 || libc::getppid() != parent {
                return Err(io::Error::other("parent gone"));
            }
            if let Some(fd) = src {
                if fd == CHILD_FD {
                    if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(fd, CHILD_FD) != CHILD_FD {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("the archive worker did not start: {e}"))?;
    let pgid = child.id() as libc::pid_t;
    on_event(&json!({"ev": "spawned", "pid": pgid}));
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    // Only signals the group while `reaping` is false; the child is reaped strictly after.
    let reaping = AtomicBool::new(false);
    let signal = |sig: libc::c_int| {
        if !reaping.load(Ordering::SeqCst) {
            // SAFETY: our own unreaped child's process group.
            unsafe { libc::kill(-pgid, sig) };
        }
    };
    let mut result: Result<Value, String> = Err("the archive worker stopped".into());
    let finished = AtomicBool::new(false);
    std::thread::scope(|s| {
        // Pause, cancel and the kill deadline follow the caller's flags.
        let controller = s.spawn(|| {
            let mut was_paused = false;
            let mut cancel_at: Option<Instant> = None;
            while !finished.load(Ordering::SeqCst) {
                if ctl.cancelled() {
                    match cancel_at {
                        None => {
                            signal(libc::SIGCONT);
                            signal(libc::SIGTERM);
                            cancel_at = Some(Instant::now());
                        }
                        Some(t) if t.elapsed() >= KILL_AFTER => {
                            signal(libc::SIGKILL);
                            cancel_at = Some(Instant::now() + Duration::from_secs(3600));
                        }
                        Some(_) => {}
                    }
                } else {
                    let p = ctl.paused();
                    if p != was_paused {
                        signal(if p { libc::SIGSTOP } else { libc::SIGCONT });
                        was_paused = p;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let res = (|| -> Result<Value, String> {
            let mut w = stdin.take().ok_or("no pipe")?;
            let mut first = Zeroizing::new(job.to_string().into_bytes());
            first.push(b'\n');
            if let Some(pw) = password {
                first.extend_from_slice(pw);
                first.push(b'\n');
            }
            // A worker that refused early may close its input: still read why.
            let wrote = w.write_all(&first);
            let mut r = BufReader::with_capacity(64 * 1024, stdout.ok_or("no pipe")?);
            let mut line = Vec::new();
            let mut done = None;
            let mut err = None;
            while read_event(&mut r, &mut line, MAX_EVENT_LINE).map_err(|e| e.to_string())?.is_some() {
                let Ok(ev) = serde_json::from_slice::<Value>(&line) else { continue };
                if let Some(answer) = on_event(&ev) {
                    let _ = writeln!(w, "{answer}");
                    let _ = w.flush();
                }
                match ev.get("ev").and_then(Value::as_str) {
                    Some("done") => done = Some(ev),
                    Some("error") => err = Some(ev.get("message").and_then(Value::as_str).unwrap_or("failed").to_string()),
                    _ => {}
                }
            }
            match (done, err, wrote) {
                (Some(d), _, _) => Ok(d),
                (None, Some(e), _) => Err(e),
                (None, None, Err(e)) => Err(format!("the archive worker stopped: {e}")),
                (None, None, Ok(())) => Err("the archive worker stopped".into()),
            }
        })();
        if res.is_err() && !ctl.cancelled() {
            // Broken pipe or garbage: make sure it ends.
            signal(libc::SIGCONT);
            signal(libc::SIGKILL);
        }
        finished.store(true, Ordering::SeqCst);
        let _ = controller.join();
        result = res;
    });
    // No signal can be sent any more: now reap.
    reaping.store(true, Ordering::SeqCst);
    let status = child.wait();
    if ctl.cancelled() {
        return Err("cancelled".into());
    }
    match (result, status) {
        (Ok(v), _) => Ok(v),
        (Err(e), Ok(st)) if e == "the archive worker stopped" => Err(format!("{e} ({st})")),
        (Err(e), _) => Err(e),
    }
}

/// The installed worker: `$NFUA_ARCWORKER` (an absolute path), else `nfua-arcworker` next to
/// this program, in `extra_dirs` or on `PATH`.
pub fn find_worker(extra_dirs: &[PathBuf]) -> Option<Worker> {
    let runnable = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
    if let Some(p) = std::env::var_os("NFUA_ARCWORKER").map(PathBuf::from).filter(|p| p.is_absolute() && runnable(p)) {
        return Some(Worker::program(p));
    }
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH").unwrap_or_default();
    exe_dir
        .into_iter()
        .chain(extra_dirs.iter().cloned())
        .chain(std::env::split_paths(&path))
        .map(|d| d.join("nfua-arcworker"))
        .find(|p| runnable(p))
        .map(Worker::program)
}

/// The path as the job spells it. The error leaves the path out: every caller already shows
/// which archive it was about, and repeating it doubled the name in the message.
fn path_str(p: &Path) -> Result<&str, String> {
    match p.to_str() {
        Some(s) if s.starts_with('/') => Ok(s),
        Some(_) => Err("not an absolute path".into()),
        None => Err("the path is not valid UTF-8".into()),
    }
}

/// Extraction through the worker, published here. `answer` answers budget and ratio questions
/// (the worker's event, with `text`, `id` and `bytes`); `conflict` decides name clashes.
pub struct Extract<'a> {
    pub exe: &'a Worker,
    pub archive: &'a Path,
    pub dest: &'a Path,
    pub password: Option<&'a [u8]>,
    pub threads: usize,
}

/// What a finished extraction reported.
#[derive(Debug, Clone, Default)]
pub struct ExtractResult {
    pub names: Vec<String>,
    pub done: Value,
}

/// Copy the worker's progress onto `progress` (done, total, current file, bytes/s).
pub fn progress_of(ev: &Value) -> Option<(u64, u64, String, u64)> {
    (ev.get("ev").and_then(Value::as_str) == Some("progress")).then(|| {
        let g = |k: &str| ev.get(k).and_then(Value::as_u64).unwrap_or(0);
        (g("done"), g("total"), ev.get("file").and_then(Value::as_str).unwrap_or("").to_string(), g("bps"))
    })
}

impl Extract<'_> {
    /// Run it. `ask` gets every budget / ratio question event and says yes or no;
    /// `on_event` sees every other event (progress, the worker's pid, ...).
    pub fn run(
        &self,
        ctl: &dyn Control,
        ask: &mut dyn FnMut(&Value) -> bool,
        conflict: Conflict,
        on_event: &mut dyn FnMut(&Value),
    ) -> Result<ExtractResult, String> {
        let dest_fd = sink::open_root(self.dest).map_err(|e| format!("{}: {e}", self.dest.display()))?;
        let (stage, stage_fd) = sink::create_stage(dest_fd.as_raw_fd()).map_err(|e| format!("{}: {e}", self.dest.display()))?;
        let job = json!({
            "op": "extract",
            "archive": path_str(self.archive)?,
            "stage_fd": CHILD_FD,
            "password": self.password.is_some(),
            "symlinks": "skip",
            "threads": self.threads,
        });
        let res = run(self.exe, &job, self.password, Some(&stage_fd), ctl, &mut |ev| match ev.get("ev").and_then(Value::as_str) {
            Some("ask") => {
                let yes = matches!(ev.get("kind").and_then(Value::as_str), Some("budget" | "ratio")) && ask(ev);
                Some(job::protocol::answer_line(ev, if yes { "continue" } else { "abort" }))
            }
            _ => {
                on_event(ev);
                None
            }
        });
        let published = res.and_then(|done| {
            let jc = JobControl::new();
            if ctl.cancelled() {
                jc.cancel();
            }
            sink::publish(dest_fd.as_raw_fd(), &stage, &stage_fd, &jc, &mut |_, _| conflict)
                .map(|names| ExtractResult { names, done })
                .map_err(|e| e.to_string())
        });
        if published.is_err() {
            let _ = sink::remove_private_dir(dest_fd.as_raw_fd(), &stage, &stage_fd);
        }
        published
    }
}

/// Compression through the worker; the archive is moved into place here.
pub fn compress(exe: &Worker, job: &job::CompressJob, ctl: &dyn Control, on_event: &mut dyn FnMut(&Value)) -> Result<PathBuf, String> {
    let dir = job.output.parent().unwrap_or(Path::new("/"));
    let dir_fd = sink::open_root(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (work, work_fd) = sink::create_private_dir(dir_fd.as_raw_fd(), job::WORK_PREFIX).map_err(|e| format!("{}: {e}", dir.display()))?;
    let work_path = dir.join(&work);
    let res = (|| {
        let spec = json!({
            "op": "compress",
            "sources": job.sources.iter().map(|s| path_str(s)).collect::<Result<Vec<_>, _>>()?,
            "output": path_str(&job.output)?,
            "work": path_str(&work_path)?,
            "work_fd": CHILD_FD,
            "format": job.format.extension(),
            "level": job.level.key(),
            "threads": job.threads,
            "password": job.password.is_some(),
            "encrypt_names": job.encrypt_names,
            "store_symlinks": job.store_symlinks,
            "one_file_system": job.one_file_system,
        });
        run(exe, &spec, job.password.as_deref().map(Vec::as_slice), Some(&work_fd), ctl, &mut |ev| {
            on_event(ev);
            None
        })?;
        if ctl.cancelled() {
            return Err("cancelled".to_string());
        }
        job::publish_archive(&work_fd, &dir_fd, &job.output).map_err(|e| e.to_string())
    })();
    let _ = sink::remove_private_dir(dir_fd.as_raw_fd(), &work, &work_fd);
    res
}

/// Test through the worker; returns the bytes checked.
pub fn test(exe: &Worker, archive: &Path, password: Option<&[u8]>, ctl: &dyn Control, on_event: &mut dyn FnMut(&Value)) -> Result<u64, ListError> {
    let spec = json!({"op": "test", "archive": path_str(archive).map_err(ListError::Other)?, "password": password.is_some()});
    let mut wrong_pw = false;
    let done = run(exe, &spec, password, None, ctl, &mut |ev| {
        wrong_pw |= ev.get("kind").and_then(Value::as_str) == Some("wrong_password");
        on_event(ev);
        None
    });
    match done {
        Ok(d) => Ok(d.get("tested_bytes").and_then(Value::as_u64).unwrap_or(0)),
        Err(_) if wrong_pw => Err(ListError::WrongPassword),
        Err(e) => Err(ListError::Other(e)),
    }
}

/// Why a listing or test failed: the password is missing or wrong, or anything else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListError {
    WrongPassword,
    Other(String),
}

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongPassword => f.write_str(&crate::Error::WrongPassword.to_string()),
            Self::Other(e) => f.write_str(e),
        }
    }
}

/// List through the worker (entries arrive in chunks; the listing caps hold here too).
pub fn list(exe: &Worker, archive: &Path, password: Option<&[u8]>, ctl: &dyn Control) -> Result<Listing, ListError> {
    let spec = json!({"op": "list", "archive": path_str(archive).map_err(ListError::Other)?, "password": password.is_some()});
    let mut entries: Vec<ListEntry> = Vec::new();
    let mut over = false;
    let mut wrong_pw = false;
    let done = run(exe, &spec, password, None, ctl, &mut |ev| {
        match ev.get("ev").and_then(Value::as_str) {
            Some("entries") => {
                for e in ev.get("entries").and_then(Value::as_array).into_iter().flatten() {
                    if entries.len() >= job::MAX_LIST_ENTRIES {
                        over = true;
                        break;
                    }
                    entries.push(entry_from_json(e));
                }
            }
            Some("error") => wrong_pw = ev.get("kind").and_then(Value::as_str) == Some("wrong_password"),
            _ => {}
        }
        None
    });
    let done = match done {
        Ok(d) => d,
        Err(_) if wrong_pw => return Err(ListError::WrongPassword),
        Err(e) => return Err(ListError::Other(e)),
    };
    if over {
        return Err(ListError::Other(format!("The archive lists more than {} members.", job::MAX_LIST_ENTRIES)));
    }
    let format = done.get("format").and_then(Value::as_str).and_then(ArchiveFormat::from_key).ok_or_else(|| ListError::Other("unknown format".into()))?;
    let g = |k: &str| done.get("declared").and_then(|d| d.get(k)).and_then(Value::as_u64).unwrap_or(0);
    let declared = crate::budget::Declared {
        total: g("total"),
        largest: g("largest"),
        entries: g("entries"),
        packed: g("packed"),
        overlapping: done.get("declared").and_then(|d| d.get("overlapping")).and_then(Value::as_bool).unwrap_or(false),
    };
    Ok(Listing { format, entries, declared })
}

/// One listing member as the worker sends it.
pub fn entry_json(e: &ListEntry) -> Value {
    json!({"name": e.name, "size": e.size, "packed": e.packed, "mtime": e.mtime, "dir": e.is_dir, "link": e.is_link, "encrypted": e.encrypted})
}

fn entry_from_json(v: &Value) -> ListEntry {
    let u = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    ListEntry {
        name: v.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
        size: u("size"),
        packed: u("packed"),
        mtime: v.get("mtime").and_then(Value::as_i64).unwrap_or(0),
        is_dir: b("dir"),
        is_link: b("link"),
        encrypted: b("encrypted"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_lines_are_capped() {
        let mut buf = Vec::new();
        let mut r = io::Cursor::new(b"{\"ev\":\"a\"}\n{\"ev\":\"b\"}".to_vec());
        assert!(read_event(&mut r, &mut buf, 64).unwrap().is_some());
        assert_eq!(buf, b"{\"ev\":\"a\"}");
        assert!(read_event(&mut r, &mut buf, 64).unwrap().is_some(), "last line without newline");
        assert!(read_event(&mut r, &mut buf, 64).unwrap().is_none());
        let long = vec![b'x'; 100];
        assert!(read_event(&mut io::Cursor::new(long), &mut buf, 64).is_err());
    }

    #[test]
    fn path_errors_do_not_repeat_the_path() {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(path_str(Path::new("/a/b.zip")), Ok("/a/b.zip"));
        assert_eq!(path_str(Path::new("b.zip")), Err("not an absolute path".to_string()));
        let bad = Path::new(std::ffi::OsStr::from_bytes(b"/a/\xff.zip"));
        assert_eq!(path_str(bad), Err("the path is not valid UTF-8".to_string()));
    }

    #[test]
    fn the_worker_gets_no_sandbox_switches() {
        assert!(KEEP_ENV.iter().all(|k| !k.starts_with("NFUA_ARCWORKER")), "{KEEP_ENV:?}");
    }

    #[test]
    fn missing_worker_is_an_error_not_a_hang() {
        let ctl = JobControl::new();
        let r = run(&Worker::program("/nonexistent/nfua-arcworker"), &json!({"op": "list"}), None, None, &ctl, &mut |_| None);
        assert!(r.is_err());
    }
}
