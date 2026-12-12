//! Unified searchd + live inotify indexer server matching `nfua-search/searchd.py`.
//!
//! Architecture:
//! - Main thread: zero-wakeup `poll(2)` accept loop on Unix socket + wake pipe; spawns
//!   short-lived client handler threads (verifying peer UID via `SO_PEERCRED`, supporting
//!   multi-request persistent connections, request superseding, streaming `find`, full JSON
//!   `op`/`cmd` protocol, and plain-text `PING`/`QUERY`/`STATUS`/`REINDEX`/`QUIT`).
//! - Watcher/indexer thread: runs initial index build, uses `nfua_common_rs::inotify::FileWatcher`
//!   for `config.json` + NFUA Startup profile watching and `WatchTable` for recursive indexed
//!   dirs + `.desktop` app dirs, writes `status.json`, and sleeps in `poll(2)` (0 idle wakeups!).

use crate::catalog::{self, Catalog};
use crate::config::{startup_config_file, Excluder, SearchConfig, SearchPaths};
use crate::index::{
    prepare_single_upsert, trim_heap, tune_allocator, BudgetStop, IndexLimits, PreparedUpsert,
    SearchIndex, SysThrottle, UpsertParentInfo,
};
use crate::mounts::{safe_resolve, MountClass, MountTable};
use crate::power_cmd;
use crate::query;
use crate::usage::{now_secs, UsageStore};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::InstanceLock;
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

pub const VERSION: &str = "1.0";
const MAX_CLIENTS: usize = 32;
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// `find` results when the caller names no limit, and the hard maximum it may ask for.
const FIND_DEFAULT_RESULTS: usize = 20_000;
const FIND_MAX_RESULTS: usize = 20_000;
/// Index entries one `find` may visit, serialized bytes it may return, and wall time.
const FIND_MAX_SCANNED: usize = 2_000_000;
const FIND_MAX_BYTES: usize = 16 << 20;
const FIND_MAX_TIME: Duration = Duration::from_secs(3);
/// Results per streamed `find` batch line.
const FIND_BATCH: usize = 400;
/// Largest `limit` a ranked `search` may ask for.
const MAX_SEARCH_LIMIT: usize = 500;
/// How long shutdown waits for the indexer thread before exiting without it (it may be stuck
/// in a syscall on an opted-in network share that went offline).
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(10);

const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_EXCL_UNLINK;

static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static WAKE_WRITE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[inline]
fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn mutex_lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP_FLAG.store(true, Ordering::SeqCst);
    let fd = WAKE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = *b"x";
        // SAFETY: `write` is async-signal-safe; non-blocking pipe write wakes `poll`.
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

fn install_signals(wake_w: RawFd) {
    WAKE_WRITE_FD.store(wake_w, Ordering::SeqCst);
    // SAFETY: Standard POSIX sigaction with SA_RESTART.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
    }
}

/// Bind an AF_UNIX stream socket with pre-bind `fchmod(0o600)` and symlink refusal so
/// there is zero world-accessible race window on the socket inode.
fn bind_private_unix_listener(path: &Path) -> std::io::Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlink socket path",
            ));
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            paths::create_dir_0700(parent)?;
        }
    }
    let path_bytes = path.as_os_str().as_bytes();
    let max_sun = std::mem::size_of_val(&unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path) - 1;
    if path_bytes.is_empty() || path_bytes.len() > max_sun || path_bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "socket path invalid or exceeds sun_path limit",
        ));
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // Pre-bind fchmod sets the socket inode permissions atomically at bind(2) on Linux.
    if unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in path_bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    if unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            addr_len,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    if unsafe { libc::listen(owned.as_raw_fd(), 64) } != 0 {
        let _ = fs::remove_file(path);
        return Err(std::io::Error::last_os_error());
    }
    let listener = unsafe { UnixListener::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(owned)) };
    Ok(listener)
}

struct ClientSlotGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire_client_slot(active: &Arc<AtomicUsize>) -> Option<ClientSlotGuard> {
    let mut cur = active.load(Ordering::SeqCst);
    loop {
        if cur >= MAX_CLIENTS {
            return None;
        }
        match active.compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                return Some(ClientSlotGuard {
                    active: Arc::clone(active),
                });
            }
            Err(next) => cur = next,
        }
    }
}

fn make_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `pipe2` initializes both fds on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: Both fds are newly opened and owned by us.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn poke_pipe(fd: RawFd) {
    let b = *b"x";
    // SAFETY: Valid non-blocking pipe fd.
    unsafe {
        libc::write(fd, b.as_ptr().cast(), 1);
    }
}

fn drain_pipe(fd: RawFd) {
    let mut buf = [0u8; 256];
    loop {
        // SAFETY: Valid non-blocking pipe fd.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn peer_uid_ok(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: Valid AF_UNIX socket fd and `ucred` buffer.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    rc == 0 && cred.uid == paths::real_uid()
}

#[derive(Debug, Clone)]
enum WatcherCmd {
    Pause(bool),
    Rescan(Option<PathBuf>),
    Rebuild,
    Reload,
    Check(PathBuf),
    Quit,
}

#[derive(Debug, Clone)]
struct IndexerStatus {
    state: String,
    paused: bool,
    auto_pause: &'static str,
    watches: usize,
    watch_budget: usize,
    unwatched: usize,
    events: u64,
    started: f64,
    /// Live changes held back while paused, and whether a full reconcile is queued.
    deferred: usize,
    reconcile_pending: bool,
    /// Last snapshot save error (kept until a save succeeds) and failures since start.
    save_error: Option<String>,
    save_failures: u64,
}

fn effective_pause_reason(
    manual_pause: bool,
    auto_pause: &'static str,
    pause_fullscreen: bool,
    runtime_dir: &Path,
) -> &'static str {
    if manual_pause {
        "manual"
    } else if !auto_pause.is_empty() {
        auto_pause
    } else if pause_fullscreen && SysThrottle::read_gamemode_active(runtime_dir) {
        "fullscreen"
    } else {
        ""
    }
}

type SnippetKey = (String, String, i64, u64);

struct SharedState {
    spaths: SearchPaths,
    cfg: RwLock<SearchConfig>,
    index: RwLock<SearchIndex>,
    catalog: RwLock<Catalog>,
    usage: Mutex<UsageStore>,
    snip_cache: Mutex<HashMap<SnippetKey, Vec<String>>>,
    status: RwLock<IndexerStatus>,
    cmd_queue: Mutex<Vec<WatcherCmd>>,
    /// Manual pause, set straight from IPC so a crawl in progress stops at once.
    manual_pause: Arc<AtomicBool>,
    cmd_wake_fd: RawFd,
    accept_wake_fd: RawFd,
    started: f64,
    queries: AtomicU64,
    query_us_total: AtomicU64,
    slowest_us: AtomicU64,
}

impl SharedState {
    fn send_cmd(&self, cmd: WatcherCmd) {
        mutex_lock(&self.cmd_queue).push(cmd);
        poke_pipe(self.cmd_wake_fd);
    }

    fn write_status_file(&self) {
        let payload = self.indexer_status_json();
        if let Ok(text) = serde_json::to_string(&payload) {
            let _ = config::atomic_write_private(&self.spaths.status_file, &text);
        }
    }

    fn indexer_status_json(&self) -> Value {
        let idx = read_lock(&self.index);
        let cfg = read_lock(&self.cfg);
        self.indexer_json(&idx, &cfg)
    }

    fn indexer_json(&self, idx: &SearchIndex, cfg: &SearchConfig) -> Value {
        let st = read_lock(&self.status);
        let paused_reason = effective_pause_reason(
            st.paused,
            st.auto_pause,
            cfg.pause_fullscreen,
            &self.spaths.runtime_dir,
        );
        json!({
            "pid": std::process::id(),
            "state": st.state,
            "paused": paused_reason,
            "manual_pause": st.paused,
            "entries": idx.live_entries,
            "pending_content": 0,
            "jobs": [],
            "roots": idx.roots.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            "skipped_roots": idx
                .skipped_roots
                .iter()
                .map(|(p, why)| json!({"path": p, "why": why}))
                .collect::<Vec<_>>(),
            "watches": st.watches,
            "watch_budget": st.watch_budget,
            "unwatched": st.unwatched,
            "watch_full": st.unwatched > 0,
            "events": st.events,
            "deferred": st.deferred,
            "reconcile_pending": st.reconcile_pending,
            "truncated": idx.truncated,
            "index_budget": idx.limits.bytes,
            "save_error": st.save_error,
            "save_failures": st.save_failures,
            "started": st.started,
            "content": "idle",
            "error": cfg.last_error,
            "memory_cap": cfg.memory_cap_on(),
            "time": now_secs(),
        })
    }

    fn status_response_json(&self) -> Value {
        let idx = read_lock(&self.index);
        let cat = read_lock(&self.catalog);
        let cfg = read_lock(&self.cfg);
        let q_cnt = self.queries.load(Ordering::Relaxed);
        let q_us = self.query_us_total.load(Ordering::Relaxed);
        let slowest_us = self.slowest_us.load(Ordering::Relaxed);
        let avg_ms = if q_cnt > 0 {
            ((q_us as f64) / (q_cnt as f64) / 10.0).round() / 100.0
        } else {
            0.0
        };
        let slowest_ms = ((slowest_us as f64) / 10.0).round() / 100.0;
        let watch_budget = cfg.effective_watch_budget();
        let indexer_json = self.indexer_json(&idx, &cfg);
        let mut memory_cap = cfg.cap_state.to_json(watch_budget);
        if let Some(m) = memory_cap.as_object_mut() {
            m.insert("index_budget".into(), json!(cfg.index_byte_budget()));
        }
        json!({
            "indexer": indexer_json,
            "stats": {
                "entries": idx.live_entries,
                "content_docs": idx.content_docs,
                "pending_content": 0,
                "secret_files": idx.secret_files,
                "roots": idx.roots.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
                "index_bytes": idx.approx_bytes(),
                "content_bytes": idx.approx_content_bytes(),
                "heap_bytes": idx.heap_bytes(),
                "truncated": idx.truncated,
            },
            "version": VERSION,
            "pid": std::process::id(),
            "uptime_s": (now_secs() - self.started).max(0.0).round() as u64,
            "queries": q_cnt,
            "avg_query_ms": avg_ms,
            "slowest_query_ms": slowest_ms,
            "config_error": cfg.last_error,
            "note": "",
            "memory_cap": memory_cap,
            "paths": {
                "config": self.spaths.config_file,
                "index": self.spaths.index_db,
                "content": self.spaths.content_db,
                "usage": self.spaths.usage_db,
            },
            "apps": cat.app_count,
            "settings": cat.setting_count,
        })
    }

