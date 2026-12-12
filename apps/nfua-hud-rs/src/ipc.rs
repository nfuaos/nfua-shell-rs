//! Per-process IPC between the Vulkan layer, `nfua-hud-ctl` and `nfua-hud-settings`.
//!
//! Layout under the private cache dir (`~/.cache/nfua-hud`, `0700`):
//! - `live.<pid>`: one-line heartbeat of that process (space-separated `key=value`).
//! - `status.<pid>`: last benchmark state of that process (tab-separated, carries the nonce).
//! - `cmd/<pid>/<nonce>.cmd`: one file per command. A layer instance watches ONLY its own
//!   `cmd/<pid>/` directory, so heartbeats, status files and commands for other processes never
//!   wake it (a hidden HUD keeps exactly zero wakeups). One file per command means two quick
//!   commands are both executed instead of the second overwriting the first.
//!
//! Every entry carries the process start time (`/proc/<pid>/stat` field 22), so a reused PID is
//! never mistaken for the game that wrote the file.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::{ensure_private_dir, read_regular_nofollow, HudPreset, VsyncMode};

/// Heartbeats and status lines are tiny; anything bigger is not ours.
pub const MAX_IPC_FILE: u64 = 4096;

static SEQ: AtomicU64 = AtomicU64::new(0);

pub fn live_path(cache: &Path, pid: u32) -> PathBuf {
    cache.join(format!("live.{pid}"))
}

pub fn status_path(cache: &Path, pid: u32) -> PathBuf {
    cache.join(format!("status.{pid}"))
}

pub fn cmd_root(cache: &Path) -> PathBuf {
    cache.join("cmd")
}

pub fn cmd_dir(cache: &Path, pid: u32) -> PathBuf {
    cmd_root(cache).join(pid.to_string())
}

/// HUD v3 kept one regular file at `<cache>/cmd`; v4 needs a directory at that path, and a file
/// there makes every `cmd/<pid>/` creation fail with `ENOTDIR`. Remove it, but only when it is a
/// plain regular file owned by us: a symlink, directory or anything foreign is left untouched.
/// Returns `true` if the legacy file was removed.
pub fn remove_legacy_cmd_file(cache: &Path) -> bool {
    let root = cmd_root(cache);
    match fs::symlink_metadata(&root) {
        Ok(m) if m.file_type().is_file() && m.uid() == unsafe { libc::geteuid() } => {
            fs::remove_file(&root).is_ok()
        }
        _ => false,
    }
}

/// Create (and verify) the `0700` `cmd/` root, replacing a legacy v3 `cmd` file first.
pub fn ensure_cmd_root(cache: &Path) -> bool {
    remove_legacy_cmd_file(cache);
    ensure_private_dir(&cmd_root(cache))
}

/// The cache dir, created `0700` and verified (owner; strictly private under `/tmp`).
/// `None` means IPC must stay off (someone else owns the path). A legacy v3 `cmd` file inside it
/// is removed here, so every IPC client (layer, `nfua-hud-ctl`, settings) migrates it.
pub fn verified_cache_dir() -> Option<PathBuf> {
    let d = crate::telemetry::default_cache_dir();
    if !ensure_private_dir(&d) {
        return None;
    }
    remove_legacy_cmd_file(&d);
    Some(d)
}

/// Start time of `pid` in clock ticks since boot (`/proc/<pid>/stat` field 22), parsed after
/// the last `)` so process names with spaces or parentheses cannot shift the fields.
pub fn proc_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_start(&stat)
}

pub fn parse_stat_start(stat: &str) -> Option<u64> {
    let after = &stat[stat.rfind(')')? + 1..];
    // Fields after the name start at #3 (state); starttime is #22 -> index 19 here.
    after.split_whitespace().nth(19)?.parse().ok()
}

/// `true` if `pid` is running AND is the same process that recorded `start` (0 = unknown, then
/// only liveness is checked, for old heartbeats).
pub fn same_process(pid: u32, start: u64) -> bool {
    match proc_start_ticks(pid) {
        Some(s) => start == 0 || s == start,
        None => false,
    }
}

