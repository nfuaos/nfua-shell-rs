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
use crate::index::{trim_heap, tune_allocator, SearchIndex, SysThrottle};
use crate::query;
use crate::usage::{now_secs, UsageStore};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::InstanceLock;
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::rc::Rc;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

pub const VERSION: &str = "1.0";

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
        let byte = [b'x'];
        // SAFETY: `write` is async-signal-safe; non-blocking pipe write wakes `poll`.
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

fn install_signals(wake_w: RawFd) {
    WAKE_WRITE_FD.store(wake_w, Ordering::SeqCst);
    // SAFETY: Standard POSIX signal handler.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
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
    let b = [b'x'];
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
    watches: usize,
    watch_budget: usize,
    unwatched: usize,
    events: u64,
    started: f64,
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
            let _ = config::atomic_write_text(&self.spaths.status_file, &text);
        }
    }

    fn indexer_status_json(&self) -> Value {
        let idx = read_lock(&self.index);
        let cfg = read_lock(&self.cfg);
        let st = read_lock(&self.status);
        json!({
            "pid": std::process::id(),
            "state": st.state,
            "paused": if st.paused { "manual" } else { "" },
            "manual_pause": st.paused,
            "entries": idx.live_entries,
            "pending_content": 0,
            "jobs": [],
            "roots": idx.roots.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
            "watches": st.watches,
            "watch_budget": st.watch_budget,
            "unwatched": st.unwatched,
            "watch_full": st.unwatched > 0,
            "events": st.events,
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
        let indexer_json = {
            let st = read_lock(&self.status);
            json!({
                "pid": std::process::id(),
                "state": st.state,
                "paused": if st.paused { "manual" } else { "" },
                "manual_pause": st.paused,
                "entries": idx.live_entries,
                "pending_content": 0,
                "jobs": [],
                "roots": idx.roots.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
                "watches": st.watches,
                "watch_budget": st.watch_budget,
                "unwatched": st.unwatched,
                "watch_full": st.unwatched > 0,
                "events": st.events,
                "started": st.started,
                "content": "idle",
                "error": cfg.last_error,
                "memory_cap": cfg.memory_cap_on(),
                "time": now_secs(),
            })
        };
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
            },
            "version": VERSION,
            "pid": std::process::id(),
            "uptime_s": (now_secs() - self.started).max(0.0).round() as u64,
            "queries": q_cnt,
            "avg_query_ms": avg_ms,
            "slowest_query_ms": slowest_ms,
            "config_error": cfg.last_error,
            "note": "",
            "memory_cap": cfg.cap_state.to_json(watch_budget),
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
        let limit = req.get("limit").and_then(Value::as_u64).map(|v| v as usize);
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

struct WatchTable {
    fd: OwnedFd,
    /// Both maps share one `Rc<Path>` per watched directory (the path is stored once).
    wd_to_info: HashMap<i32, (Rc<Path>, WatchKind)>,
    path_to_wd: HashMap<Rc<Path>, i32>,
    budget: usize,
    unwatched: usize,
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
            unwatched: 0,
        })
    }

    fn clear_indexed(&mut self) {
        let to_rm: Vec<(i32, Rc<Path>)> = self
            .wd_to_info
            .iter()
            .filter(|(_, (_, k))| *k == WatchKind::IndexedDir)
            .map(|(&wd, (p, _))| (wd, p.clone()))
            .collect();
        for (wd, p) in to_rm {
            // SAFETY: Valid inotify fd and wd.
            unsafe {
                libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
            }
            self.wd_to_info.remove(&wd);
            self.path_to_wd.remove(&p);
        }
        self.unwatched = 0;
        self.wd_to_info.shrink_to_fit();
        self.path_to_wd.shrink_to_fit();
    }

    fn add(&mut self, dir: &Path, kind: WatchKind) {
        if self.path_to_wd.contains_key(dir) {
            return;
        }
        if kind == WatchKind::IndexedDir && self.wd_to_info.len() >= self.budget {
            self.unwatched += 1;
            return;
        }
        let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: Valid inotify fd and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_path.as_ptr(), WATCH_MASK) };
        if wd >= 0 {
            let shared: Rc<Path> = Rc::from(dir);
            self.wd_to_info.insert(wd, (Rc::clone(&shared), kind));
            self.path_to_wd.insert(shared, wd);
        } else if kind == WatchKind::IndexedDir {
            self.unwatched += 1;
        }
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
const SAVE_INTERVAL: Duration = Duration::from_secs(15);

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