    fn run_search_request(&self, req: &Value) -> Value {
        let q: String = req
            .get("q")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(400)
            .collect();
        let cat = req
            .get("cat")
            .or_else(|| req.get("scope"))
            .and_then(Value::as_str)
            .unwrap_or("all");
        let limit = req
            .get("limit")
            .and_then(Value::as_u64)
            .map(|v| v.min(MAX_SEARCH_LIMIT as u64) as usize);
        let base = req.get("base").and_then(Value::as_str);
        let flat = req.get("flat").and_then(Value::as_bool).unwrap_or(false);
        let types: Option<Vec<String>> = req.get("types").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        });

        let t0 = Instant::now();
        let outcome = {
            let idx = read_lock(&self.index);
            let catalog = read_lock(&self.catalog);
            let usage = mutex_lock(&self.usage);
            let cfg = read_lock(&self.cfg);
            query::execute_search(
                &idx,
                &catalog,
                &usage,
                &cfg,
                &q,
                cat,
                limit,
                base,
                flat,
                types.as_deref(),
            )
        };
        let elapsed_us = t0.elapsed().as_micros() as u64;
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.query_us_total.fetch_add(elapsed_us, Ordering::Relaxed);
        self.slowest_us.fetch_max(elapsed_us, Ordering::Relaxed);

        for stale in outcome.stale_paths.into_iter().take(50) {
            self.send_cmd(WatcherCmd::Check(stale));
        }

        let state_str = read_lock(&self.status).state.clone();
        let mut res = outcome.response;
        if let Some(m) = res.as_object_mut() {
            m.insert("state".into(), json!(state_str));
            m.insert("pending_content".into(), json!(0));
        }
        res
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchKind {
    IndexedDir,
    DesktopDir,
}

/// Most unwatched folders remembered for a retry once watch slots free up.
const MAX_MISSED_WATCHES: usize = 8192;
/// Most remembered folders retried after one event batch.
const WATCH_RETRY_PER_BATCH: usize = 64;

struct WatchTable {
    fd: OwnedFd,
    /// Both maps share one `Rc<Path>` per watched directory (the path is stored once).
    wd_to_info: HashMap<i32, (Rc<Path>, WatchKind)>,
    path_to_wd: HashMap<Rc<Path>, i32>,
    budget: usize,
    /// Folders that could not be watched (budget full or kernel limit hit), retried later.
    missed: VecDeque<PathBuf>,
    /// Unwatched folders beyond the remembered list (or permanently refused).
    missed_dropped: usize,
    /// Network roots and network mount points: nothing at or below them is ever watched.
    excluded: Vec<String>,
}

fn path_at_or_below(path: &str, prefix: &str) -> bool {
    let pre = prefix.trim_end_matches('/');
    path == pre || path.strip_prefix(pre).is_some_and(|rest| rest.starts_with('/'))
}

impl WatchTable {
    fn new(budget: usize) -> std::io::Result<Self> {
        // SAFETY: `inotify_init1` with valid flags.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `raw` is a valid new fd.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            wd_to_info: HashMap::new(),
            path_to_wd: HashMap::new(),
            budget,
            missed: VecDeque::new(),
            missed_dropped: 0,
            excluded: Vec::new(),
        })
    }

    fn drain_events(&self) {
        let mut discard = [0u8; 8192];
        loop {
            // SAFETY: Valid non-blocking inotify fd and scratch buffer.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), discard.as_mut_ptr().cast(), discard.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    fn clear_indexed(&mut self) {
        self.missed.clear();
        self.missed.shrink_to_fit();
        self.missed_dropped = 0;
        // Recreating the inotify fd atomically drops all old watches (often >16,384) and
        // discards any stale IN_Q_OVERFLOW events in O(1) without flooding the 16,384-event
        // kernel queue with IN_IGNORED events (which previously caused an infinite rescan loop!).
        // Callers re-register DesktopDir watches right after via `register_desktop_watches`.
        // SAFETY: `inotify_init1` with valid flags.
        let fresh_raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fresh_raw >= 0 {
            // SAFETY: `fresh_raw` is a valid new fd.
            self.fd = unsafe { OwnedFd::from_raw_fd(fresh_raw) };
            self.wd_to_info.clear();
            self.path_to_wd.clear();
            self.wd_to_info.shrink_to_fit();
            self.path_to_wd.shrink_to_fit();
            return;
        }

        // Fallback if fd limit hit: remove watches while draining IN_IGNORED periodically.
        let to_rm: Vec<(i32, Rc<Path>)> = self
            .wd_to_info
            .iter()
            .filter(|(_, (_, k))| *k == WatchKind::IndexedDir)
            .map(|(&wd, (p, _))| (wd, p.clone()))
            .collect();
        for (i, (wd, p)) in to_rm.into_iter().enumerate() {
            // SAFETY: Valid inotify fd and wd.
            unsafe {
                libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
            }
            self.wd_to_info.remove(&wd);
            self.path_to_wd.remove(&p);
            if i & 255 == 255 {
                self.drain_events();
            }
        }
        self.drain_events();
        self.wd_to_info.shrink_to_fit();
        self.path_to_wd.shrink_to_fit();
    }

    fn is_excluded(&self, dir: &Path) -> bool {
        if self.excluded.is_empty() {
            return false;
        }
        let s = dir.to_string_lossy();
        self.excluded.iter().any(|ex| path_at_or_below(&s, ex))
    }

    fn note_missed(&mut self, dir: &Path) {
        if self.missed.len() < MAX_MISSED_WATCHES {
            self.missed.push_back(dir.to_path_buf());
        } else {
            self.missed_dropped += 1;
        }
    }

    fn try_watch(&mut self, dir: &Path, kind: WatchKind) -> Result<(), i32> {
        let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
            return Err(libc::EINVAL);
        };
        // SAFETY: Valid inotify fd and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_path.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        let shared: Rc<Path> = Rc::from(dir);
        self.wd_to_info.insert(wd, (Rc::clone(&shared), kind));
        self.path_to_wd.insert(shared, wd);
        Ok(())
    }

    fn add(&mut self, dir: &Path, kind: WatchKind) {
        if self.path_to_wd.contains_key(dir) {
            return;
        }
        if kind == WatchKind::IndexedDir {
            if self.is_excluded(dir) {
                return;
            }
            if self.wd_to_info.len() >= self.budget {
                self.note_missed(dir);
                return;
            }
        }
        match self.try_watch(dir, kind) {
            Ok(()) => {}
            Err(libc::ENOENT | libc::ENOTDIR) => {}
            // Out of kernel watches or memory: worth another try once something frees up.
            Err(libc::ENOSPC | libc::ENOMEM) if kind == WatchKind::IndexedDir => {
                self.note_missed(dir);
            }
            Err(_) if kind == WatchKind::IndexedDir => self.missed_dropped += 1,
            Err(_) => {}
        }
    }

    /// Re-try up to `max` remembered folders while the budget has room. Stops at the first
    /// kernel-limit failure (the next batch tries again), drops folders that are gone.
    fn retry_missed(&mut self, max: usize) {
        let mut tries = 0;
        while tries < max && self.wd_to_info.len() < self.budget {
            let Some(dir) = self.missed.pop_front() else {
                break;
            };
            tries += 1;
            if self.path_to_wd.contains_key(dir.as_path()) || self.is_excluded(&dir) {
                continue;
            }
            match self.try_watch(&dir, WatchKind::IndexedDir) {
                Ok(()) => {}
                Err(libc::ENOSPC | libc::ENOMEM) => {
                    self.missed.push_front(dir);
                    break;
                }
                Err(_) => {}
            }
        }
    }

    fn unwatched(&self) -> usize {
        self.missed.len() + self.missed_dropped
    }

    fn remove_wd(&mut self, wd: i32) {
        if let Some((p, _)) = self.wd_to_info.remove(&wd) {
            self.path_to_wd.remove(&p);
        }
    }

    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn count(&self) -> usize {
        self.wd_to_info.len()
    }
}

/// Live-index changes are persisted at most this often (and once more when idle / on exit).
/// 120 s avoids rewriting a multi-megabyte snapshot every few seconds during active disk writes
/// while still persisting cleanly on `Quit` / `SIGTERM` and after explicit rescans.
const SAVE_INTERVAL: Duration = Duration::from_secs(120);

/// Lower ONLY the calling background indexer thread's CPU niceness (`+10`) and Linux I/O
/// scheduling class (`IOPRIO_CLASS_IDLE`) so startup validation and rescans never compete with
/// login, games, browsers, or UI threads — especially on older dual/quad-core CPUs and SATA SSDs.
fn lower_indexer_thread_priority() {
    // SAFETY: `PRIO_PROCESS` with `who = 0` targets only the calling thread on Linux;
    // `SYS_ioprio_set` with `IOPRIO_WHO_PROCESS = 1, who = 0, IOPRIO_CLASS_IDLE = 3 << 13`
    // is a best-effort kernel hint (failure is harmless under restricted seccomp/containers).
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_IDLE_VAL: libc::c_long = 3 << 13;
        let _ = libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0 as libc::c_long,
            IOPRIO_CLASS_IDLE_VAL,
        );
    }
}

