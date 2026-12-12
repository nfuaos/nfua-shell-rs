//! Backup runner, run lock (`flock`), state file (`state.json`), target memory (`drive.json`),
//! and cancellation mirroring `nfua_backup.runner`.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nfua_common_rs::{config, paths};
use serde_json::{json, Map, Value};

use crate::conditions::{self, which};
use crate::drives;
use crate::fmt_util::{fmt_int, fmt_size, now_unix};
use crate::notify;
use crate::repo::{self, Repo, RepoError};
use crate::safety;
use crate::schedule;
use crate::settings::{self, BackupSettings, CFG_APP};

const HISTORY: usize = 30;

static RUN_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_run_signal(_: libc::c_int) {
    RUN_STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handler(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

pub fn state_path() -> PathBuf {
    settings::state_dir().join("state.json")
}

pub fn read_state() -> Map<String, Value> {
    config::read(&state_path())
}

pub fn write_state(changes: &Map<String, Value>) -> Map<String, Value> {
    let p = state_path();
    if safety::check_write(&p).is_err() {
        return read_state();
    }
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut d = read_state();
    for (k, v) in changes {
        if v.is_null() {
            d.remove(k);
        } else {
            d.insert(k.clone(), v.clone());
        }
    }
    let _ = config::atomic_write_json(&p, &d);
    d
}

pub fn lock_path() -> PathBuf {
    let dir = paths::ensure_app_dir(paths::XdgKind::Runtime, CFG_APP)
        .or_else(|_| paths::ensure_app_dir(paths::XdgKind::State, CFG_APP))
        .unwrap_or_else(|_| settings::state_dir());
    dir.join("run.lock")
}

pub struct RunLock {
    _file: File,
}

pub fn take_lock() -> Option<RunLock> {
    let p = lock_path();
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&p)
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.uid() != paths::effective_uid() {
        return None;
    }
    if (meta.permissions().mode() & 0o777) != 0o600 {
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    }
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return None;
    }
    let _ = f.set_len(0);
    let _ = f.seek(SeekFrom::Start(0));
    let _ = write!(f, "{}", std::process::id());
    let _ = f.flush();
    Some(RunLock { _file: f })
}

/// PID of an active backup run holding `run.lock`, or `None`.
pub fn running_pid() -> Option<u32> {
    let p = lock_path();
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&p)
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.uid() != paths::effective_uid() {
        return None;
    }
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_UN);
        }
        return None;
    }
    let mut buf = String::new();
    let _ = f.read_to_string(&mut buf);
    buf.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
}

/// Verify `/proc/<pid>/cmdline` belongs to a backup run (`--run` or `--scheduled`).
pub fn is_our_run(pid: u32) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let parts: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    let has_flag = parts
        .iter()
        .any(|a| *a == b"--run" || *a == b"--scheduled");
    let has_prog = parts.iter().any(|a| {
        a.ends_with(b"run.py")
            || a.ends_with(b"nfua-backup")
            || a.ends_with(b"nfua-backup-rs")
    });
    has_flag && has_prog
}

/// Signal the running backup process (after verifying its cmdline).
/// Returns `Ok(())` when signalled, or `Err(why)`.
pub fn cancel() -> Result<(), String> {
    safety::require()?;
    let Some(pid) = running_pid() else {
        return Err("no backup is running".to_string());
    };
    if !is_our_run(pid) {
        return Err(format!("process {pid} is not a backup run"));
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    Ok(())
}

pub fn remembered() -> Map<String, Value> {
    config::read(&settings::drive_path())
}

pub fn remember(target: &Path) -> Result<Map<String, Value>, String> {
    let info = drives::identify(target);
    let mut keep = Map::new();
    keep.insert("uuid".into(), json!(info.uuid));
    keep.insert("label".into(), json!(info.label));
    keep.insert("source".into(), json!(info.source));
    keep.insert("fstype".into(), json!(info.fstype));
    keep.insert("subpath".into(), json!(info.subpath));
    keep.insert("mount".into(), json!(info.mount));
    keep.insert("network".into(), json!(info.network));
    keep.insert("path".into(), json!(info.path));
    let dp = settings::drive_path();
    safety::check_write(&dp)?;
    if let Some(parent) = dp.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    config::atomic_write_json(&dp, &keep).map_err(|e| e.to_string())?;
    Ok(keep)
}

fn is_writable_dir(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 }
}