/// Sortable unique nonce: wall-clock ns, then a per-process sequence and the pid.
pub fn new_nonce() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ns:020}{seq:04}{}", std::process::id())
}

/// Write `body` to `path` atomically (`0600` temp file next to it with `O_NOFOLLOW`, then
/// `rename`). The temp name starts with `.` so command watchers can ignore it cheaply.
pub fn write_atomic_private(path: &Path, body: &str) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for _ in 0..8 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(body.as_bytes()) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                drop(f);
                if let Err(e) = fs::rename(&tmp, path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "temp file collision"))
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

/// One command: `action \t arg1 \t arg2 \t arg3 \t nonce`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub action: String,
    pub arg1: String,
    pub arg2: String,
    pub arg3: String,
    pub nonce: String,
}

fn clean_field(s: &str) -> String {
    let c: String = s.chars().filter(|c| !matches!(c, '\t' | '\r' | '\n')).collect();
    if c.is_empty() {
        "-".into()
    } else {
        c
    }
}

pub fn format_cmd(action: &str, a1: &str, a2: &str, a3: &str, nonce: &str) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\n",
        clean_field(action),
        clean_field(a1),
        clean_field(a2),
        clean_field(a3),
        clean_field(nonce)
    )
}

pub fn parse_cmd(raw: &str) -> Option<Cmd> {
    let line = raw.lines().next()?.trim_end_matches(['\r', '\n']);
    let parts: Vec<&str> = if line.contains('\t') {
        line.split('\t').map(str::trim).collect()
    } else {
        line.split_whitespace().collect()
    };
    if parts.len() < 5 || parts[0].is_empty() || parts[4].is_empty() {
        return None;
    }
    Some(Cmd {
        action: parts[0].into(),
        arg1: parts[1].into(),
        arg2: parts[2].into(),
        arg3: parts[3].into(),
        nonce: parts[4].into(),
    })
}

/// Queue one command for `pid`. Fails if that process has no command directory (it is not a
/// presenting NFUA HUD process, or it already exited).
pub fn send_cmd(cache: &Path, pid: u32, action: &str, a1: &str, a2: &str, a3: &str) -> io::Result<String> {
    let dir = cmd_dir(cache, pid);
    let m = match fs::symlink_metadata(&dir) {
        Ok(m) => m,
        // ENOENT: no directory yet; ENOTDIR: a legacy v3 `cmd` file still sits where `cmd/` goes.
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR) => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the game's HUD has no command directory yet (restart the game if this persists)",
            ));
        }
        Err(e) => return Err(e),
    };
    if !m.file_type().is_dir() || m.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "foreign command directory"));
    }
    let nonce = new_nonce();
    write_atomic_private(&dir.join(format!("{nonce}.cmd")), &format_cmd(action, a1, a2, a3, &nonce))?;
    Ok(nonce)
}