/// Remove orphaned legacy SQLite content cache files left behind by pre-Beta-3 installations
/// (`nfua-searchd-rs` stores everything in the compact `NFUAIDX1` `index.db` snapshot).
fn prune_legacy_content_cache(content_db: &Path) {
    let base = content_db.as_os_str().to_string_lossy();
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{base}{suffix}"));
        if p.exists() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// `poll(2)` timeout for the indexer loop: `-1` (sleep forever) while the index is clean,
/// otherwise the milliseconds left until the deferred save is due (at least 1 ms).
fn save_timeout_ms(index_dirty: bool, since_save: Duration) -> libc::c_int {
    if !index_dirty {
        return -1;
    }
    let left = SAVE_INTERVAL.saturating_sub(since_save).as_millis();
    left.clamp(1, SAVE_INTERVAL.as_millis()) as libc::c_int
}

fn build_config_file_watcher(spaths: &SearchPaths) -> Option<FileWatcher> {
    let mut targets = vec![spaths.config_file.clone()];
    let startup_cfg = startup_config_file();
    if startup_cfg.parent().map(Path::is_dir).unwrap_or(false) {
        targets.push(startup_cfg);
    }
    FileWatcher::new(&targets).ok()
}

/// Live changes held back while paused; past this one full reconcile on resume is cheaper.
const MAX_DEFERRED_OPS: usize = 4096;
/// Overflow-triggered full rescans run at most this often (write storms never loop).
const OVERFLOW_COOLDOWN: Duration = Duration::from_secs(120);
/// Without an inotify watch on the Game Mode state, re-check it this often while paused.
const GAMEMODE_RECHECK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reconcile {
    /// Validate against the disk, reusing unchanged content from the live index.
    Snapshot,
    /// Build from scratch.
    Rebuild,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeferredOp {
    /// inotify change: `(path, removed)`.
    Event(PathBuf, bool),
    /// A search hit that no longer exists on disk.
    Check(PathBuf),
    /// `rescan <path>` from IPC.
    Rescan(PathBuf),
}

/// Pending indexer work and its deadlines (no I/O here, so the scheduling is unit-testable).
#[derive(Debug)]
struct WorkState {
    index_dirty: bool,
    /// Last save attempt (a failed save keeps `index_dirty` and retries one interval later).
    last_save: Instant,
    save_failures: u64,
    save_error: Option<String>,
    reconcile: Option<Reconcile>,
    /// Earliest start of the queued reconcile (overflow cooldown); `None` = as soon as allowed.
    reconcile_not_before: Option<Instant>,
    reconcile_for_overflow: bool,
    last_overflow_scan: Option<Instant>,
    deferred: Vec<DeferredOp>,
    catalog_pending: bool,
}

impl WorkState {
    fn new(now: Instant) -> Self {
        Self {
            index_dirty: false,
            last_save: now,
            save_failures: 0,
            save_error: None,
            reconcile: None,
            reconcile_not_before: None,
            reconcile_for_overflow: false,
            last_overflow_scan: None,
            deferred: Vec::new(),
            catalog_pending: false,
        }
    }

    /// Queue a full reconcile that runs as soon as indexing is allowed (no cooldown).
    fn request_reconcile(&mut self, kind: Reconcile) {
        self.reconcile = Some(self.reconcile.map_or(kind, |k| k.max(kind)));
        self.reconcile_not_before = None;
        self.reconcile_for_overflow = false;
        // The walk sees the current disk state, so held-back events are covered by it.
        self.deferred.clear();
        self.deferred.shrink_to_fit();
    }

    /// The kernel event queue overflowed: changes were lost, so a reconcile is needed. It is
    /// rate-limited by [`OVERFLOW_COOLDOWN`] and kept pending (never dropped) until it runs.
    fn note_overflow(&mut self, now: Instant) {
        self.deferred.clear();
        self.deferred.shrink_to_fit();
        if self.reconcile.is_some() && self.reconcile_not_before.is_none() {
            return;
        }
        if self.reconcile.is_none() {
            self.reconcile = Some(Reconcile::Snapshot);
            self.reconcile_for_overflow = true;
        }
        self.reconcile_not_before = self
            .last_overflow_scan
            .map(|t| t + OVERFLOW_COOLDOWN)
            .filter(|&t| t > now);
    }

    /// Hold a live change back while paused (bounded; overflow turns into one reconcile).
    fn defer(&mut self, op: DeferredOp) {
        if self.reconcile.is_some() {
            return;
        }
        if self.deferred.len() >= MAX_DEFERRED_OPS {
            self.request_reconcile(Reconcile::Snapshot);
            return;
        }
        if !self.deferred.contains(&op) || self.deferred.len() < 64 {
            self.deferred.push(op);
        }
    }

    fn reconcile_due(&self, now: Instant) -> Option<Reconcile> {
        self.reconcile
            .filter(|_| self.reconcile_not_before.is_none_or(|t| now >= t))
    }

    fn reconcile_started(&mut self, now: Instant) {
        if self.reconcile_for_overflow {
            self.last_overflow_scan = Some(now);
        }
        self.reconcile = None;
        self.reconcile_not_before = None;
        self.reconcile_for_overflow = false;
        self.deferred.clear();
        self.deferred.shrink_to_fit();
    }

    fn save_due(&self, now: Instant) -> bool {
        self.index_dirty && now.saturating_duration_since(self.last_save) >= SAVE_INTERVAL
    }

    fn record_save(&mut self, res: &std::io::Result<()>, now: Instant) {
        self.last_save = now;
        match res {
            Ok(()) => {
                self.index_dirty = false;
                self.save_error = None;
            }
            Err(e) => {
                // Stay dirty so the save is retried one interval later.
                self.index_dirty = true;
                self.save_failures += 1;
                self.save_error = Some(e.to_string());
            }
        }
    }

    /// `poll(2)` timeout: `-1` (no timer at all) while there is nothing to do or everything
    /// is paused; otherwise the time until the earliest deadline, never 0 (no busy loop).
    fn poll_timeout_ms(&self, now: Instant, paused: bool, pause_recheck: Option<Duration>) -> libc::c_int {
        if paused {
            return pause_recheck
                .map(|d| d.as_millis().clamp(1, i32::MAX as u128) as libc::c_int)
                .unwrap_or(-1);
        }
        let mut wait: Option<Duration> = None;
        let mut sooner = |d: Duration| wait = Some(wait.map_or(d, |w| w.min(d)));
        if self.index_dirty {
            sooner(Duration::from_millis(
                save_timeout_ms(true, now.saturating_duration_since(self.last_save)) as u64,
            ));
        }
        if self.reconcile.is_some() {
            sooner(
                self.reconcile_not_before
                    .map_or(Duration::ZERO, |t| t.saturating_duration_since(now)),
            );
        }
        if !self.deferred.is_empty() || self.catalog_pending {
            sooner(Duration::ZERO);
        }
        match wait {
            None => -1,
            Some(d) => d.as_millis().clamp(1, i32::MAX as u128) as libc::c_int,
        }
    }
}

/// Pause reason to show once a batch of work is done: high CPU load only slowed that work
/// down and nothing is held back for it, so it must not stick on an idle indexer (there is no
/// timer to clear it later).
fn settled_auto_pause(reason: &'static str) -> &'static str {
    if reason == "cpu" {
        ""
    } else {
        reason
    }
}

fn build_gamemode_watcher(runtime_dir: &Path) -> Option<FileWatcher> {
    let gm = runtime_dir.join("nfua").join("gamemode");
    FileWatcher::new(&[gm.join("sched.json"), gm.join("state.json")]).ok()
}

/// What `status.json` shows; the file is rewritten only when this changes (no disk churn
/// per held-back event while a game runs).
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusSig {
    state: String,
    watches: usize,
    unwatched: usize,
    events: u64,
    deferred: usize,
    reconcile_pending: bool,
    save_failures: u64,
}

/// The indexer thread: owns the inotify table, the throttle and all pending work.
struct Indexer {
    shared: Arc<SharedState>,
    watches: Option<WatchTable>,
    throttle: SysThrottle,
    work: WorkState,
    /// Cached Game Mode state (refreshed on its inotify events, or every wake without one).
    gm_active: bool,
    last_status: Option<StatusSig>,
}

impl Indexer {
    fn refresh_gamemode(&mut self) {
        self.gm_active = SysThrottle::read_gamemode_active(&self.shared.spaths.runtime_dir);
    }

    /// Hard pause reason: manual pause or Game Mode (with `pause.fullscreen` on). While set,
    /// live events, targeted rescans, reconciles and snapshot saves all wait.
    fn hard_pause(&self) -> Option<&'static str> {
        if self.shared.manual_pause.load(Ordering::SeqCst) || read_lock(&self.shared.status).paused {
            Some("manual")
        } else if self.gm_active && read_lock(&self.shared.cfg).pause_fullscreen {
            Some("fullscreen")
        } else {
            None
        }
    }

    fn register_desktop_watches(&mut self) {
        if let Some(ref mut wt) = self.watches {
            for app_dir in catalog::app_dirs() {
                if app_dir.is_dir() {
                    wt.add(&app_dir, WatchKind::DesktopDir);
                }
            }
        }
    }

    /// Refresh the shared status from the indexer's own state; rewrite `status.json` only
    /// when something a reader cares about changed.
    fn publish_status(&mut self, busy: Option<&str>) {
        let hard = self.hard_pause();
        let sig = {
            let mut st = write_lock(&self.shared.status);
            if hard == Some("fullscreen") {
                st.auto_pause = "fullscreen";
            } else if st.auto_pause == "fullscreen" && !self.gm_active {
                // Game Mode ended: drop the stale reason even if the throttle has not
                // sampled since (nothing else may run for a while).
                st.auto_pause = match self.throttle.auto_pause_reason {
                    "fullscreen" => "",
                    other => other,
                };
            }
            st.state = if hard.is_some() || st.paused || !st.auto_pause.is_empty() {
                "paused".into()
            } else {
                busy.unwrap_or("idle").into()
            };
            if let Some(ref wt) = self.watches {
                st.watches = wt.count();
                st.watch_budget = wt.budget;
                st.unwatched = wt.unwatched();
            }
            st.deferred = self.work.deferred.len();
            st.reconcile_pending = self.work.reconcile.is_some();
            st.save_error = self.work.save_error.clone();
            st.save_failures = self.work.save_failures;
            StatusSig {
                state: st.state.clone(),
                watches: st.watches,
                unwatched: st.unwatched,
                events: st.events,
                // While paused the held-back count changes with every event: not worth a write.
                deferred: if hard.is_some() { 0 } else { st.deferred },
                reconcile_pending: st.reconcile_pending,
                save_failures: st.save_failures,
            }
        };
        if self.last_status.as_ref() != Some(&sig) {
            self.last_status = Some(sig);
            self.shared.write_status_file();
        }
    }

    fn save_now(&mut self) {
        let res = {
            let idx_r = read_lock(&self.shared.index);
            idx_r.save_to_disk(&self.shared.spaths.index_db)
        };
        if let Err(ref e) = res {
            eprintln!("nfua-searchd-rs: saving the index failed (will retry): {e}");
        }
        self.work.record_save(&res, Instant::now());
        // Hand the save's and the event burst's freed scratch pages back to the OS.
        trim_heap();
    }

    /// First pass after start: publish the on-disk snapshot at once (queries work within
    /// milliseconds), then validate it against the disk unless indexing is paused.
    fn startup_scan(&mut self) {
        let limits = IndexLimits::from_config(&read_lock(&self.shared.cfg));
        if let Some(prev) = SearchIndex::load_from_disk_within(&self.shared.spaths.index_db, limits) {
            *write_lock(&self.shared.index) = prev;
            self.register_desktop_watches();
        }
        if self.hard_pause().is_some() {
            self.work.request_reconcile(Reconcile::Snapshot);
            self.publish_status(None);
            return;
        }
        self.full_scan(true);
    }

    /// Full walk of every root. `use_snapshot` reuses unchanged content from the live index.
    /// The old and the new index are both alive during the walk and share one byte budget;
    /// if they do not fit together, the old copy is released and the walk runs alone.
    fn full_scan(&mut self, use_snapshot: bool) {
        let shared = Arc::clone(&self.shared);
        let cfg_snap = read_lock(&shared.cfg).clone();
        self.throttle
            .set_pause_policy(cfg_snap.pause_fullscreen, cfg_snap.pause_cpu_percent);
        let pre_delay = self.throttle.sample_delay();
        write_lock(&shared.status).auto_pause = self.throttle.auto_pause_reason;
        self.publish_status(Some("indexing"));
        if self.throttle.hard_paused() {
            self.throttle.wait_while_paused(Some(&STOP_FLAG));
        } else if !pre_delay.is_zero() && !STOP_FLAG.load(Ordering::SeqCst) {
            std::thread::sleep(pre_delay);
        }

        let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
        let limits = IndexLimits::from_config(&cfg_snap);
        let mut fresh = SearchIndex::with_limits(limits);
        let mut dirs;
        let shares_budget;
        {
            let idx_r = read_lock(&shared.index);
            if use_snapshot && !idx_r.entries.is_empty() {
                // Hold a read lock while validating so queries continue with zero cloning.
                shares_budget = true;
                dirs = fresh.sync_from_snapshot(
                    &idx_r,
                    &cfg_snap,
                    &excluder,
                    Some(&mut self.throttle),
                    Some(&STOP_FLAG),
                );
            } else {
                // The old index keeps answering queries until the new one is ready: count it.
                let live = idx_r.heap_bytes();
                drop(idx_r);
                shares_budget = live > 0;
                fresh.set_reserved_bytes(live);
                dirs = fresh.full_build_throttled(
                    &cfg_snap,
                    &excluder,
                    &mut self.throttle,
                    Some(&STOP_FLAG),
                );
            }
        }
        if STOP_FLAG.load(Ordering::SeqCst) {
            // Interrupted by SIGTERM/Quit mid-scan: keep the existing on-disk snapshot intact.
            return;
        }
        if shares_budget && fresh.budget_stop == Some(BudgetStop::Bytes) {
            // Old and new copies do not fit in the budget together: release the old one and
            // walk again alone (queries see an empty index until this walk is done).
            drop(fresh);
            let old = std::mem::take(&mut *write_lock(&shared.index));
            drop(old);
            mutex_lock(&shared.snip_cache).clear();
            trim_heap();
            fresh = SearchIndex::with_limits(limits);
            dirs = fresh.full_build_throttled(
                &cfg_snap,
                &excluder,
                &mut self.throttle,
                Some(&STOP_FLAG),
            );
            if STOP_FLAG.load(Ordering::SeqCst) {
                return;
            }
        }
        // Once published, the old copy is gone: live inserts get the whole budget.
        fresh.set_reserved_bytes(0);
        let save_res = fresh.save_to_disk(&shared.spaths.index_db);
        if save_res.is_ok() {
            prune_legacy_content_cache(&shared.spaths.content_db);
        } else if let Err(ref e) = save_res {
            eprintln!("nfua-searchd-rs: saving the index failed (will retry): {e}");
        }
        self.work.record_save(&save_res, Instant::now());

        // Network roots and network mounts are never watched (an offline share must not
        // stall `inotify_add_watch`, and the kernel reports nothing useful for them anyway).
        let mut excluded: Vec<String> = fresh
            .roots
            .iter()
            .filter(|r| r.network)
            .map(|r| r.path.clone())
            .collect();
        excluded.extend(MountTable::load().network_mountpoints());

        let old = std::mem::replace(&mut *write_lock(&shared.index), fresh);
        drop(old);
        mutex_lock(&shared.snip_cache).clear();

        if cfg_snap.watch_enabled {
            if let Some(ref mut wt) = self.watches {
                wt.budget = cfg_snap.effective_watch_budget();
                wt.clear_indexed();
                wt.excluded = excluded;
                for d in &dirs {
                    wt.add(d, WatchKind::IndexedDir);
                }
            }
        }
        drop(dirs);
        self.register_desktop_watches();
        write_lock(&shared.status).auto_pause = settled_auto_pause(self.throttle.auto_pause_reason);
        self.publish_status(None);
        trim_heap();
    }

    /// `rescan <path>`: re-walk one indexed folder. Never touches pseudo filesystems or a
    /// network path outside an opted-in network root.
    fn targeted_rescan(&mut self, target: PathBuf) {
        let shared = Arc::clone(&self.shared);
        let res = safe_resolve(&target, &MountTable::load());
        match res.class {
            MountClass::Pseudo => return,
            MountClass::Network => {
                let t = target.to_string_lossy();
                let inside_network_root = read_lock(&shared.index)
                    .roots
                    .iter()
                    .any(|r| r.network && path_at_or_below(&t, &r.path));
                if !inside_network_root {
                    return;
                }
            }
            MountClass::Local => {}
        }
        let cfg_snap = read_lock(&shared.cfg).clone();
        let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
        // Lock-free subtree crawl & pdftotext/unzip extraction outside write_lock!
        let plan = read_lock(&shared.index).prepare_rescan_plan(&target);
        let Some(plan) = plan else {
            // Not inside an indexed folder: fall back to a full reconcile.
            self.work.request_reconcile(Reconcile::Snapshot);
            return;
        };
        let done = plan.execute(&cfg_snap, &excluder);
        let dirs = write_lock(&shared.index).commit_rescan(done);
        match dirs {
            Some(dirs) => {
                self.work.index_dirty = true;
                if cfg_snap.watch_enabled {
                    if let Some(ref mut wt) = self.watches {
                        for d in &dirs {
                            wt.add(d, WatchKind::IndexedDir);
                        }
                    }
                }
                self.save_now();
                self.publish_status(None);
            }
            None => self.work.request_reconcile(Reconcile::Snapshot),
        }
    }

    /// Apply live changes (inotify events, stale-hit checks, targeted rescans). Stat and
    /// extraction run with no lock; the commit is one short write lock. Prepared inserts are
    /// bounded by the budget room left in the index.
    fn apply_ops(&mut self, ops: Vec<DeferredOp>) {
        if ops.is_empty() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let count = ops.len() as u64;
        let mut changes: Vec<DeferredOp> = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                DeferredOp::Rescan(t) => self.targeted_rescan(t),
                other => changes.push(other),
            }
        }
        if !changes.is_empty() {
            let cfg_snap = read_lock(&shared.cfg).clone();
            let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
            // Phase 1: look up parents quickly under a shared read lock.
            let (parent_infos, mut room): (Vec<Option<UpsertParentInfo>>, _) = {
                let idx_r = read_lock(&shared.index);
                let infos = changes
                    .iter()
                    .map(|op| match op {
                        DeferredOp::Event(_, true) => None,
                        DeferredOp::Event(p, false) | DeferredOp::Check(p) => {
                            idx_r.lookup_upsert_parent(p)
                        }
                        DeferredOp::Rescan(_) => None,
                    })
                    .collect();
                (infos, idx_r.room())
            };
            // Phase 2: stat, subtree walks, .nosearch/depth checks and extraction with no lock.
            let table = MountTable::load();
            let mut prepared: Vec<PreparedUpsert> = Vec::with_capacity(changes.len());
            for (op, pinfo) in changes.into_iter().zip(parent_infos) {
                let up = match (op, pinfo) {
                    (DeferredOp::Event(path, true), _) => PreparedUpsert::Remove(path),
                    (DeferredOp::Event(path, false) | DeferredOp::Check(path), Some(mut info)) => {
                        info.room = room;
                        prepare_single_upsert(&path, &info, &cfg_snap, &excluder)
                    }
                    (DeferredOp::Check(path), None) => {
                        let p = path.to_string_lossy();
                        if table.is_local(&p) && fs::symlink_metadata(&path).is_err() {
                            PreparedUpsert::Remove(path)
                        } else {
                            PreparedUpsert::Ignore
                        }
                    }
                    _ => PreparedUpsert::Ignore,
                };
                let (n, bytes) = up.cost();
                room.take(n, bytes);
                if !matches!(up, PreparedUpsert::Ignore) {
                    prepared.push(up);
                }
            }
            // Phase 3: commit in-memory mutations quickly under write_lock.
            let mut new_dirs = Vec::new();
            let needs_compaction = {
                let mut idx_w = write_lock(&shared.index);
                for up in prepared.drain(..) {
                    new_dirs.extend(idx_w.commit_prepared_upsert(up));
                }
                // Over budget with many removed-file slots: a reconcile reclaims them.
                idx_w.truncated && idx_w.dead_entries().saturating_mul(4) >= idx_w.entries.len()
            };
            if cfg_snap.watch_enabled {
                if let Some(ref mut wt) = self.watches {
                    for d in &new_dirs {
                        wt.add(d, WatchKind::IndexedDir);
                    }
                }
            }
            if needs_compaction {
                self.work.note_overflow(Instant::now());
            }
            self.work.index_dirty = true;
            // Back off gently under high CPU load or battery discharging.
            self.throttle
                .set_pause_policy(cfg_snap.pause_fullscreen, cfg_snap.pause_cpu_percent);
            let delay = self.throttle.sample_delay();
            write_lock(&shared.status).auto_pause = self.throttle.auto_pause_reason;
            if !delay.is_zero() && !self.throttle.hard_paused() {
                std::thread::sleep(delay);
            }
            write_lock(&shared.status).auto_pause =
                settled_auto_pause(self.throttle.auto_pause_reason);
        }
        if let Some(ref mut wt) = self.watches {
            wt.retry_missed(WATCH_RETRY_PER_BATCH);
        }
        write_lock(&shared.status).events += count;
    }

    /// Everything that may run only while not paused, in deadline order.
    fn maintenance(&mut self) {
        if self.hard_pause().is_some() {
            return;
        }
        let now = Instant::now();
        if self.work.catalog_pending {
            self.work.catalog_pending = false;
            write_lock(&self.shared.catalog).reload();
        }
        if let Some(kind) = self.work.reconcile_due(now) {
            self.work.reconcile_started(now);
            self.full_scan(kind == Reconcile::Snapshot);
        } else if !self.work.deferred.is_empty() {
            let ops = std::mem::take(&mut self.work.deferred);
            self.apply_ops(ops);
        }
        if self.work.save_due(Instant::now()) {
            self.save_now();
        }
    }

    /// Read every queued inotify event: returns `(changes, desktop_changed, overflowed)`.
    fn read_watch_events(&mut self, ev_buf: &mut [u8]) -> (Vec<DeferredOp>, bool, bool) {
        let mut changes = Vec::new();
        let mut reload_catalog = false;
        let mut overflowed = false;
        let Some(ref mut wt) = self.watches else {
            return (changes, false, false);
        };
        loop {
            // SAFETY: Valid non-blocking inotify fd and buffer.
            let n = unsafe { libc::read(wt.as_raw_fd(), ev_buf.as_mut_ptr().cast(), ev_buf.len()) };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let mut off = 0usize;
            let hdr_sz = std::mem::size_of::<libc::inotify_event>();
            while off + hdr_sz <= total {
                // SAFETY: Reading kernel-formatted `inotify_event`.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(ev_buf.as_ptr().add(off).cast()) };
                let name_start = off + hdr_sz;
                let name_end = (name_start + ev.len as usize).min(total);
                off = name_end;

                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    overflowed = true;
                    continue;
                }
                let Some((dir, kind)) = wt.wd_to_info.get(&ev.wd).cloned() else {
                    continue;
                };
                if ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    wt.remove_wd(ev.wd);
                    continue;
                }
                let raw_name = &ev_buf[name_start..name_end];
                let trimmed = raw_name.split(|&b| b == 0).next().unwrap_or(&[]);
                // Skip non-UTF-8 filenames cleanly
                let Ok(name_str) = std::str::from_utf8(trimmed) else {
                    continue;
                };
                match kind {
                    WatchKind::DesktopDir => {
                        if name_str.ends_with(".desktop") || name_str.is_empty() {
                            reload_catalog = true;
                        }
                    }
                    WatchKind::IndexedDir => {
                        if !name_str.is_empty() {
                            let removed = ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0;
                            changes.push(DeferredOp::Event(dir.join(name_str), removed));
                        }
                    }
                }
            }
        }
        (changes, reload_catalog, overflowed)
    }
}