pub fn set_target(path_str: &str) -> Result<Option<Map<String, Value>>, String> {
    if path_str.is_empty() {
        let mut ch = Map::new();
        ch.insert("target".into(), json!(""));
        settings::save(&ch)?;
        let dp = settings::drive_path();
        if dp.exists() {
            safety::check_write(&dp)?;
            let _ = fs::remove_file(&dp);
        }
        return Ok(None);
    }
    let real = safety::realpath_lenient(&settings::expand_user(path_str));
    if !real.is_dir() {
        return Err(format!("not a folder: {path_str}"));
    }
    if !is_writable_dir(&real) {
        return Err(format!("this folder cannot be written: {path_str}"));
    }
    let h = settings::home();
    if real == Path::new("/") || real == h {
        return Err(format!(
            "pick a folder or drive of its own, not {} itself",
            real.display()
        ));
    }
    let mut ch = Map::new();
    ch.insert("target".into(), json!(real.to_string_lossy()));
    settings::save(&ch)?;
    Ok(Some(remember(&real)?))
}

pub fn where_target(s: &BackupSettings) -> Result<PathBuf, String> {
    let mut rem = remembered();
    if !s.target.is_empty() {
        if let Some(rp) = rem.get("path").and_then(Value::as_str) {
            let cur_real = safety::realpath_lenient(Path::new(&s.target));
            if cur_real.to_string_lossy() != rp {
                rem.clear();
            }
        }
    }
    drives::resolve(&s.target, &rem)
}

fn try_mount(rem: &Map<String, Value>) {
    if safety::in_harness() {
        return;
    }
    if rem.get("network").and_then(Value::as_bool).unwrap_or(false) {
        return;
    }
    let Some(uuid) = rem.get("uuid").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(bin) = which("udisksctl") else {
        return;
    };
    let _ = Command::new(bin)
        .args([
            "mount",
            "--no-user-interaction",
            "-b",
            &format!("/dev/disk/by-uuid/{uuid}"),
        ])
        .output();
}

type ProgressCb<'a> = &'a mut dyn FnMut(&Map<String, Value>);

/// Execute one backup run. Returns `(exit_code, result_map)`.
pub fn run(
    scheduled: bool,
    anyway: bool,
    mut progress_out: Option<ProgressCb<'_>>,
) -> (i32, Map<String, Value>) {
    if let Some(why) = safety::gate() {
        let mut r = Map::new();
        r.insert("done".into(), json!(false));
        r.insert("why".into(), json!(why));
        return (1, r);
    }
    let _ = schedule::migrate_legacy(&settings::load());
    repo::prune_stale_staging();

    let Some(_lock) = take_lock() else {
        let mut r = Map::new();
        r.insert("done".into(), json!(false));
        r.insert("why".into(), json!("a backup is already running"));
        return (1, r);
    };

    RUN_STOP.store(false, Ordering::SeqCst);
    install_signal_handler(libc::SIGTERM, on_run_signal);
    install_signal_handler(libc::SIGINT, on_run_signal);

    let s = settings::load();
    let started = now_unix();
    let pid = std::process::id();

    let mut init_st = Map::new();
    init_st.insert(
        "running".into(),
        json!({
            "pid": pid,
            "started": started,
            "phase": "starting",
            "percent": 0,
            "scheduled": scheduled,
        }),
    );
    write_state(&init_st);

    let mut result = Map::new();
    result.insert("done".into(), json!(false));
    result.insert("started".into(), json!(started));
    result.insert("scheduled".into(), json!(scheduled));

    let exit_code = run_inner(
        &s,
        scheduled,
        anyway,
        started,
        pid,
        &mut result,
        &mut progress_out,
    );

    result.insert("finished".into(), json!(now_unix()));
    let st = read_state();
    let mut hist: Vec<Value> = vec![Value::Object(result.clone())];
    if let Some(prev) = st.get("history").and_then(Value::as_array) {
        hist.extend(prev.iter().take(HISTORY - 1).cloned());
    }
    let mut ch = Map::new();
    ch.insert("running".into(), Value::Null);
    ch.insert("history".into(), Value::Array(hist));
    let done = result.get("done").and_then(Value::as_bool).unwrap_or(false);
    let skipped = result
        .get("skipped")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !skipped || done {
        ch.insert("last".into(), Value::Object(result.clone()));
    }
    if done {
        ch.insert("last_ok".into(), Value::Object(result.clone()));
    }
    write_state(&ch);
    tell_notification(&s, &result);

    (exit_code, result)
}

