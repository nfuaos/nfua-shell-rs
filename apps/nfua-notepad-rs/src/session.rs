//! Crash-safe unsaved session journal in `~/.local/share/nfua/notepad/sessions/`
//! matching `nfua-notepad/session.py` semantics:
//! - Periodic atomic snapshots of dirty buffers (`<sid>.<gen>.txt` + `<sid>.json`)
//! - Process ownership (`pid`, `/proc/<pid>/stat` start time, kernel `boot_id`)
//! - Orphan discovery and atomic claim (`restore.lock` via `flock`)
//! - Keeps previous generation as fallback and cleans up on save/close/discard.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::doc::{Document, Encoding, Eol, Pos};

const SESSION_VERSION: u32 = 1;
const SNAPSHOT_DEBOUNCE: Duration = Duration::from_millis(1500);
static ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn sessions_dir() -> PathBuf {
    if let Ok(d) = env::var("NFUA_NOTEPAD_SESSIONS") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    paths::xdg_base(XdgKind::Data)
        .join("nfua")
        .join("notepad")
        .join("sessions")
}

pub fn ensure_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create sessions dir: {e}"))?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn proc_start_time(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
    fields.get(19)?.parse::<u64>().ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerInfo {
    pub pid: i32,
    pub start: Option<u64>,
    pub boot: String,
}

impl OwnerInfo {
    pub fn current() -> Self {
        let pid = std::process::id() as i32;
        Self {
            pid,
            start: proc_start_time(pid),
            boot: boot_id(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "start": self.start,
            "boot": self.boot,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let pid = obj.get("pid")?.as_i64()? as i32;
        let start = obj.get("start").and_then(Value::as_u64);
        let boot = obj.get("boot")?.as_str()?.to_string();
        Some(Self { pid, start, boot })
    }

    pub fn is_alive(&self) -> bool {
        let cur_boot = boot_id();
        if self.boot.is_empty() || self.boot != cur_boot {
            return false;
        }
        match (self.start, proc_start_time(self.pid)) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => false,
        }
    }
}

pub fn new_session_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;
    let mix = now ^ (pid << 32) ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    format!("{:016x}", mix as u64)
}