fn run_indexer_loop(shared: Arc<SharedState>, cmd_r: OwnedFd) {
    lower_indexer_thread_priority();
    let budget = read_lock(&shared.cfg).effective_watch_budget();
    let mut cfg_watcher = build_config_file_watcher(&shared.spaths);
    let mut gm_watcher = build_gamemode_watcher(&shared.spaths.runtime_dir);
    let mut ix = Indexer {
        watches: WatchTable::new(budget).ok(),
        throttle: SysThrottle::new()
            .with_runtime_dir(shared.spaths.runtime_dir.clone())
            .with_manual_flag(Arc::clone(&shared.manual_pause)),
        work: WorkState::new(Instant::now()),
        gm_active: false,
        last_status: None,
        shared: Arc::clone(&shared),
    };
    ix.refresh_gamemode();
    ix.startup_scan();

    let mut ev_buf = [0u8; 32768];
    while !STOP_FLAG.load(Ordering::SeqCst) {
        let mut pfds = vec![libc::pollfd {
            fd: cmd_r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let slot = |fd: Option<RawFd>, pfds: &mut Vec<libc::pollfd>| {
            fd.map(|fd| {
                pfds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                pfds.len() - 1
            })
        };
        // While paused the directory events stay queued in the kernel (zero wakeups during a
        // game); a queue overflow there turns into one reconcile on resume.
        let pause = ix.hard_pause();
        let ino_fd = ix.watches.as_ref().map(WatchTable::as_raw_fd).filter(|_| pause.is_none());
        let ino_idx = slot(ino_fd, &mut pfds);
        let cfg_idx = slot(cfg_watcher.as_ref().map(FileWatcher::as_raw_fd), &mut pfds);
        let gm_idx = slot(gm_watcher.as_ref().map(FileWatcher::as_raw_fd), &mut pfds);

        // Sleep completely in kernel poll(2): no timer at all while clean and idle or while
        // paused (Game Mode ends are seen through inotify); otherwise the nearest deadline.
        let recheck = (pause == Some("fullscreen") && gm_watcher.is_none()).then_some(GAMEMODE_RECHECK);
        let timeout_ms = ix.work.poll_timeout_ms(Instant::now(), pause.is_some(), recheck);
        // SAFETY: Valid `pollfd` slice.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let ready = |i: Option<usize>| i.is_some_and(|i| pfds[i].revents & libc::POLLIN != 0);

        // 0. Game Mode state: its inotify watch wakes us when it changes; re-read it on every
        // wake anyway (two tiny reads) so a watch that could not be armed is never fatal.
        if ready(gm_idx) {
            if let Some(ref mut gw) = gm_watcher {
                let _ = gw.drain_changes();
            }
        }
        ix.refresh_gamemode();

        // 1. Drain control commands
        if pfds[0].revents & libc::POLLIN != 0 {
            drain_pipe(cmd_r.as_raw_fd());
            let cmds: Vec<WatcherCmd> = std::mem::take(&mut *mutex_lock(&shared.cmd_queue));
            let mut checks: Vec<DeferredOp> = Vec::new();
            for cmd in cmds {
                match cmd {
                    WatcherCmd::Quit => {
                        if ix.work.index_dirty {
                            ix.save_now();
                        }
                        return;
                    }
                    WatcherCmd::Pause(on) => {
                        shared.manual_pause.store(on, Ordering::SeqCst);
                        write_lock(&shared.status).paused = on;
                    }
                    WatcherCmd::Rescan(Some(target)) => {
                        if ix.hard_pause().is_some() {
                            ix.work.defer(DeferredOp::Rescan(target));
                        } else {
                            ix.targeted_rescan(target);
                        }
                    }
                    WatcherCmd::Rescan(None) => ix.work.request_reconcile(Reconcile::Snapshot),
                    WatcherCmd::Rebuild => ix.work.request_reconcile(Reconcile::Rebuild),
                    WatcherCmd::Reload => {
                        cfg_watcher = build_config_file_watcher(&shared.spaths);
                        ix.work.request_reconcile(Reconcile::Snapshot);
                    }
                    WatcherCmd::Check(path) => {
                        if ix.hard_pause().is_some() {
                            ix.work.defer(DeferredOp::Check(path));
                        } else {
                            checks.push(DeferredOp::Check(path));
                        }
                    }
                }
            }
            // Stale search hits arrive in bursts: one batch, one commit.
            ix.apply_ops(checks);
        }

        // 2. Drain config.json + NFUA Startup profile changes via nfua_common_rs::inotify::FileWatcher
        if ready(cfg_idx) {
            let changed = cfg_watcher
                .as_mut()
                .map(FileWatcher::drain_changes)
                .unwrap_or_default();
            if !changed.is_empty() {
                *write_lock(&shared.cfg) = SearchConfig::load(&shared.spaths.config_file);
                ix.work.catalog_pending = true;
                ix.work.request_reconcile(Reconcile::Snapshot);
            }
        }

        // 3. Directory inotify events: applied live, or held back (bounded) if a pause began
        // in this very wake.
        if ready(ino_idx) {
            let (changes, desktop_changed, overflowed) = ix.read_watch_events(&mut ev_buf);
            if desktop_changed {
                ix.work.catalog_pending = true;
            }
            if overflowed {
                ix.work.note_overflow(Instant::now());
            } else if ix.hard_pause().is_some() {
                for op in changes {
                    ix.work.defer(op);
                }
            } else {
                if ix.work.catalog_pending {
                    ix.work.catalog_pending = false;
                    write_lock(&shared.catalog).reload();
                }
                ix.apply_ops(changes);
            }
        }

        // 4. Deadline work (reconcile, held-back changes, deferred save) when not paused.
        ix.maintenance();
        ix.publish_status(None);
    }
    // Stopped by a signal between polls (the Quit command was never drained): still persist
    // pending live-index changes so they survive the restart.
    if ix.work.index_dirty {
        ix.save_now();
    }
}

fn send_json_line(stream: &mut UnixStream, obj: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_string(obj).unwrap_or_else(|_| "{}".into());
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

/// One streamed `find` line: `{"id":…,"ok":true,"batch":[…]}` from pre-serialized items.
fn find_batch_line(rid_json: &str, items: &[String]) -> String {
    let body: usize = items.iter().map(|i| i.len() + 1).sum();
    let mut line = String::with_capacity(body + rid_json.len() + 32);
    line.push_str("{\"id\":");
    line.push_str(rid_json);
    line.push_str(",\"ok\":true,\"batch\":[");
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        line.push_str(it);
    }
    line.push_str("]}\n");
    line
}

/// Handle one request. `None` means the client connection is broken (a streamed write
/// failed) and must be closed without another reply.
fn dispatch_op(
    shared: &SharedState,
    req: &Value,
    stream: &mut UnixStream,
) -> Option<Value> {
    let op = req
        .get("op")
        .or_else(|| req.get("cmd"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let rid = req.get("id").cloned().unwrap_or(Value::Null);

    match op {
        "search" | "query" => Some(shared.run_search_request(req)),
        "ping" => {
            let snap = theme::current_theme();
            let mut out = json!({
                "version": VERSION,
                "pid": std::process::id(),
                "theme_settings_window": snap.apps_mode.as_str(),
            });
            if let Some(m) = out.as_object_mut() {
                for (k, v) in theme::status_fields(ThemeTarget::Shell) {
                    m.insert(k, v);
                }
            }
            Some(out)
        }
        "home" => {
            let idx = read_lock(&shared.index);
            let catalog = read_lock(&shared.catalog);
            let usage = mutex_lock(&shared.usage);
            let cfg = read_lock(&shared.cfg);
            Some(query::execute_home(&idx, &catalog, &usage, &cfg))
        }
        "opened" => {
            let key = req.get("key").and_then(Value::as_str).unwrap_or("");
            let name = req.get("name").and_then(Value::as_str).unwrap_or("");
            let q: String = req
                .get("q")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
            let hist = read_lock(&shared.cfg).history;
            if hist
                && !key.is_empty()
                && !key.starts_with("web:")
                && !key.starts_with("calc:")
                && !key.starts_with("color:")
                && !key.starts_with("cmd:")
                && !key.starts_with("url:")
            {
                mutex_lock(&shared.usage).opened(key, name, &q);
            }
            Some(json!({}))
        }
        "find" => {
            let q = req.get("q").and_then(Value::as_str).unwrap_or("");
            let base = req.get("base").and_then(Value::as_str).unwrap_or("");
            let contents = req
                .get("contents")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let hidden = req.get("hidden").and_then(Value::as_bool).unwrap_or(false);
            let limit = req
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(FIND_DEFAULT_RESULTS, |v| v.min(FIND_MAX_RESULTS as u64) as usize);
            let lim = query::FindLimits {
                max_results: limit,
                max_scanned: FIND_MAX_SCANNED,
                max_bytes: FIND_MAX_BYTES,
                deadline: Instant::now() + FIND_MAX_TIME,
            };
            // Everything is built and serialized under the read guard, which is released
            // before the first byte goes to the socket: a slow reader can never hold up the
            // indexer's commits.
            let found = {
                let idx = read_lock(&shared.index);
                query::execute_find(&idx, q, base, contents, hidden, &lim)
            };
            match found {
                Ok(found) => {
                    let rid_json = serde_json::to_string(&rid).unwrap_or_else(|_| "null".into());
                    for chunk in found.items.chunks(FIND_BATCH) {
                        let line = find_batch_line(&rid_json, chunk);
                        if stream.write_all(line.as_bytes()).is_err() {
                            // Client gone or stalled past the write timeout: stop at once.
                            return None;
                        }
                    }
                    Some(json!({
                        "done": true,
                        "count": found.items.len(),
                        "truncated": found.truncated,
                    }))
                }
                Err(why) => Some(json!({"ok": false, "error": "not_covered", "why": why})),
            }
        }
        "covers" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let idx = read_lock(&shared.index);
            match query::check_covers(&idx, path) {
                Ok((location, content, _)) => Some(json!({
                    "covered": true,
                    "location": location,
                    "content": content,
                })),
                Err(why) => Some(json!({"covered": false, "why": why})),
            }
        }
        "status" => Some(shared.status_response_json()),
        "snippet" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let q = req.get("q").and_then(Value::as_str).unwrap_or("");
            // Copy what is needed and release the locks before reading the file (it may sit
            // on a slow or opted-in network disk).
            let (src, cap, cache_limit) = {
                let idx = read_lock(&shared.index);
                let cfg = read_lock(&shared.cfg);
                (
                    query::snippet_source(&idx, path),
                    query::snippet_byte_cap(&cfg),
                    cfg.snippet_cache_limit(),
                )
            };
            let Some(src) = src else {
                return Some(json!({"lines": Vec::<String>::new()}));
            };
            let ck = (path.to_string(), q.to_string(), src.mtime, src.size);
            if let Some(hit) = mutex_lock(&shared.snip_cache).get(&ck).cloned() {
                return Some(json!({"lines": hit}));
            }
            let lines = query::snippet_from_file(path, &src.name, cap, q);
            let mut sc = mutex_lock(&shared.snip_cache);
            if sc.len() >= cache_limit {
                sc.clear();
            }
            sc.insert(ck, lines.clone());
            Some(json!({"lines": lines}))
        }
        "pause" => {
            let on = req.get("on").and_then(Value::as_bool).unwrap_or(true);
            // Visible at once to a crawl in progress and to `status`; the indexer loop
            // settles the rest when it handles the command.
            shared.manual_pause.store(on, Ordering::SeqCst);
            {
                let mut st = write_lock(&shared.status);
                st.paused = on;
                if on {
                    st.state = "paused".into();
                }
            }
            shared.send_cmd(WatcherCmd::Pause(on));
            Some(json!({"sent": true}))
        }
        "rescan" | "reindex" => {
            let target = req
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            shared.send_cmd(WatcherCmd::Rescan(target));
            Some(json!({"sent": true}))
        }
        "rebuild" => {
            shared.send_cmd(WatcherCmd::Rebuild);
            Some(json!({"sent": true}))
        }
        "reload" => {
            // Reload config & catalog synchronously so config_error and catalog reflect disk immediately.
            let next_cfg = SearchConfig::load(&shared.spaths.config_file);
            let err = next_cfg.last_error.clone();
            *write_lock(&shared.cfg) = next_cfg;
            write_lock(&shared.catalog).reload();
            shared.send_cmd(WatcherCmd::Reload);
            Some(json!({"sent": true, "config_error": err}))
        }
        "forget" => {
            let key = req.get("key").and_then(Value::as_str);
            let query_s = req.get("query").and_then(Value::as_str);
            mutex_lock(&shared.usage).forget(key, query_s);
            Some(json!({}))
        }
        "clear_history" => {
            mutex_lock(&shared.usage).clear();
            Some(json!({}))
        }
        "power_exec" => {
            let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
            let target = req.get("target").and_then(Value::as_str).unwrap_or("");
            let dry = req
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rep = power_cmd::execute_power_command(kind, target, None, dry);
            Some(json!({
                "ok": rep.ok,
                "dry_run": rep.dry_run,
                "applied": rep.applied,
                "message": rep.message,
            }))
        }
        "quit" => {
            STOP_FLAG.store(true, Ordering::SeqCst);
            shared.send_cmd(WatcherCmd::Quit);
            poke_pipe(shared.accept_wake_fd);
            Some(json!({}))
        }
        _ => Some(json!({"ok": false, "error": "unknown_op"})),
    }
}

fn handle_plain_text_command(shared: &SharedState, line: &str, stream: &mut UnixStream) -> bool {
    if line == "PING" {
        let _ = stream.write_all(b"PONG\n");
        let _ = stream.flush();
        return true;
    }
    if line == "QUIT" {
        STOP_FLAG.store(true, Ordering::SeqCst);
        shared.send_cmd(WatcherCmd::Quit);
        poke_pipe(shared.accept_wake_fd);
        let _ = stream.write_all(b"OK\n");
        let _ = stream.flush();
        return true;
    }
    if line == "STATUS" {
        let mut st = shared.status_response_json();
        if let Some(m) = st.as_object_mut() {
            m.insert("ok".into(), Value::Bool(true));
        }
        let _ = send_json_line(stream, &st);
        return true;
    }
    if line == "REINDEX" || line.starts_with("REINDEX ") {
        let target = line
            .strip_prefix("REINDEX ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        shared.send_cmd(WatcherCmd::Rescan(target));
        let _ = send_json_line(stream, &json!({"ok": true, "sent": true}));
        return true;
    }
    if line == "QUERY" || line.starts_with("QUERY ") {
        let q = line.strip_prefix("QUERY").unwrap_or("").trim();
        let mut res = shared.run_search_request(&json!({"op": "search", "q": q}));
        if let Some(m) = res.as_object_mut() {
            m.insert("ok".into(), Value::Bool(true));
        }
        let _ = send_json_line(stream, &res);
        return true;
    }
    false
}

fn handle_client(shared: Arc<SharedState>, mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(CLIENT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 65536];

    while !STOP_FLAG.load(Ordering::SeqCst) {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > (1 << 20) && !buf.contains(&b'\n') {
            break;
        }

        let mut lines = Vec::new();
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let s = String::from_utf8_lossy(&line[..line.len() - 1])
                .trim()
                .to_string();
            if !s.is_empty() {
                lines.push(s);
            }
        }

        let mut reqs = Vec::new();
        for line in lines {
            if handle_plain_text_command(&shared, &line, &mut stream) {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(v) if v.is_object() => reqs.push(v),
                _ => {
                    let _ = send_json_line(&mut stream, &json!({"ok": false, "error": "bad_json"}));
                }
            }
        }

        // Request superseding: if multiple searches arrived in one burst, only execute the newest.
        let is_search_req = |r: &Value| {
            matches!(
                r.get("op").or_else(|| r.get("cmd")).and_then(Value::as_str),
                Some("search" | "query")
            )
        };
        let last_search = reqs.iter().rposition(is_search_req);

        for (i, req) in reqs.iter().enumerate() {
            let rid = req.get("id").cloned().unwrap_or(Value::Null);
            if is_search_req(req) && Some(i) != last_search {
                let _ = send_json_line(
                    &mut stream,
                    &json!({"id": rid, "ok": true, "superseded": true}),
                );
                continue;
            }
            let Some(mut out) = dispatch_op(&shared, req, &mut stream) else {
                return;
            };
            if let Some(m) = out.as_object_mut() {
                m.insert("id".into(), rid);
                m.entry("ok".to_string()).or_insert(Value::Bool(true));
            }
            if send_json_line(&mut stream, &out).is_err() {
                return;
            }
        }
    }
    trim_heap();
}

/// Remove snapshot temp files an earlier run left behind (it was stopped mid-save). Only
/// called while holding the instance lock, so no other writer can own them.
fn remove_stale_snapshot_temps(index_db: &Path) {
    let (Some(dir), Some(name)) = (index_db.parent(), index_db.file_name()) else {
        return;
    };
    let prefix = format!("{}.tmp.", name.to_string_lossy());
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let is_tmp = e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix));
        if is_tmp && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Run a single full indexing pass + write `status.json` and exit (`--once` mode).
pub fn run_once() -> i32 {
    tune_allocator();
    let spaths = SearchPaths::resolve();
    let _ = paths::create_dir_0700(&spaths.cache_dir);
    let _ = paths::create_dir_0700(&spaths.data_dir);
    let _ = paths::create_dir_0700(&spaths.runtime_dir);
    let cfg = SearchConfig::load(&spaths.config_file);
    let excluder = Excluder::from_config(&cfg, &spaths);
    let limits = IndexLimits::from_config(&cfg);
    let mut idx = SearchIndex::with_limits(limits);
    let started = now_secs();
    let mut dirs = match SearchIndex::load_from_disk_within(&spaths.index_db, limits) {
        Some(prev) => {
            let d = idx.sync_from_snapshot(&prev, &cfg, &excluder, None, None);
            if idx.budget_stop == Some(BudgetStop::Bytes) {
                // Both copies did not fit: drop the old one and build alone.
                drop(prev);
                idx = SearchIndex::with_limits(limits);
                idx.full_build(&cfg, &excluder)
            } else {
                d
            }
        }
        None => idx.full_build(&cfg, &excluder),
    };
    let saved = idx.save_to_disk(&spaths.index_db);
    if let Err(ref e) = saved {
        eprintln!("nfua-searchd-rs: saving the index failed: {e}");
    }
    let watch_count = dirs.len();
    dirs.clear();
    let payload = json!({
        "pid": std::process::id(),
        "state": "idle",
        "paused": "",
        "manual_pause": false,
        "entries": idx.live_entries,
        "pending_content": 0,
        "jobs": [],
        "roots": idx.roots.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
        "watches": watch_count,
        "watch_budget": cfg.effective_watch_budget(),
        "unwatched": 0,
        "watch_full": false,
        "events": 0,
        "started": started,
        "content": "idle",
        "error": cfg.last_error,
        "memory_cap": cfg.memory_cap_on(),
        "truncated": idx.truncated,
        "save_error": saved.as_ref().err().map(ToString::to_string),
        "time": now_secs(),
    });
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = config::atomic_write_private(&spaths.status_file, &text);
    }
    if saved.is_ok() {
        0
    } else {
        1
    }
}