/// Take every queued command of this process, oldest first, deleting each file. Hidden temp
/// files (`.name.tmp.*`) and anything that is not a small regular file are skipped/removed.
pub fn drain_cmds(dir: &Path) -> Vec<Cmd> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".cmd") && !n.starts_with('.'))
        .collect();
    names.sort();
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        let p = dir.join(&n);
        let body = read_regular_nofollow(&p, MAX_IPC_FILE);
        let _ = fs::remove_file(&p);
        if let Some(c) = body.as_deref().and_then(parse_cmd) {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Heartbeats
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct HeartbeatFields {
    pub state: &'static str,
    pub pid: u32,
    pub start: u64,
    pub proc_name: String,
    pub api: &'static str,
    pub fps: f64,
    pub nvml: bool,
    pub hud: bool,
    pub rec: bool,
    pub preset: HudPreset,
    pub limit: u32,
    pub presents: u64,
    pub sw: u32,
    pub sh: u32,
    pub s2: bool,
    pub zoom: u32,
    pub build: &'static str,
    /// Configured override.
    pub vsync: VsyncMode,
    /// Present mode the primary swapchain really runs with (`app` = untouched / unknown).
    pub vsync_active: &'static str,
    /// Nonce of the last command this process executed (ping replies).
    pub ack: String,
}

pub fn format_heartbeat(f: &HeartbeatFields) -> String {
    format!(
        "{} pid={} start={} proc={} api={} fps={:.1} nvml={} hud={} rec={} preset={} limit={} presents={} sw={} sh={} s2={} zoom={} build={} vsync={} vsync_active={} ack={}\n",
        f.state,
        f.pid,
        f.start,
        f.proc_name,
        f.api,
        f.fps,
        u8::from(f.nvml),
        u8::from(f.hud),
        u8::from(f.rec),
        f.preset.as_str(),
        f.limit,
        f.presents,
        f.sw,
        f.sh,
        u8::from(f.s2),
        f.zoom,
        f.build,
        f.vsync.as_str(),
        f.vsync_active,
        if f.ack.is_empty() { "-" } else { &f.ack },
    )
}

/// Value of `key` in a heartbeat (space separated) or status line (tab separated).
pub fn parse_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let line = line.trim_end_matches(['\r', '\n']);
    let mut it: Box<dyn Iterator<Item = &str>> = if line.contains('\t') {
        Box::new(line.split('\t'))
    } else {
        Box::new(line.split_whitespace())
    };
    it.find_map(|tok| tok.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

/// One parsed heartbeat.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveEntry {
    pub pid: u32,
    pub start: u64,
    pub state: String,
    pub proc_name: String,
    pub api: String,
    pub fps: f64,
    pub nvml: bool,
    pub hud: bool,
    pub rec: bool,
    pub preset: String,
    pub limit: u32,
    pub presents: u64,
    pub sw: u32,
    pub sh: u32,
    /// `None` for pre-v4 heartbeats.
    pub s2: Option<bool>,
    pub zoom: u32,
    pub build: String,
    pub vsync: String,
    pub vsync_active: String,
    pub ack: String,
    /// Seconds since the file was written.
    pub age_s: u64,
    /// Process is running and is the one that wrote the file.
    pub alive: bool,
    pub raw: String,
}

impl LiveEntry {
    /// A presenting process that can take commands right now.
    pub fn online(&self) -> bool {
        self.alive && self.state == "READY"
    }

    /// Hidden and not recording: the layer writes no periodic heartbeat (0 wakeups/s), so an
    /// old file is still current.
    pub fn idle_hidden(&self) -> bool {
        !self.hud && !self.rec
    }
}

pub fn parse_live(txt: &str) -> LiveEntry {
    let line = txt.lines().next().unwrap_or("").trim().to_string();
    let num = |k: &str| parse_kv(&line, k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let flag = |k: &str| parse_kv(&line, k) == Some("1");
    let s = |k: &str| parse_kv(&line, k).unwrap_or("").to_string();
    LiveEntry {
        pid: num("pid") as u32,
        start: num("start"),
        state: line.split_whitespace().next().unwrap_or("").to_string(),
        proc_name: s("proc"),
        api: s("api"),
        fps: parse_kv(&line, "fps").and_then(|v| v.parse().ok()).unwrap_or(0.0),
        nvml: flag("nvml"),
        hud: flag("hud"),
        rec: flag("rec"),
        preset: s("preset"),
        limit: num("limit") as u32,
        presents: num("presents"),
        sw: num("sw") as u32,
        sh: num("sh") as u32,
        s2: parse_kv(&line, "s2").map(|v| v == "1"),
        zoom: num("zoom") as u32,
        build: s("build"),
        vsync: s("vsync"),
        vsync_active: s("vsync_active"),
        ack: s("ack"),
        age_s: 0,
        alive: false,
        raw: line,
    }
}

fn file_age_s(m: &fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Every heartbeat in `cache`, newest first. Files of processes that are gone (or whose PID was
/// reused) are removed together with their command directory; their `status.<pid>` is kept for
/// a day so the last benchmark result stays visible.
pub fn list_live(cache: &Path) -> Vec<LiveEntry> {
    let Ok(rd) = fs::read_dir(cache) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(pid) = name.strip_prefix("status.").and_then(|p| p.parse::<u32>().ok()) {
            let old = e.metadata().map(|m| file_age_s(&m) > 86_400).unwrap_or(false);
            if old && proc_start_ticks(pid).is_none() {
                let _ = fs::remove_file(e.path());
            }
            continue;
        }
        let Some(pid) = name.strip_prefix("live.").and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let p = e.path();
        let Some(txt) = read_regular_nofollow(&p, MAX_IPC_FILE) else {
            continue;
        };
        let mut l = parse_live(&txt);
        if l.pid != pid {
            continue;
        }
        l.alive = same_process(pid, l.start);
        if !l.alive {
            let _ = fs::remove_file(&p);
            let _ = remove_cmd_dir(&cmd_dir(cache, pid));
            continue;
        }
        l.age_s = fs::symlink_metadata(&p).map(|m| file_age_s(&m)).unwrap_or(0);
        out.push(l);
    }
    out.sort_by_key(|l| (l.age_s, std::cmp::Reverse(l.presents)));
    out
}

/// Remove a command directory and the (few) files in it.
pub fn remove_cmd_dir(dir: &Path) -> io::Result<()> {
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let _ = fs::remove_file(e.path());
        }
    }
    fs::remove_dir(dir)
}

/// Which process(es) a command goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The most active presenting process.
    Auto,
    Pid(u32),
    /// Process name (`proc=` in the heartbeat, case-insensitive, `.exe` stripped).
    Proc(String),
    /// Every presenting process.
    All,
}