fn run_indexer_loop(shared: Arc<SharedState>, cmd_r: OwnedFd) {
    let budget = read_lock(&shared.cfg).effective_watch_budget();
    let mut watches = WatchTable::new(budget).ok();
    let mut cfg_watcher = build_config_file_watcher(&shared.spaths);

    let register_desktop_watches = |w: &mut Option<WatchTable>| {
        if let Some(ref mut wt) = w {
            for app_dir in catalog::app_dirs() {
                if app_dir.is_dir() {
                    wt.add(&app_dir, WatchKind::DesktopDir);
                }
            }
        }
    };

    let mut throttle = SysThrottle::new();

    let do_scan = |w: &mut Option<WatchTable>, use_snapshot: bool, thr: &mut SysThrottle| {
        {
            let mut st = write_lock(&shared.status);
            st.state = "indexing".into();
        }
        shared.write_status_file();

        let cfg_snap = read_lock(&shared.cfg).clone();
        let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
        let mut fresh = SearchIndex::new();
        let dirs = if use_snapshot {
            if let Some(prev) = SearchIndex::load_from_disk(&shared.spaths.index_db) {
                fresh.sync_from_snapshot(&prev, &cfg_snap, &excluder, Some(thr))
            } else {
                fresh.full_build_throttled(&cfg_snap, &excluder, thr)
            }
        } else {
            fresh.full_build_throttled(&cfg_snap, &excluder, thr)
        };
        let _ = fresh.save_to_disk(&shared.spaths.index_db);

        {
            let mut idx_w = write_lock(&shared.index);
            *idx_w = fresh;
        }
        mutex_lock(&shared.snip_cache).clear();

        if cfg_snap.watch_enabled {
            if let Some(ref mut wt) = w {
                wt.budget = cfg_snap.effective_watch_budget();
                wt.clear_indexed();
                for d in &dirs {
                    wt.add(d, WatchKind::IndexedDir);
                }
            }
        }
        register_desktop_watches(w);

        {
            let mut st = write_lock(&shared.status);
            st.state = if st.paused { "paused" } else { "idle" }.into();
            st.watches = w.as_ref().map(WatchTable::count).unwrap_or(0);
            st.watch_budget = w.as_ref().map(|wt| wt.budget).unwrap_or(0);
            st.unwatched = w.as_ref().map(|wt| wt.unwatched).unwrap_or(0);
        }
        shared.write_status_file();
        trim_heap();
    };

    // Initial index pass: reload persisted index.db with incremental (mtime, size) validation!
    do_scan(&mut watches, true, &mut throttle);
    let mut index_dirty = false;
    let mut last_save = Instant::now();

    let mut ev_buf = [0u8; 32768];
    while !STOP_FLAG.load(Ordering::SeqCst) {
        let mut pfds = vec![libc::pollfd {
            fd: cmd_r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let ino_idx = if let Some(ref wt) = watches {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: wt.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let cfg_idx = if let Some(ref cw) = cfg_watcher {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: cw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };

        // Sleep completely in kernel poll(2): infinite timeout while the on-disk index is clean
        // (ZERO idle wakeups); a single deferred-save deadline only while it is dirty.
        let timeout_ms = save_timeout_ms(index_dirty, last_save.elapsed());
        // SAFETY: Valid `pollfd` slice.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            // Deferred save: the last event burst landed inside the 15 s window and nothing
            // followed, so persist it now instead of waiting for the next event or a quit.
            if index_dirty {
                let idx_r = read_lock(&shared.index);
                if idx_r.save_to_disk(&shared.spaths.index_db).is_ok() {
                    index_dirty = false;
                }
                drop(idx_r);
                // Hand the save's and the event burst's freed scratch pages back to the OS.
                trim_heap();
            }
            last_save = Instant::now();
            continue;
        }

        // 1. Drain control commands
        if pfds[0].revents & libc::POLLIN != 0 {
            drain_pipe(cmd_r.as_raw_fd());
            let cmds: Vec<WatcherCmd> = std::mem::take(&mut *mutex_lock(&shared.cmd_queue));
            for cmd in cmds {
                match cmd {
                    WatcherCmd::Quit => {
                        if index_dirty {
                            let idx_r = read_lock(&shared.index);
                            let _ = idx_r.save_to_disk(&shared.spaths.index_db);
                        }
                        return;
                    }
                    WatcherCmd::Pause(on) => {
                        {
                            let mut st = write_lock(&shared.status);
                            st.paused = on;
                            st.state = if on { "paused" } else { "idle" }.into();
                        }
                        shared.write_status_file();
                    }
                    WatcherCmd::Rescan(Some(target)) => {
                        let cfg_snap = read_lock(&shared.cfg).clone();
                        let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
                        let sub_dirs = {
                            let mut idx_w = write_lock(&shared.index);
                            let d = idx_w.rescan_subtree(&target, &cfg_snap, &excluder);
                            if d.is_some() {
                                let _ = idx_w.save_to_disk(&shared.spaths.index_db);
                            }
                            d
                        };
                        match sub_dirs {
                            Some(dirs) => {
                                index_dirty = false;
                                last_save = Instant::now();
                                if cfg_snap.watch_enabled {
                                    if let Some(ref mut wt) = watches {
                                        for d in &dirs {
                                            wt.add(d, WatchKind::IndexedDir);
                                        }
                                    }
                                }
                                {
                                    let mut st = write_lock(&shared.status);
                                    st.watches = watches.as_ref().map(WatchTable::count).unwrap_or(0);
                                    st.unwatched =
                                        watches.as_ref().map(|wt| wt.unwatched).unwrap_or(0);
                                }
                                shared.write_status_file();
                            }
                            None => {
                                do_scan(&mut watches, true, &mut throttle);
                                index_dirty = false;
                                last_save = Instant::now();
                            }
                        }
                    }
                    WatcherCmd::Rescan(None) => {
                        do_scan(&mut watches, true, &mut throttle);
                        index_dirty = false;
                        last_save = Instant::now();
                    }
                    WatcherCmd::Rebuild => {
                        do_scan(&mut watches, false, &mut throttle);
                        index_dirty = false;
                        last_save = Instant::now();
                    }
                    WatcherCmd::Reload => {
                        cfg_watcher = build_config_file_watcher(&shared.spaths);
                        do_scan(&mut watches, true, &mut throttle);
                        index_dirty = false;
                        last_save = Instant::now();
                    }
                    WatcherCmd::Check(path) => {
                        let cfg_snap = read_lock(&shared.cfg).clone();
                        let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
                        let mut idx_w = write_lock(&shared.index);
                        if fs::symlink_metadata(&path).is_err() {
                            idx_w.remove_path(&path);
                        } else {
                            let _ = idx_w.upsert_path(&path, &cfg_snap, &excluder);
                        }
                        index_dirty = true;
                    }
                }
            }
        }

        // 2. Drain config.json + NFUA Startup profile changes via nfua_common_rs::inotify::FileWatcher
        if let Some(ci) = cfg_idx {
            if pfds[ci].revents & libc::POLLIN != 0 {
                let changed = cfg_watcher
                    .as_mut()
                    .map(FileWatcher::drain_changes)
                    .unwrap_or_default();
                if !changed.is_empty() {
                    let next_cfg = SearchConfig::load(&shared.spaths.config_file);
                    *write_lock(&shared.cfg) = next_cfg;
                    write_lock(&shared.catalog).reload();
                    do_scan(&mut watches, true, &mut throttle);
                    index_dirty = false;
                    last_save = Instant::now();
                    continue;
                }
            }
        }

        // 3. Drain directory inotify events (applied immediately, even while paused, matching indexer.py)
        if let Some(ii) = ino_idx {
            if pfds[ii].revents & libc::POLLIN != 0 {
                let mut touched_files: Vec<(PathBuf, bool)> = Vec::new();
                let mut reload_catalog = false;
                let mut overflowed = false;

                if let Some(ref mut wt) = watches {
                    loop {
                        // SAFETY: Valid non-blocking inotify fd and buffer.
                        let n = unsafe {
                            libc::read(wt.as_raw_fd(), ev_buf.as_mut_ptr().cast(), ev_buf.len())
                        };
                        if n <= 0 {
                            break;
                        }
                        let total = n as usize;
                        let mut off = 0usize;
                        let hdr_sz = std::mem::size_of::<libc::inotify_event>();
                        while off + hdr_sz <= total {
                            // SAFETY: Reading kernel-formatted `inotify_event`.
                            let ev: libc::inotify_event = unsafe {
                                std::ptr::read_unaligned(ev_buf.as_ptr().add(off).cast())
                            };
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
                            if ev.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)
                                != 0
                            {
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
                                        let full = dir.join(name_str);
                                        let removed =
                                            ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0;
                                        touched_files.push((full, removed));
                                    }
                                }
                            }
                        }
                    }
                }

                if overflowed {
                    do_scan(&mut watches, true, &mut throttle);
                    index_dirty = false;
                    last_save = Instant::now();
                    continue;
                }
                if reload_catalog {
                    write_lock(&shared.catalog).reload();
                }
                if !touched_files.is_empty() {
                    let cfg_snap = read_lock(&shared.cfg).clone();
                    let excluder = Excluder::from_config(&cfg_snap, &shared.spaths);
                    let mut new_dirs = Vec::new();
                    let count = touched_files.len() as u64;
                    {
                        let mut idx_w = write_lock(&shared.index);
                        for (path, removed) in touched_files {
                            if removed {
                                idx_w.remove_path(&path);
                            } else if let Some(new_dir) =
                                idx_w.upsert_path(&path, &cfg_snap, &excluder)
                            {
                                new_dirs.push(new_dir);
                            }
                        }
                    }
                    if let Some(ref mut wt) = watches {
                        for d in &new_dirs {
                            wt.add(d, WatchKind::IndexedDir);
                        }
                    }
                    // Also index any children inside newly-created/moved-in directories
                    if !new_dirs.is_empty() {
                        let mut dir_stack = new_dirs;
                        let mut idx_w = write_lock(&shared.index);
                        while let Some(d) = dir_stack.pop() {
                            if let Ok(rd) = fs::read_dir(&d) {
                                for dent in rd.flatten() {
                                    let child = dent.path();
                                    if let Some(sub_dir) =
                                        idx_w.upsert_path(&child, &cfg_snap, &excluder)
                                    {
                                        if let Some(ref mut wt) = watches {
                                            wt.add(&sub_dir, WatchKind::IndexedDir);
                                        }
                                        dir_stack.push(sub_dir);
                                    }
                                }
                            }
                        }
                    }
                    // Back off gently under heavy CPU load or battery discharging
                    let delay = throttle.sample_delay();
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    index_dirty = true;
                    if last_save.elapsed() >= SAVE_INTERVAL {
                        let idx_r = read_lock(&shared.index);
                        if idx_r.save_to_disk(&shared.spaths.index_db).is_ok() {
                            index_dirty = false;
                            last_save = Instant::now();
                        }
                    }
                    {
                        let mut st = write_lock(&shared.status);
                        st.events += count;
                        st.watches = watches.as_ref().map(WatchTable::count).unwrap_or(0);
                        st.unwatched = watches.as_ref().map(|wt| wt.unwatched).unwrap_or(0);
                    }
                    shared.write_status_file();
                }
            }
        }
    }
    // Stopped by a signal between polls (the Quit command was never drained): still persist
    // pending live-index changes so they survive the restart.
    if index_dirty {
        let idx_r = read_lock(&shared.index);
        let _ = idx_r.save_to_disk(&shared.spaths.index_db);
    }
}