/// Run the unified search daemon until `quit` or termination signal.
pub fn run_daemon() -> i32 {
    tune_allocator();
    STOP_FLAG.store(false, Ordering::SeqCst);
    let spaths = SearchPaths::resolve();
    let _ = paths::create_dir_0700(&spaths.cache_dir);
    let _ = paths::create_dir_0700(&spaths.data_dir);
    let _ = paths::create_dir_0700(&spaths.runtime_dir);

    let _lock = match InstanceLock::acquire_at(&spaths.lock_file, Duration::from_millis(60)) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("searchd is already running");
            return 0;
        }
        Err(e) => {
            eprintln!("nfua-searchd-rs: cannot acquire lock: {e}");
            return 1;
        }
    };

    let (accept_r, accept_w) = match make_pipe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nfua-searchd-rs: pipe2 failed: {e}");
            return 1;
        }
    };
    let (cmd_r, cmd_w) = match make_pipe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nfua-searchd-rs: pipe2 failed: {e}");
            return 1;
        }
    };
    install_signals(accept_w.as_raw_fd());

    let cfg = SearchConfig::load(&spaths.config_file);
    let catalog = Catalog::load();
    let usage = UsageStore::load(spaths.usage_db.clone());
    let started = now_secs();

    // Remove stale socket if nobody listens (refuse symlink targets!).
    if let Ok(meta) = fs::symlink_metadata(&spaths.socket) {
        if meta.file_type().is_symlink() {
            eprintln!(
                "nfua-searchd-rs: refusing symlink socket path {}",
                spaths.socket.display()
            );
            return 1;
        }
        if UnixStream::connect(&spaths.socket).is_ok() {
            eprintln!("searchd is already running");
            return 0;
        }
        let _ = fs::remove_file(&spaths.socket);
    }
    let listener = match bind_private_unix_listener(&spaths.socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "nfua-searchd-rs: cannot bind {}: {e}",
                spaths.socket.display()
            );
            return 1;
        }
    };
    let _ = listener.set_nonblocking(true);
    let active_clients = Arc::new(AtomicUsize::new(0));

    let shared = Arc::new(SharedState {
        spaths: spaths.clone(),
        cfg: RwLock::new(cfg.clone()),
        index: RwLock::new(SearchIndex::new()),
        catalog: RwLock::new(catalog),
        usage: Mutex::new(usage),
        snip_cache: Mutex::new(HashMap::new()),
        status: RwLock::new(IndexerStatus {
            state: "starting".into(),
            paused: false,
            auto_pause: "",
            watches: 0,
            watch_budget: cfg.effective_watch_budget(),
            unwatched: 0,
            events: 0,
            started,
            deferred: 0,
            reconcile_pending: false,
            save_error: None,
            save_failures: 0,
        }),
        cmd_queue: Mutex::new(Vec::new()),
        manual_pause: Arc::new(AtomicBool::new(false)),
        cmd_wake_fd: cmd_w.as_raw_fd(),
        accept_wake_fd: accept_w.as_raw_fd(),
        started,
        queries: AtomicU64::new(0),
        query_us_total: AtomicU64::new(0),
        slowest_us: AtomicU64::new(0),
    });

    remove_stale_snapshot_temps(&spaths.index_db);
    let watcher_shared = Arc::clone(&shared);
    // Dropped when the indexer thread ends (normally or by unwinding): lets shutdown wait
    // for it with a deadline instead of an unbounded `join()`.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watcher_handle = match std::thread::Builder::new()
        .name("indexer".into())
        .spawn(move || {
            let _done = done_tx;
            run_indexer_loop(watcher_shared, cmd_r)
        })
    {
        Ok(h) => h,
        Err(e) => {
            eprintln!("nfua-searchd-rs: failed to spawn indexer thread: {e}");
            let _ = fs::remove_file(&spaths.socket);
            return 1;
        }
    };

    // Zero-idle-wakeup poll(2) accept loop
    while !STOP_FLAG.load(Ordering::SeqCst) {
        let mut pfds = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: accept_r.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: Valid 2-element `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if pfds[1].revents & libc::POLLIN != 0 {
            drain_pipe(accept_r.as_raw_fd());
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        if !peer_uid_ok(&stream) {
                            continue;
                        }
                        let Some(slot) = try_acquire_client_slot(&active_clients) else {
                            continue;
                        };
                        let s_clone = Arc::clone(&shared);
                        let _ = std::thread::Builder::new()
                            .name("client".into())
                            .spawn(move || {
                                let _slot = slot;
                                handle_client(s_clone, stream);
                            });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
    }

    // Clean teardown
    STOP_FLAG.store(true, Ordering::SeqCst);
    shared.send_cmd(WatcherCmd::Quit);
    // Never join a thread that may be stuck in a syscall on an offline share: wait with a
    // deadline, then exit without it (process exit ends it).
    match done_rx.recv_timeout(SHUTDOWN_JOIN_TIMEOUT) {
        Err(mpsc::RecvTimeoutError::Timeout) => {
            eprintln!("nfua-searchd-rs: indexer did not stop in time, exiting without it");
        }
        _ => {
            let _ = watcher_handle.join();
        }
    }
    let _ = fs::remove_file(&spaths.socket);
    let _ = fs::remove_file(&spaths.status_file);
    WAKE_WRITE_FD.store(-1, Ordering::SeqCst);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_save_timeout_sleeps_forever_when_clean_and_bounded_when_dirty() {
        // Clean index: poll(2) must block forever (0.00 % idle CPU).
        assert_eq!(save_timeout_ms(false, Duration::ZERO), -1);
        assert_eq!(save_timeout_ms(false, Duration::from_secs(3600)), -1);
        // Dirty: wait only for the rest of the save window, never 0 (no busy loop).
        assert_eq!(save_timeout_ms(true, Duration::ZERO), 120_000);
        assert_eq!(save_timeout_ms(true, Duration::from_secs(100)), 20_000);
        assert_eq!(save_timeout_ms(true, Duration::from_secs(120)), 1);
        assert_eq!(save_timeout_ms(true, Duration::from_secs(99_999)), 1);
    }

    #[test]
    fn test_overflow_during_cooldown_stays_pending_and_runs_at_the_deadline() {
        let t0 = Instant::now();
        let mut w = WorkState::new(t0);
        // Clean and idle: no timer at all.
        assert_eq!(w.poll_timeout_ms(t0, false, None), -1);

        // First overflow: reconcile due at once.
        w.note_overflow(t0);
        assert_eq!(w.reconcile_due(t0), Some(Reconcile::Snapshot));
        w.reconcile_started(t0);
        assert_eq!(w.poll_timeout_ms(t0, false, None), -1);

        // A second overflow 10 s later falls in the cooldown: kept, not dropped, and the loop
        // sleeps exactly until the cooldown ends (no busy loop, no lost reconcile).
        let t1 = t0 + Duration::from_secs(10);
        w.note_overflow(t1);
        assert_eq!(w.reconcile_due(t1), None);
        assert_eq!(w.poll_timeout_ms(t1, false, None), 110_000);
        let t2 = t0 + OVERFLOW_COOLDOWN;
        assert_eq!(w.reconcile_due(t2), Some(Reconcile::Snapshot));
        assert_eq!(w.poll_timeout_ms(t2, false, None), 1);

        // While paused the pending reconcile sets no timer; it runs after resume.
        assert_eq!(w.poll_timeout_ms(t2, true, None), -1);
        assert_eq!(w.poll_timeout_ms(t2, true, Some(GAMEMODE_RECHECK)), 30_000);

        // An explicit rescan is not delayed by the overflow cooldown, and a rebuild wins.
        w.request_reconcile(Reconcile::Snapshot);
        assert_eq!(w.reconcile_due(t1), Some(Reconcile::Snapshot));
        w.note_overflow(t1);
        assert_eq!(w.reconcile_due(t1), Some(Reconcile::Snapshot));
        w.request_reconcile(Reconcile::Rebuild);
        w.request_reconcile(Reconcile::Snapshot);
        assert_eq!(w.reconcile_due(t1), Some(Reconcile::Rebuild));
        w.reconcile_started(t1);
        assert_eq!(w.reconcile, None);
        // That run was not caused by an overflow, so the cooldown clock is unchanged.
        assert_eq!(w.last_overflow_scan, Some(t0));
    }

    #[test]
    fn test_paused_changes_are_bounded_and_overflow_into_one_reconcile() {
        let t0 = Instant::now();
        let mut w = WorkState::new(t0);
        for i in 0..MAX_DEFERRED_OPS {
            w.defer(DeferredOp::Event(PathBuf::from(format!("/x/{i}")), false));
        }
        assert_eq!(w.deferred.len(), MAX_DEFERRED_OPS);
        assert_eq!(w.reconcile, None);
        // Pending held-back work is due right after resume.
        assert_eq!(w.poll_timeout_ms(t0, false, None), 1);
        assert_eq!(w.poll_timeout_ms(t0, true, None), -1);
        w.defer(DeferredOp::Check(PathBuf::from("/x/overflow")));
        assert!(w.deferred.is_empty());
        assert_eq!(w.reconcile, Some(Reconcile::Snapshot));
        // Once a reconcile is queued, further changes are covered by it.
        w.defer(DeferredOp::Event(PathBuf::from("/x/later"), true));
        assert!(w.deferred.is_empty());
        // Overflow while held-back changes exist drops them for the reconcile.
        let mut w2 = WorkState::new(t0);
        w2.defer(DeferredOp::Rescan(PathBuf::from("/x")));
        w2.note_overflow(t0);
        assert!(w2.deferred.is_empty());
        assert_eq!(w2.reconcile_due(t0), Some(Reconcile::Snapshot));
    }

    #[test]
    fn test_failed_save_stays_dirty_and_retries_one_interval_later() {
        let t0 = Instant::now();
        let mut w = WorkState::new(t0);
        w.index_dirty = true;
        assert!(!w.save_due(t0));
        assert_eq!(w.poll_timeout_ms(t0, false, None), 120_000);
        let t1 = t0 + SAVE_INTERVAL;
        assert!(w.save_due(t1));
        w.record_save(&Err(std::io::Error::other("disk full")), t1);
        assert!(w.index_dirty, "a failed save must keep the dirty flag");
        assert_eq!(w.save_failures, 1);
        assert_eq!(w.save_error.as_deref(), Some("disk full"));
        assert!(!w.save_due(t1));
        assert_eq!(w.poll_timeout_ms(t1, false, None), 120_000);
        let t2 = t1 + SAVE_INTERVAL;
        assert!(w.save_due(t2));
        w.record_save(&Ok(()), t2);
        assert!(!w.index_dirty);
        assert_eq!(w.save_error, None);
        assert_eq!(w.poll_timeout_ms(t2, false, None), -1);
    }

    #[test]
    fn test_save_failure_on_unwritable_dir_is_reported() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-savefail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // A directory where the snapshot file should be: rename onto it fails.
        let target = dir.join("index.db");
        fs::create_dir_all(target.join("blocker")).unwrap();
        let idx = SearchIndex::new();
        assert!(idx.save_to_disk(&target).is_err());
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "a failed save must not leave temp files");
        // Stale temps from an interrupted run are cleaned at start.
        fs::write(dir.join("index.db.tmp.1.2"), "x").unwrap();
        fs::write(dir.join("keep.txt"), "x").unwrap();
        remove_stale_snapshot_temps(&target);
        assert!(!dir.join("index.db.tmp.1.2").exists());
        assert!(dir.join("keep.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_batch_line_is_one_valid_json_line() {
        let items = vec![
            serde_json::to_string(&json!({"name": "a \"q\" b", "path": "/x/a"})).unwrap(),
            serde_json::to_string(&json!({"name": "b", "path": "/x/b"})).unwrap(),
        ];
        let line = find_batch_line(&serde_json::to_string(&json!(7)).unwrap(), &items);
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let v: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["ok"], true);
        assert_eq!(v["batch"].as_array().unwrap().len(), 2);
        assert_eq!(v["batch"][0]["name"], "a \"q\" b");
        let empty: Value = serde_json::from_str(find_batch_line("null", &[]).trim_end()).unwrap();
        assert!(empty["batch"].as_array().unwrap().is_empty());
    }

    #[test]
    fn test_watch_table_skips_network_paths_and_retries_missed_folders() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["a", "b", "c", "share/inner"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let mut wt = WatchTable::new(2).unwrap();
        wt.excluded = vec![dir.join("share").to_string_lossy().into_owned()];
        wt.add(&dir.join("share"), WatchKind::IndexedDir);
        wt.add(&dir.join("share/inner"), WatchKind::IndexedDir);
        assert_eq!(wt.count(), 0, "nothing on a network share is watched");
        assert_eq!(wt.unwatched(), 0);
        assert!(!wt.is_excluded(&dir.join("shared")));

        // A folder that vanished before it could be watched is not "unwatched".
        wt.add(&dir.join("missing"), WatchKind::IndexedDir);
        assert_eq!(wt.unwatched(), 0);
        wt.add(&dir.join("a"), WatchKind::IndexedDir);
        wt.add(&dir.join("b"), WatchKind::IndexedDir);
        wt.add(&dir.join("c"), WatchKind::IndexedDir);
        assert_eq!(wt.count(), 2);
        assert_eq!(wt.unwatched(), 1, "budget-full folder is remembered");

        // No room: a retry is a no-op.
        wt.retry_missed(8);
        assert_eq!(wt.unwatched(), 1);
        // A slot frees up (folder deleted) -> the remembered folder gets watched.
        let wd = *wt.path_to_wd.get(dir.join("a").as_path()).unwrap();
        wt.remove_wd(wd);
        wt.retry_missed(8);
        assert_eq!(wt.count(), 2);
        assert_eq!(wt.unwatched(), 0);
        assert!(wt.path_to_wd.contains_key(dir.join("c").as_path()));
        // Gone folders are dropped instead of retried forever.
        wt.note_missed(&dir.join("gone"));
        wt.budget = 10;
        wt.retry_missed(8);
        assert_eq!(wt.unwatched(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_private_socket_bind_0600_refuses_symlink_and_caps_clients() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-sock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sock = dir.join("searchd.sock");
        let listener = bind_private_unix_listener(&sock).unwrap();
        let mode = fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(listener);
        let _ = fs::remove_file(&sock);

        // Symlink target is refused.
        let decoy = dir.join("decoy");
        fs::write(&decoy, "x").unwrap();
        std::os::unix::fs::symlink(&decoy, &sock).unwrap();
        assert!(bind_private_unix_listener(&sock).is_err());

        // Client cap enforces MAX_CLIENTS and releases slots on drop.
        let active = Arc::new(AtomicUsize::new(0));
        let mut guards = Vec::new();
        for _ in 0..MAX_CLIENTS {
            guards.push(try_acquire_client_slot(&active).expect("slot"));
        }
        assert!(try_acquire_client_slot(&active).is_none());
        guards.pop();
        assert!(try_acquire_client_slot(&active).is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_effective_pause_reason_precedence() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-pause-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let gm_dir = dir.join("nfua/gamemode");
        fs::create_dir_all(&gm_dir).unwrap();

        assert_eq!(effective_pause_reason(false, "", true, &dir), "");
        assert_eq!(effective_pause_reason(false, "cpu", true, &dir), "cpu");
        assert_eq!(effective_pause_reason(true, "cpu", true, &dir), "manual");

        fs::write(gm_dir.join("sched.json"), r#"{"on": true}"#).unwrap();
        assert_eq!(effective_pause_reason(false, "", true, &dir), "fullscreen");
        assert_eq!(effective_pause_reason(false, "", false, &dir), "");
        assert_eq!(effective_pause_reason(true, "", true, &dir), "manual");

        let _ = fs::remove_dir_all(&dir);
    }
}