/// Most active of `online` entries: highest instant FPS, then most presents.
pub fn most_active(entries: &[LiveEntry]) -> Option<&LiveEntry> {
    entries
        .iter()
        .filter(|e| e.online())
        .max_by(|a, b| a.fps.total_cmp(&b.fps).then(a.presents.cmp(&b.presents)))
}

/// Entries matching `t` among the online ones (no I/O).
pub fn select<'a>(entries: &'a [LiveEntry], t: &Target) -> Vec<&'a LiveEntry> {
    let online = entries.iter().filter(|e| e.online());
    match t {
        Target::All => online.collect(),
        Target::Pid(p) => online.filter(|e| e.pid == *p).collect(),
        Target::Proc(n) => {
            let want = n.trim().trim_end_matches(".exe").to_ascii_lowercase();
            online.filter(|e| e.proc_name.to_ascii_lowercase() == want).collect()
        }
        Target::Auto => most_active(entries).into_iter().collect(),
    }
}

/// Resolve `t` to concrete processes. With more than one candidate for `Auto`, every candidate
/// is pinged first so the FPS used to pick "most active" is fresh (hidden layers write no
/// periodic heartbeat). With a single candidate there is no extra round trip.
pub fn resolve_targets(cache: &Path, t: &Target) -> Vec<LiveEntry> {
    let entries = list_live(cache);
    if *t == Target::Auto && entries.iter().filter(|e| e.online()).count() > 1 {
        let fresh = ping_all(cache, &entries, Duration::from_millis(250));
        return select(&fresh, t).into_iter().cloned().collect();
    }
    select(&entries, t).into_iter().cloned().collect()
}