fn send_json_line(stream: &mut UnixStream, obj: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_string(obj).unwrap_or_else(|_| "{}".into());
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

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
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(20000) as usize;

            let idx = read_lock(&shared.index);
            match query::execute_find(&idx, q, base, contents, hidden, limit) {
                Ok(all) => {
                    let count = all.len();
                    for chunk in all.chunks(400) {
                        let _ = send_json_line(
                            stream,
                            &json!({"id": rid, "ok": true, "batch": chunk}),
                        );
                    }
                    Some(json!({"done": true, "count": count}))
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
            let idx = read_lock(&shared.index);
            let cfg = read_lock(&shared.cfg);
            let cache_key = idx
                .lookup_path(path)
                .and_then(|(eid, _)| idx.get(eid))
                .map(|e| (path.to_string(), q.to_string(), e.mtime, e.size));
            if let Some(ref ck) = cache_key {
                if let Some(hit) = mutex_lock(&shared.snip_cache).get(ck).cloned() {
                    return Some(json!({"lines": hit}));
                }
            }
            let lines = query::extract_snippet(&idx, &cfg, path, q);
            if let Some(ck) = cache_key {
                let mut sc = mutex_lock(&shared.snip_cache);
                if sc.len() >= cfg.snippet_cache_limit() {
                    sc.clear();
                }
                sc.insert(ck, lines.clone());
            }
            Some(json!({"lines": lines}))
        }
        "pause" => {
            let on = req.get("on").and_then(Value::as_bool).unwrap_or(true);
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
        let last_search = reqs
            .iter()
            .enumerate()
            .filter(|(_, r)| is_search_req(r))
            .map(|(i, _)| i)
            .last();

        for (i, req) in reqs.iter().enumerate() {
            let rid = req.get("id").cloned().unwrap_or(Value::Null);
            if is_search_req(req) && Some(i) != last_search {
                let _ = send_json_line(
                    &mut stream,
                    &json!({"id": rid, "ok": true, "superseded": true}),
                );
                continue;
            }
            if let Some(mut out) = dispatch_op(&shared, req, &mut stream) {
                if let Some(m) = out.as_object_mut() {
                    m.insert("id".into(), rid);
                    m.entry("ok".to_string()).or_insert(Value::Bool(true));
                }
                if send_json_line(&mut stream, &out).is_err() {
                    return;
                }
            }
        }
    }
    trim_heap();
}

/// Run a single full indexing pass + write `status.json` and exit (`--once` mode).
pub fn run_once() -> i32 {
    tune_allocator();
    let spaths = SearchPaths::resolve();
    let _ = fs::create_dir_all(&spaths.cache_dir);
    let _ = fs::create_dir_all(&spaths.data_dir);
    let _ = fs::create_dir_all(&spaths.runtime_dir);
    let cfg = SearchConfig::load(&spaths.config_file);
    let excluder = Excluder::from_config(&cfg, &spaths);
    let mut idx = SearchIndex::new();
    let started = now_secs();
    let dirs = if let Some(prev) = SearchIndex::load_from_disk(&spaths.index_db) {
        idx.sync_from_snapshot(&prev, &cfg, &excluder, None)
    } else {
        idx.full_build(&cfg, &excluder)
    };
    let _ = idx.save_to_disk(&spaths.index_db);
    let payload = json!({
        "pid": std::process::id(),
        "state": "idle",
        "paused": "",
        "manual_pause": false,
        "entries": idx.live_entries,
        "pending_content": 0,
        "jobs": [],
        "roots": idx.roots.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
        "watches": dirs.len(),
        "watch_budget": cfg.effective_watch_budget(),
        "unwatched": 0,
        "watch_full": false,
        "events": 0,
        "started": started,
        "content": "idle",
        "error": cfg.last_error,
        "memory_cap": cfg.memory_cap_on(),
        "time": now_secs(),
    });
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = config::atomic_write_text(&spaths.status_file, &text);
    }
    0
}