fn fnv1a_hex(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn atomic_write_0600(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("sess");
    let (tmp, mut f) = crate::doc::create_unique_temp(parent, stem, "tmp")
        .map_err(|e| format!("create tmp: {e}"))?;
    let mut guard = crate::doc::TempGuard(Some(tmp.clone()));
    f.write_all(data).map_err(|e| format!("write tmp: {e}"))?;
    let _ = f.sync_all();
    drop(f);
    fs::rename(&tmp, path).map_err(|e| format!("rename tmp: {e}"))?;
    guard.0 = None;
    Ok(())
}

fn fsync_dir(dir: &Path) {
    if let Ok(f) = fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

fn snapshot_gen(name: &str) -> i64 {
    // `<sid>.<gen>.txt`
    let mut parts = name.rsplit('.');
    let _ext = parts.next();
    parts
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(-1)
}

fn list_snapshots(dir: &Path, sid: &str) -> Vec<String> {
    let prefix = format!("{sid}.");
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        if let Some(name) = ent.file_name().to_str() {
            if name.starts_with(&prefix) && name.ends_with(".txt") {
                out.push(name.to_string());
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct SessionEntry {
    pub sid: String,
    pub dir: PathBuf,
    pub path: Option<PathBuf>,
    pub encoding: Encoding,
    pub default_eol: Eol,
    pub cursor: Pos,
    pub text_file: Option<String>,
    pub checksum: Option<String>,
    pub length: Option<usize>,
    pub owner: Option<OwnerInfo>,
    pub closed: bool,
    pub timestamp: f64,
}

impl SessionEntry {
    pub fn load_text(&self) -> Result<String, String> {
        let verify_and_read = |fname: &str, expect_hash: Option<&str>, expect_len: Option<usize>| -> Result<String, String> {
            let raw = fs::read(self.dir.join(fname)).map_err(|e| format!("read {fname}: {e}"))?;
            if let Some(len) = expect_len {
                if raw.len() != len {
                    return Err("snapshot length mismatch".into());
                }
            }
            if let Some(h) = expect_hash {
                if fnv1a_hex(&raw) != h {
                    return Err("snapshot checksum mismatch".into());
                }
            }
            Ok(String::from_utf8_lossy(&raw).into_owned())
        };

        if let Some(ref tf) = self.text_file {
            if let Ok(t) = verify_and_read(tf, self.checksum.as_deref(), self.length) {
                return Ok(t);
            }
        }
        let mut snaps = list_snapshots(&self.dir, &self.sid);
        snaps.sort_by_key(|n| -snapshot_gen(n));
        for name in snaps {
            if let Ok(t) = verify_and_read(&name, None, None) {
                return Ok(t);
            }
        }
        Err("no readable session snapshot".into())
    }

    pub fn to_document(&self) -> Result<Document, String> {
        let text = self.load_text()?;
        Ok(Document::from_restored(
            &text,
            self.path.clone(),
            self.encoding,
            self.default_eol,
            self.cursor,
        ))
    }
}

pub struct ClaimGuard {
    file: fs::File,
}

impl ClaimGuard {
    pub fn acquire(dir: &Path) -> Result<Self, String> {
        ensure_dir(dir)?;
        let lock_path = dir.join("restore.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|e| format!("open restore.lock: {e}"))?;
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        }
        Ok(Self { file })
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub fn save_snapshot(
    dir: &Path,
    sid: &str,
    doc: &Document,
    closed: bool,
) -> Result<(), String> {
    ensure_dir(dir)?;
    let old_snaps = list_snapshots(dir, sid);
    let next_gen = old_snaps
        .iter()
        .map(|n| snapshot_gen(n))
        .max()
        .unwrap_or(0)
        + 1;
    let text_name = format!("{sid}.{next_gen}.txt");
    let text = doc.joined_text();
    let bytes = text.as_bytes();
    let hash = fnv1a_hex(bytes);
    atomic_write_0600(&dir.join(&text_name), bytes)?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let owner_val = if closed {
        Value::Null
    } else {
        OwnerInfo::current().to_json()
    };
    let meta = json!({
        "version": SESSION_VERSION,
        "owner": owner_val,
        "closed": closed,
        "path": doc.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "encoding": doc.encoding.key(),
        "default_eol": doc.default_eol.key_name(),
        "cur_line": doc.cur.line,
        "cur_col": doc.cur.col,
        "text": text_name,
        "fnv1a": hash,
        "length": bytes.len(),
        "time": now,
    });
    let meta_bytes = serde_json::to_vec(&meta).map_err(|e| format!("serialize meta: {e}"))?;
    atomic_write_0600(&dir.join(format!("{sid}.json")), &meta_bytes)?;
    fsync_dir(dir);

    // Keep newest + previous generation; prune older snapshots
    let mut older: Vec<String> = old_snaps
        .into_iter()
        .filter(|n| n != &text_name)
        .collect();
    older.sort_by_key(|n| snapshot_gen(n));
    if older.len() > 1 {
        for stale in &older[..older.len() - 1] {
            let _ = fs::remove_file(dir.join(stale));
        }
    }
    Ok(())
}

/// Autosave state of the running window's unsaved text.
pub struct SessionSaver {
    enabled: bool,
    dir: PathBuf,
    sid: String,
    pub has_entry: bool,
    last_save: Instant,
    last_sig: Option<(usize, usize, usize)>,
}

impl SessionSaver {
    pub fn new(enabled: bool, dir: PathBuf, sid: String, has_entry: bool) -> Self {
        Self {
            enabled,
            dir,
            sid,
            has_entry,
            last_save: Instant::now(),
            last_sig: None,
        }
    }

    fn signature(doc: &Document) -> (usize, usize, usize) {
        (
            doc.lines.len(),
            doc.lines.iter().map(String::len).sum::<usize>(),
            doc.cur.line ^ (doc.cur.col << 16),
        )
    }

    /// Save now, without the debounce. Call it before anything that blocks the main loop, such
    /// as a menu: the text cannot change while it is open, so this snapshot is complete.
    pub fn save_now(&mut self, doc: &Document, restore_unsaved: bool) -> bool {
        if !self.enabled || !restore_unsaved || !doc.is_modified() {
            return false;
        }
        if save_snapshot(&self.dir, &self.sid, doc, false).is_err() {
            return false;
        }
        self.has_entry = true;
        self.last_sig = Some(Self::signature(doc));
        self.last_save = Instant::now();
        true
    }

    /// Time until the debounced snapshot of [`Self::tick`] is due, or `None` when nothing is
    /// waiting to be saved (the main loop can then sleep without a timeout).
    pub fn pending_in(&self, doc: &Document, restore_unsaved: bool) -> Option<Duration> {
        if !self.enabled || !restore_unsaved || !doc.is_modified() {
            return None;
        }
        if self.last_sig == Some(Self::signature(doc)) {
            return None;
        }
        Some(SNAPSHOT_DEBOUNCE.saturating_sub(self.last_save.elapsed()))
    }

    /// Main loop tick: debounced save of changed text, or removal of an entry that is no longer
    /// needed.
    pub fn tick(&mut self, doc: &Document, restore_unsaved: bool) {
        if !self.enabled {
            return;
        }
        if restore_unsaved && doc.is_modified() {
            if self.last_save.elapsed() >= SNAPSHOT_DEBOUNCE
                && self.last_sig != Some(Self::signature(doc))
            {
                self.save_now(doc, restore_unsaved);
            }
        } else if self.has_entry {
            remove_entry(&self.dir, &self.sid);
            self.has_entry = false;
            self.last_sig = None;
        }
    }
}

pub fn remove_entry(dir: &Path, sid: &str) {
    let _ = fs::remove_file(dir.join(format!("{sid}.json")));
    for snap in list_snapshots(dir, sid) {
        let _ = fs::remove_file(dir.join(snap));
    }
    if let Ok(rd) = fs::read_dir(dir) {
        let prefix = format!("{sid}.");
        for ent in rd.flatten() {
            if let Some(name) = ent.file_name().to_str() {
                if name.starts_with(&prefix) && name.ends_with(".tmp") {
                    let _ = fs::remove_file(ent.path());
                }
            }
        }
    }
}

pub fn list_entries(dir: &Path) -> Vec<SessionEntry> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut by_sid: std::collections::BTreeMap<String, SessionEntry> =
        std::collections::BTreeMap::new();
    let mut snap_sids: Vec<String> = Vec::new();

    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(name) = fname.to_str() else { continue };
        if let Some(sid) = name.strip_suffix(".json") {
            let parsed = fs::read_to_string(ent.path())
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let entry = if let Some(v) = parsed {
                SessionEntry {
                    sid: sid.to_string(),
                    dir: dir.to_path_buf(),
                    path: v
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from),
                    encoding: v
                        .get("encoding")
                        .and_then(Value::as_str)
                        .and_then(Encoding::from_key)
                        .unwrap_or(Encoding::Utf8),
                    default_eol: v
                        .get("default_eol")
                        .and_then(Value::as_str)
                        .and_then(Eol::from_setting)
                        .unwrap_or(Eol::Lf),
                    cursor: Pos::new(
                        v.get("cur_line").and_then(Value::as_u64).unwrap_or(0) as usize,
                        v.get("cur_col").and_then(Value::as_u64).unwrap_or(0) as usize,
                    ),
                    text_file: v.get("text").and_then(Value::as_str).map(ToOwned::to_owned),
                    checksum: v.get("fnv1a").and_then(Value::as_str).map(ToOwned::to_owned),
                    length: v.get("length").and_then(Value::as_u64).map(|n| n as usize),
                    owner: v.get("owner").and_then(OwnerInfo::from_json),
                    closed: v.get("closed").and_then(Value::as_bool).unwrap_or(false),
                    timestamp: v.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                }
            } else {
                SessionEntry {
                    sid: sid.to_string(),
                    dir: dir.to_path_buf(),
                    path: None,
                    encoding: Encoding::Utf8,
                    default_eol: Eol::Lf,
                    cursor: Pos::new(0, 0),
                    text_file: None,
                    checksum: None,
                    length: None,
                    owner: None,
                    closed: false,
                    timestamp: 0.0,
                }
            };
            by_sid.insert(sid.to_string(), entry);
        } else if name.ends_with(".txt") {
            if let Some(sid) = name.split('.').next() {
                if !sid.is_empty() {
                    snap_sids.push(sid.to_string());
                }
            }
        }
    }

    for sid in snap_sids {
        by_sid.entry(sid.clone()).or_insert_with(|| SessionEntry {
            sid,
            dir: dir.to_path_buf(),
            path: None,
            encoding: Encoding::Utf8,
            default_eol: Eol::Lf,
            cursor: Pos::new(0, 0),
            text_file: None,
            checksum: None,
            length: None,
            owner: None,
            closed: false,
            timestamp: 0.0,
        });
    }

    by_sid.into_values().collect()
}

pub fn find_orphans(dir: &Path) -> Vec<SessionEntry> {
    let mut out: Vec<SessionEntry> = list_entries(dir)
        .into_iter()
        .filter(|e| e.closed || !e.owner.as_ref().is_some_and(OwnerInfo::is_alive))
        .collect();
    out.sort_by(|a, b| {
        b.timestamp
            .partial_cmp(&a.timestamp)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

pub fn claim_entry(entry: &mut SessionEntry) -> Result<(), String> {
    let meta_path = entry.dir.join(format!("{}.json", entry.sid));
    let mut obj = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let me = OwnerInfo::current();
    obj.insert("owner".into(), me.to_json());
    obj.insert("closed".into(), Value::Bool(false));
    let bytes = serde_json::to_vec(&Value::Object(obj))
        .map_err(|e| format!("serialize claimed meta: {e}"))?;
    atomic_write_0600(&meta_path, &bytes)?;
    entry.owner = Some(me);
    entry.closed = false;
    Ok(())
}

pub fn discard_orphans(dir: &Path) -> usize {
    let orphans = find_orphans(dir);
    let n = orphans.len();
    for e in orphans {
        remove_entry(dir, &e.sid);
    }
    n
}