/// Ping every online entry and wait (bounded) until each has acknowledged with a new heartbeat.
pub fn ping_all(cache: &Path, entries: &[LiveEntry], timeout: Duration) -> Vec<LiveEntry> {
    let mut waits: Vec<(u32, String)> = Vec::new();
    for e in entries.iter().filter(|e| e.online()) {
        if let Ok(n) = send_cmd(cache, e.pid, "ping", "-", "-", "-") {
            waits.push((e.pid, n));
        }
    }
    let t0 = Instant::now();
    loop {
        let now = list_live(cache);
        let done = waits
            .iter()
            .all(|(pid, n)| now.iter().any(|l| l.pid == *pid && l.ack == *n));
        if done || t0.elapsed() >= timeout {
            return now;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Newest `status.<pid>` line (any process, alive or not) with its pid and age.
pub fn newest_status(cache: &Path) -> Option<(u32, String, u64)> {
    let rd = fs::read_dir(cache).ok()?;
    let mut best: Option<(u32, String, u64)> = None;
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("status.").and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let Some(txt) = read_regular_nofollow(&e.path(), MAX_IPC_FILE) else {
            continue;
        };
        let age = e.metadata().map(|m| file_age_s(&m)).unwrap_or(u64::MAX);
        if best.as_ref().is_none_or(|b| age < b.2) {
            best = Some((pid, txt.trim().to_string(), age));
        }
    }
    best
}

pub fn read_status(cache: &Path, pid: u32) -> Option<String> {
    read_regular_nofollow(&status_path(cache, pid), MAX_IPC_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-hud-ipc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert!(ensure_private_dir(&d));
        d
    }

    #[test]
    fn stat_start_survives_names_with_spaces_and_parens() {
        let stat = "1234 (Game (x) .exe) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 99";
        assert_eq!(parse_stat_start(stat), Some(987654));
        let me = std::process::id();
        let s = proc_start_ticks(me).expect("own stat");
        assert!(same_process(me, s));
        assert!(!same_process(me, s + 1), "pid reuse: different start time is another process");
        assert!(same_process(me, 0), "unknown start = liveness only");
    }

    #[test]
    fn cmd_roundtrip_queue_order_and_no_loss() {
        let cache = scratch("cmd");
        let pid = 4_000_000u32;
        assert!(send_cmd(&cache, pid, "show", "-", "-", "-").is_err(), "no dir -> not a target");
        let dir = cmd_dir(&cache, pid);
        assert!(ensure_private_dir(&dir));
        let n1 = send_cmd(&cache, pid, "show", "0", "-", "-").unwrap();
        let n2 = send_cmd(&cache, pid, "preset", "full", "-", "-").unwrap();
        let n3 = send_cmd(&cache, pid, "record", "30", "/x\ty", "tag", ).unwrap();
        assert!(n1 < n2 && n2 < n3, "nonces sort in send order");
        // A temp file mid-write is ignored.
        fs::write(dir.join(".x.cmd.tmp.1.2"), "hide\t-\t-\t-\t1\n").unwrap();
        let got = drain_cmds(&dir);
        assert_eq!(got.iter().map(|c| c.action.as_str()).collect::<Vec<_>>(), ["show", "preset", "record"]);
        assert_eq!(got[2].arg2, "/xy", "tabs can never split fields");
        assert_eq!(got[2].nonce, n3);
        assert!(drain_cmds(&dir).is_empty(), "commands run exactly once");
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn legacy_v3_cmd_file_becomes_a_private_cmd_directory() {
        let cache = scratch("legacy");
        let pid = 4_000_002u32;
        // A Beta 8.1 (v3) install left a single regular file where `cmd/` now goes.
        fs::write(cmd_root(&cache), "toggle\n").unwrap();
        assert!(!ensure_private_dir(&cmd_dir(&cache, pid)), "ENOTDIR before the migration");
        let err = send_cmd(&cache, pid, "show", "-", "-", "-").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "clean report, not a raw ENOTDIR");
        assert!(ensure_cmd_root(&cache));
        let m = fs::symlink_metadata(cmd_root(&cache)).unwrap();
        assert!(m.file_type().is_dir());
        assert_eq!(m.mode() & 0o777, 0o700);
        // The layer can now create its own directory and commands arrive.
        let dir = cmd_dir(&cache, pid);
        assert!(ensure_private_dir(&dir));
        let n = send_cmd(&cache, pid, "show", "-", "-", "-").unwrap();
        let got = drain_cmds(&dir);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].action.as_str(), got[0].nonce.as_str()), ("show", n.as_str()));
        // Idempotent: an existing directory is kept as is (with its contents).
        fs::write(dir.join("keep"), "x").unwrap();
        assert!(!remove_legacy_cmd_file(&cache) && ensure_cmd_root(&cache));
        assert!(dir.join("keep").exists());
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn symlinked_cmd_root_is_never_removed_or_followed() {
        let cache = scratch("cmdlink");
        let outside = std::env::temp_dir().join(format!("nfua-hud-ipc-target-{}", std::process::id()));
        fs::write(&outside, "precious\n").unwrap();
        std::os::unix::fs::symlink(&outside, cmd_root(&cache)).unwrap();
        assert!(!remove_legacy_cmd_file(&cache));
        assert!(!ensure_cmd_root(&cache), "a symlink is not a command root");
        assert!(fs::symlink_metadata(cmd_root(&cache)).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "precious\n");
        // A symlink to a directory is refused as well (no commands through foreign paths).
        let _ = fs::remove_file(cmd_root(&cache));
        let dir_target = cache.join("elsewhere");
        assert!(ensure_private_dir(&dir_target));
        std::os::unix::fs::symlink(&dir_target, cmd_root(&cache)).unwrap();
        assert!(!ensure_cmd_root(&cache));
        assert!(fs::symlink_metadata(cmd_root(&cache)).unwrap().file_type().is_symlink());
        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn heartbeat_roundtrip_and_target_selection() {
        let hb = format_heartbeat(&HeartbeatFields {
            state: "READY",
            pid: 42,
            start: 777,
            proc_name: "dota2".into(),
            api: "VULKAN",
            fps: 141.04,
            nvml: true,
            hud: false,
            rec: false,
            preset: HudPreset::Minimalist,
            limit: 141,
            presents: 9000,
            sw: 1920,
            sh: 1080,
            s2: true,
            zoom: 125,
            build: "0.1.0-abc1234",
            vsync: VsyncMode::Mailbox,
            vsync_active: "immediate",
            ack: String::new(),
        });
        assert_eq!(
            hb,
            "READY pid=42 start=777 proc=dota2 api=VULKAN fps=141.0 nvml=1 hud=0 rec=0 preset=minimalist limit=141 presents=9000 sw=1920 sh=1080 s2=1 zoom=125 build=0.1.0-abc1234 vsync=mailbox vsync_active=immediate ack=-\n"
        );
        let l = parse_live(&hb);
        assert_eq!((l.pid, l.start, l.fps, l.zoom, l.s2), (42, 777, 141.0, 125, Some(true)));
        assert_eq!((l.vsync.as_str(), l.vsync_active.as_str()), ("mailbox", "immediate"));

        let mk = |pid, proc_name: &str, fps, alive| LiveEntry {
            pid,
            proc_name: proc_name.into(),
            fps,
            alive,
            state: "READY".into(),
            ..LiveEntry::default()
        };
        let es = vec![mk(1, "Battle.net", 30.0, true), mk(2, "Overwatch", 240.0, true), mk(3, "dead", 999.0, false)];
        assert_eq!(select(&es, &Target::Auto)[0].pid, 2, "most active wins, dead never");
        assert_eq!(select(&es, &Target::All).len(), 2);
        assert_eq!(select(&es, &Target::Proc("overwatch.exe".into()))[0].pid, 2);
        assert!(select(&es, &Target::Pid(3)).is_empty());
    }

    #[test]
    fn list_live_prunes_dead_and_reused_pids() {
        let cache = scratch("list");
        let me = std::process::id();
        let start = proc_start_ticks(me).unwrap();
        write_atomic_private(&live_path(&cache, me), &format!("READY pid={me} start={start} proc=t hud=1\n")).unwrap();
        // Same pid, other start time: a reused pid -> pruned.
        let fake = 4_000_001u32;
        write_atomic_private(&live_path(&cache, fake), &format!("READY pid={fake} start=1 proc=x\n")).unwrap();
        assert!(ensure_private_dir(&cmd_dir(&cache, fake)));
        let l = list_live(&cache);
        assert_eq!(l.len(), 1);
        assert!(l[0].online() && l[0].pid == me);
        assert!(!live_path(&cache, fake).exists() && !cmd_dir(&cache, fake).exists());
        // Symlinked heartbeat is never read.
        let _ = fs::remove_file(live_path(&cache, me));
        std::os::unix::fs::symlink("/etc/hostname", live_path(&cache, me)).unwrap();
        assert!(list_live(&cache).is_empty());
        let _ = fs::remove_dir_all(&cache);
    }
}