/// Run the unified search daemon until `quit` or termination signal.
pub fn run_daemon() -> i32 {
    tune_allocator();
    STOP_FLAG.store(false, Ordering::SeqCst);
    let spaths = SearchPaths::resolve();
    let _ = fs::create_dir_all(&spaths.cache_dir);
    let _ = fs::create_dir_all(&spaths.data_dir);
    let _ = fs::create_dir_all(&spaths.runtime_dir);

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

    // Remove stale socket if nobody listens.
    if fs::symlink_metadata(&spaths.socket).is_ok() {
        if UnixStream::connect(&spaths.socket).is_ok() {
            eprintln!("searchd is already running");
            return 0;
        }
        let _ = fs::remove_file(&spaths.socket);
    }
    if let Some(parent) = spaths.socket.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let listener = match UnixListener::bind(&spaths.socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "nfua-searchd-rs: cannot bind {}: {e}",
                spaths.socket.display()
            );
            return 1;
        }
    };
    let _ = fs::set_permissions(&spaths.socket, fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);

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
            watches: 0,
            watch_budget: cfg.effective_watch_budget(),
            unwatched: 0,
            events: 0,
            started,
        }),
        cmd_queue: Mutex::new(Vec::new()),
        cmd_wake_fd: cmd_w.as_raw_fd(),
        accept_wake_fd: accept_w.as_raw_fd(),
        started,
        queries: AtomicU64::new(0),
        query_us_total: AtomicU64::new(0),
        slowest_us: AtomicU64::new(0),
    });

    let watcher_shared = Arc::clone(&shared);
    let watcher_handle = match std::thread::Builder::new()
        .name("indexer".into())
        .spawn(move || run_indexer_loop(watcher_shared, cmd_r))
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
                        let s_clone = Arc::clone(&shared);
                        let _ = std::thread::Builder::new()
                            .name("client".into())
                            .spawn(move || handle_client(s_clone, stream));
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
    let _ = watcher_handle.join();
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
        assert_eq!(save_timeout_ms(true, Duration::ZERO), 15_000);
        assert_eq!(save_timeout_ms(true, Duration::from_secs(10)), 5_000);
        assert_eq!(save_timeout_ms(true, Duration::from_secs(15)), 1);
        assert_eq!(save_timeout_ms(true, Duration::from_secs(99_999)), 1);
    }
}