fn run_inner(
    s: &BackupSettings,
    scheduled: bool,
    anyway: bool,
    started: f64,
    pid: u32,
    result: &mut Map<String, Value>,
    progress_out: &mut Option<ProgressCb<'_>>,
) -> i32 {
    let deadline = now_unix() + 60.0 * if scheduled { s.wait_minutes as f64 } else { 0.0 };
    let mut tried_mount = false;

    let target = loop {
        let mut target_res = where_target(s);
        if target_res.is_err() && !tried_mount {
            tried_mount = true;
            try_mount(&remembered());
            target_res = where_target(s);
        }
        let waits = if anyway {
            Vec::new()
        } else {
            conditions::reasons()
        };
        if let Ok(t) = target_res {
            if waits.is_empty() {
                break t;
            }
            let reason = format!("Waiting: {}", waits.join(", "));
            if !scheduled {
                result.insert(
                    "why".into(),
                    json!(format!(
                        "Not started: {}. Choose Back up now again to back up anyway.",
                        waits.join(", ")
                    )),
                );
                result.insert("waiting".into(), json!(waits));
                return 1;
            }
            if now_unix() >= deadline || RUN_STOP.load(Ordering::SeqCst) {
                result.insert("why".into(), json!(format!("{reason} (gave up waiting)")));
                result.insert("skipped".into(), json!(true));
                return 1;
            }
            let mut ws = Map::new();
            ws.insert(
                "running".into(),
                json!({
                    "pid": pid,
                    "started": started,
                    "phase": "waiting",
                    "percent": 0,
                    "scheduled": true,
                    "why": reason,
                }),
            );
            write_state(&ws);
            for _ in 0..60 {
                if RUN_STOP.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_secs(1));
            }
        } else if let Err(why) = target_res {
            if !scheduled {
                result.insert("why".into(), json!(why));
                return 1;
            }
            if now_unix() >= deadline || RUN_STOP.load(Ordering::SeqCst) {
                result.insert("why".into(), json!(format!("{why} (gave up waiting)")));
                result.insert("skipped".into(), json!(true));
                return 1;
            }
            let mut ws = Map::new();
            ws.insert(
                "running".into(),
                json!({
                    "pid": pid,
                    "started": started,
                    "phase": "waiting",
                    "percent": 0,
                    "scheduled": true,
                    "why": why,
                }),
            );
            write_state(&ws);
            for _ in 0..60 {
                if RUN_STOP.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    };

    if remembered().is_empty() && !s.target.is_empty() {
        let _ = remember(&target);
    }

    let mut rp = Repo::open(s.clone(), target.clone());
    if let Repo::Encrypted(ref mut rr) = rp {
        if repo::restic_bin().is_none() {
            result.insert("why".into(), json!(repo::MISSING_RESTIC));
            return 1;
        }
        if let Err(e) = rr.password() {
            result.insert("why".into(), json!(e.message()));
            if e.is_need_password() {
                result.insert("need_password".into(), json!(true));
            }
            return 1;
        }
    }

    let mut cnt_st = Map::new();
    cnt_st.insert(
        "running".into(),
        json!({
            "pid": pid,
            "started": started,
            "phase": "counting",
            "percent": 0,
            "scheduled": scheduled,
            "target": target.to_string_lossy(),
        }),
    );
    write_state(&cnt_st);

    let est = rp.plan();
    if let Some(err) = est.get("error").and_then(Value::as_str) {
        result.insert("why".into(), json!(err));
        return 1;
    }

    let free = drives::free_bytes(&target);
    let need = rp.need_room(&est);
    if let Some(f) = free {
        if f < need {
            result.insert(
                "why".into(),
                json!(format!(
                    "Not enough room on the backup drive: {} needed, {} free. Remove older versions or pick a bigger drive.",
                    fmt_size(need),
                    fmt_size(f)
                )),
            );
            return 1;
        }
    }

    if RUN_STOP.load(Ordering::SeqCst) {
        result.insert("why".into(), json!("cancelled"));
        return 1;
    }

    let bytes_total = est.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let bytes_new = est.get("bytes_new").and_then(Value::as_u64).unwrap_or(0);
    let target_str = target.to_string_lossy().to_string();

    let mut progress_cb = |mut d: Map<String, Value>| {
        d.insert("pid".into(), json!(pid));
        d.insert("started".into(), json!(started));
        d.insert("scheduled".into(), json!(scheduled));
        d.insert("target".into(), json!(target_str));
        d.insert("bytes_total".into(), json!(bytes_total));
        d.insert("bytes_new".into(), json!(bytes_new));
        let mut st = Map::new();
        st.insert("running".into(), Value::Object(d.clone()));
        write_state(&st);
        if let Some(ref mut cb) = progress_out {
            cb(&d);
        }
    };
    let stop_cb = || RUN_STOP.load(Ordering::SeqCst);

    let kind_str = rp.kind().to_string();
    let backup_res = match rp {
        Repo::Folders(ref fr) => fr.backup(&est, &mut progress_cb, &stop_cb),
        Repo::Encrypted(ref mut rr) => rr.backup(&mut progress_cb, &stop_cb),
    };

    match backup_res {
        Ok(mut res) => {
            res.remove("warning_list");
            result.insert("done".into(), json!(true));
            result.insert("target".into(), json!(target.to_string_lossy()));
            result.insert("kind".into(), json!(kind_str));
            for (k, v) in res {
                result.insert(k, v);
            }
            0
        }
        Err(RepoError::NeedPassword(msg)) => {
            result.insert("why".into(), json!(msg));
            result.insert("need_password".into(), json!(true));
            1
        }
        Err(RepoError::Failed(msg)) => {
            result.insert("why".into(), json!(msg));
            1
        }
    }
}

fn tell_notification(s: &BackupSettings, r: &Map<String, Value>) {
    if !s.notify {
        return;
    }
    if r.get("done").and_then(Value::as_bool).unwrap_or(false) {
        let files = r.get("files").and_then(Value::as_u64).unwrap_or(0) as i64;
        let bnew = r.get("bytes_new").and_then(Value::as_u64).unwrap_or(0);
        let warns = r.get("warnings").and_then(Value::as_u64).unwrap_or(0);
        let mut body = format!("{} files, {} new", fmt_int(files), fmt_size(bnew));
        if warns > 0 {
            body.push_str(&format!("; {warns} could not be read"));
        }
        notify::send("Backup finished", &body, false);
    } else if let Some(why) = r.get("why").and_then(Value::as_str) {
        let scheduled = r
            .get("scheduled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let waiting = r.get("waiting").is_some();
        let skipped = r.get("skipped").and_then(Value::as_bool).unwrap_or(false);
        if !why.is_empty() && why != "cancelled" && (scheduled || !waiting) {
            let title = if skipped {
                "Backup did not run"
            } else {
                "Backup failed"
            };
            notify::send(title, why, true);
        }
    }
}
