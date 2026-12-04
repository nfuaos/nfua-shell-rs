//! Unified registry tree over real settings stores with 3-tier guards,
//! fsync'd undo journal, batch rollback, export/import, and depth-first search.

use crate::guards::{self, GuardLevel, Rule};
use crate::nfua_config::{NfuaConfigStore, APPS_KEY};
use crate::stores::{self, AppsStore, DconfStore, DconfSystem, StoreError};
use crate::values::{BadValue, Val};
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const HKCU: &str = "HKEY_CURRENT_USER";
pub const HKLM: &str = "HKEY_LOCAL_MACHINE";
pub const HIVES: &[&str] = &[HKCU, HKLM];
pub const COMPUTER: &str = "Computer";
pub const SHELL_KEY: &str = "NFUA";
pub const HEADER: &str = "NFUA Registry Editor Version 1.0";

pub type KeyPath = Vec<String>;
pub type RegOp = (KeyPath, String, Option<Val>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreId {
    Nfua,
    NfuaSystem,
    Dconf,
    DconfSystem,
    Apps,
}

impl StoreId {
    pub fn id_str(self) -> &'static str {
        match self {
            Self::Nfua => "nfua",
            Self::NfuaSystem => "nfua-system",
            Self::Dconf => "dconf",
            Self::DconfSystem => "dconf-system",
            Self::Apps => "apps",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Self::Nfua => "NFUA OS settings file",
            Self::NfuaSystem => "NFUA OS system defaults",
            Self::Dconf => "dconf user database",
            Self::DconfSystem => "dconf system databases",
            Self::Apps => "the app's own options, changed through its --set",
        }
    }

    pub fn writable(self) -> bool {
        matches!(self, Self::Nfua | Self::Dconf | Self::Apps)
    }

    pub fn atomic_many(self) -> bool {
        matches!(self, Self::Dconf)
    }
}

/// Errors raised by `Registry` write/mutation methods.
#[derive(Debug, Clone)]
pub enum RegError {
    /// A red-guarded change requires explicit confirmation (`force_red`).
    NeedsConfirm(String, #[allow(dead_code)] &'static Rule),
    /// Refused (read-only, warn without confirmation, invalid name, or blocking journal entry).
    Refused(String, #[allow(dead_code)] Option<&'static Rule>),
    /// Backend store I/O or D-Bus error.
    Store(StoreError),
    /// Export/import parse error.
    Bad(BadValue),
    /// Filesystem I/O error (e.g. journal write).
    Io(String),
}

impl std::fmt::Display for RegError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsConfirm(s, _) | Self::Refused(s, _) | Self::Io(s) => f.write_str(s),
            Self::Store(e) => write!(f, "{e}"),
            Self::Bad(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RegError {}

impl From<StoreError> for RegError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<BadValue> for RegError {
    fn from(e: BadValue) -> Self {
        Self::Bad(e)
    }
}

pub fn path_text(path: &[String]) -> String {
    path.join("\\")
}

pub fn computer_path_text(path: &[String]) -> String {
    if path.is_empty() {
        COMPUTER.to_string()
    } else {
        format!("{}\\{}", COMPUTER, path.join("\\"))
    }
}

/// Parse `'Computer\HKCU\Software/NFUA'` -> `["HKEY_CURRENT_USER", "Software", "NFUA"]`.
pub fn parse_path(text: &str) -> KeyPath {
    let t = text.trim().trim_matches('"').trim();
    let replaced = t.replace('/', "\\");
    let mut parts: Vec<String> = replaced
        .split('\\')
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect();
    if parts
        .first()
        .map(|p| p.eq_ignore_ascii_case(COMPUTER))
        .unwrap_or(false)
    {
        parts.remove(0);
    }
    if let Some(first) = parts.first_mut() {
        let up = first.to_ascii_uppercase();
        if up == "HKCU" || up == HKCU {
            *first = HKCU.to_string();
        } else if up == "HKLM" || up == HKLM {
            *first = HKLM.to_string();
        }
    }
    parts
}

/// Strict read-only session gate:
/// - `NFUA_REGEDIT_READONLY=1` always forces read-only.
/// - Any `CLAUDE*`, `ANTIGRAVITY_*`, `AGY_*`, or `NFUA_AUTOMATION` variable in THIS process's
///   own environment on the real session bus (or when `DBUS_SESSION_BUS_ADDRESS` is unset)
///   enforces read-only mode so automated agent sessions never mutate real desktop settings.
/// - A private test bus (not containing `/run/user/<uid>/bus`) stays writable for tests.
pub fn session_guard() -> Option<String> {
    if env::var("NFUA_REGEDIT_READONLY")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return Some("Started read-only (NFUA_REGEDIT_READONLY).".into());
    }
    let has_agent_env = env::vars().any(|(k, v)| {
        !v.is_empty()
            && (k.starts_with("CLAUDE")
                || k.starts_with("ANTIGRAVITY_")
                || k.starts_with("AGY_")
                || (k == "NFUA_AUTOMATION" && v != "0"))
    });
    if !has_agent_env {
        return None;
    }
    let addr = env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let uid = paths::real_uid();
    let real_bus = format!("/run/user/{uid}/bus");
    if addr.is_empty() || addr.contains(&real_bus) {
        return Some(
            "Started from an automated session on the real desktop: read-only. An automation session never edits real settings; changes are the user's own."
                .into(),
        );
    }
    None
}

// ====================================================================== Journal

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalRow {
    pub path: String,
    pub name: String,
    pub store: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JournalEntry {
    pub id: u64,
    pub time: String,
    pub what: String,
    pub rows: Vec<JournalRow>,
    pub done: Option<bool>,
    pub error: Option<String>,
    pub undone_by: Option<u64>,
    pub state: Option<String>,
    pub applied: Option<Vec<usize>>,
}

#[cfg(test)]
thread_local! {
    /// Tests: this thread's own journal (each test runs on its own thread, so parallel tests never
    /// see each other's changes, and no test ever writes the real journal).
    pub static TEST_JOURNAL: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn test_journal_path() -> Option<PathBuf> {
    Some(TEST_JOURNAL.with(|j| j.borrow().clone()).unwrap_or_else(|| {
        env::temp_dir()
            .join(format!("nfua-regedit-test-journal-{}", std::process::id()))
            .join("changes.jsonl")
    }))
}

pub fn journal_path() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = test_journal_path() {
        return p;
    }
    if let Ok(over) = env::var("NFUA_REGEDIT_JOURNAL") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::app_dir(XdgKind::Data, "regedit")
        .unwrap_or_else(|_| stores::home_dir().join(".local/share/nfua/regedit"))
        .join("changes.jsonl")
}

fn format_local_now() -> String {
    // SAFETY: standard POSIX localtime_r on current epoch time.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// Write a `.reg` export file with owner-only `0o600` permissions and `O_NOFOLLOW`.
pub fn write_export_file(path: &Path, text: &str) -> io::Result<()> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: valid CString pointer and POSIX open/fchmod flags.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened valid file descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    // SAFETY: `fd` is valid and owned by `file`.
    if unsafe { libc::fchmod(fd, 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(())
}

fn journal_append(val: &serde_json::Value, sync: bool) -> io::Result<()> {
    let p = journal_path();
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            let cdir = CString::new(parent.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "dir contains NUL"))?;
            // SAFETY: open parent directory with O_DIRECTORY | O_NOFOLLOW and tighten to 0700.
            let dfd = unsafe {
                libc::open(
                    cdir.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if dfd < 0 {
                return Err(io::Error::last_os_error());
            }
            let rc = unsafe { libc::fchmod(dfd, 0o700) };
            unsafe { libc::close(dfd) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let cpath = CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: append with O_NOFOLLOW and tighten to 0600.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid newly opened descriptor.
    let mut file = unsafe { File::from_raw_fd(fd) };
    if unsafe { libc::fchmod(fd, 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut line = serde_json::to_string(val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.flush()?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

pub fn journal_read() -> Vec<JournalEntry> {
    let mut entries: Vec<JournalEntry> = Vec::new();
    let mut by_id: HashMap<u64, usize> = HashMap::new();
    // Lossy: one damaged byte (a crash mid-write, disk trouble) must not hide the whole journal,
    // which would block Undo and restart the change numbers at #1.
    let Ok(bytes) = fs::read(journal_path()) else {
        return entries;
    };
    let raw = String::from_utf8_lossy(&bytes);
    for line in raw.lines() {
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(obj) = d.as_object() else {
            continue;
        };
        if let Some(rows_val) = obj.get("rows") {
            let id = obj.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let time = obj
                .get("time")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let what = obj
                .get("what")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let rows: Vec<JournalRow> =
                serde_json::from_value(rows_val.clone()).unwrap_or_default();
            let idx = entries.len();
            entries.push(JournalEntry {
                id,
                time,
                what,
                rows,
                done: obj.get("done").and_then(|v| v.as_bool()),
                error: obj.get("error").and_then(|v| v.as_str()).map(String::from),
                undone_by: obj.get("undone_by").and_then(|v| v.as_u64()),
                state: obj.get("state").and_then(|v| v.as_str()).map(String::from),
                applied: obj.get("applied").and_then(|v| {
                    v.as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_u64().map(|n| n as usize)).collect())
                }),
            });
            by_id.insert(id, idx);
        } else if let Some(pid) = obj.get("progress").and_then(|v| v.as_u64()) {
            if let Some(&idx) = by_id.get(&pid) {
                entries[idx].applied = obj.get("applied").and_then(|v| {
                    v.as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_u64().map(|n| n as usize)).collect())
                });
            }
        } else if let Some(mid) = obj.get("mark").and_then(|v| v.as_u64()) {
            if let Some(&idx) = by_id.get(&mid) {
                entries[idx].done = obj.get("done").and_then(|v| v.as_bool());
                entries[idx].error = obj.get("error").and_then(|v| v.as_str()).map(String::from);
                if let Some(st) = obj.get("state").and_then(|v| v.as_str()) {
                    entries[idx].state = Some(st.to_string());
                }
                if let Some(app) = obj.get("applied").and_then(|v| v.as_array()) {
                    entries[idx].applied = Some(
                        app.iter()
                            .filter_map(|x| x.as_u64().map(|n| n as usize))
                            .collect(),
                    );
                }
            }
        } else if let Some(uid) = obj.get("undone").and_then(|v| v.as_u64()) {
            if let Some(&idx) = by_id.get(&uid) {
                entries[idx].undone_by = obj.get("by").and_then(|v| v.as_u64());
            }
        }
    }
    entries
}

pub fn journal_add(what: &str, rows: Vec<JournalRow>) -> io::Result<JournalEntry> {
    let next_id = journal_read()
        .iter()
        .map(|e| e.id)
        .max()
        .map(|m| m + 1)
        .unwrap_or(1);
    let time = format_local_now();
    let rec = json!({
        "id": next_id,
        "time": time,
        "what": what,
        "rows": rows,
        "pid": std::process::id(),
    });
    journal_append(&rec, true)?;
    Ok(JournalEntry {
        id: next_id,
        time,
        what: what.to_string(),
        rows,
        done: None,
        error: None,
        undone_by: None,
        state: None,
        applied: Some(Vec::new()),
    })
}

pub fn journal_progress(entry_id: u64, applied: &[usize]) -> io::Result<()> {
    journal_append(&json!({ "progress": entry_id, "applied": applied }), false)
}

pub fn journal_mark(
    entry_id: u64,
    done: bool,
    error: Option<&str>,
    state: Option<&str>,
    applied: Option<&[usize]>,
) -> io::Result<()> {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut obj = serde_json::Map::new();
    obj.insert("mark".into(), json!(entry_id));
    obj.insert("done".into(), json!(done));
    obj.insert("t".into(), json!(t));
    if let Some(err) = error {
        if !err.is_empty() {
            obj.insert("error".into(), json!(err));
        }
    }
    if let Some(st) = state {
        obj.insert("state".into(), json!(st));
    }
    if let Some(app) = applied {
        obj.insert("applied".into(), json!(app));
    }
    journal_append(&serde_json::Value::Object(obj), true)
}

pub fn journal_note_undo(entry_id: u64, by: u64) -> io::Result<()> {
    journal_append(&json!({ "undone": entry_id, "by": by }), true)
}

fn is_clean_failure(e: &JournalEntry) -> bool {
    if e.done != Some(false) {
        return false;
    }
    if e.applied.as_ref().map(|a| !a.is_empty()).unwrap_or(false) {
        return false;
    }
    match e.state.as_deref() {
        Some("failed" | "rolled_back") => true,
        None if e.rows.len() <= 1 => true,
        _ => false,
    }
}

pub fn journal_incomplete_entry() -> Option<JournalEntry> {
    for e in journal_read().into_iter().rev() {
        if e.undone_by.is_some() {
            continue;
        }
        if e.done == Some(true) {
            if e.what == "Undo" {
                continue;
            }
            return None;
        }
        if is_clean_failure(&e) {
            continue;
        }
        return Some(e);
    }
    None
}

pub fn journal_last_undoable() -> Option<JournalEntry> {
    for e in journal_read().into_iter().rev() {
        if e.undone_by.is_some() {
            continue;
        }
        if e.done == Some(true) {
            if e.what == "Undo" {
                continue;
            }
            return Some(e);
        }
        if is_clean_failure(&e) {
            continue;
        }
        return None;
    }
    None
}

// ====================================================================== Find result

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindHit {
    Key(KeyPath),
    Value(KeyPath, String),
}

// ====================================================================== Registry

pub struct Registry {
    pub nfua: NfuaConfigStore,
    pub nfua_sys: NfuaConfigStore,
    pub dconf: DconfStore,
    pub dconf_sys: DconfSystem,
    pub apps: AppsStore,
    pub pending: BTreeSet<KeyPath>,
    pub readonly: Option<String>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            nfua: NfuaConfigStore::user(),
            nfua_sys: NfuaConfigStore::system(),
            dconf: DconfStore::new(),
            dconf_sys: DconfSystem::new(),
            apps: AppsStore::new(),
            pending: BTreeSet::new(),
            readonly: session_guard(),
        }
    }

    pub fn is_fixed_key(path: &[String]) -> bool {
        match path.len() {
            0 => true,
            1 => path[0] == HKCU || path[0] == HKLM,
            2 => (path[0] == HKCU && path[1] == "Software")
                || (path[0] == HKLM && path[1] == "SOFTWARE"),
            _ => false,
        }
    }

    pub fn is_mount_root(path: &[String]) -> bool {
        match path.len() {
            3 => {
                (path[0] == HKCU
                    && path[1] == "Software"
                    && matches!(path[2].as_str(), "dconf" | SHELL_KEY))
                    || (path[0] == HKLM
                        && path[1] == "SOFTWARE"
                        && matches!(path[2].as_str(), "dconf" | SHELL_KEY))
            }
            4 => path[0] == HKCU && path[1] == "Software" && path[2] == SHELL_KEY && path[3] == APPS_KEY,
            _ => false,
        }
    }

    pub fn resolve(&self, path: &[String]) -> Option<(StoreId, Vec<String>)> {
        if path.len() < 3 {
            return None;
        }
        let store = match (path[0].as_str(), path[1].as_str(), path[2].as_str()) {
            (HKCU, "Software", SHELL_KEY) => {
                if path.get(3).map(String::as_str) == Some(APPS_KEY) {
                    return Some((StoreId::Apps, path[4..].to_vec()));
                }
                StoreId::Nfua
            }
            (HKCU, "Software", "dconf") => StoreId::Dconf,
            (HKLM, "SOFTWARE", SHELL_KEY) => StoreId::NfuaSystem,
            (HKLM, "SOFTWARE", "dconf") => StoreId::DconfSystem,
            _ => return None,
        };
        Some((store, path[3..].to_vec()))
    }

    pub fn refresh(&mut self) {
        self.nfua.refresh();
        self.nfua_sys.refresh();
        self.dconf.refresh();
        self.dconf_sys.refresh();
        self.apps.refresh();
    }

    pub fn keys(&mut self, path: &[String]) -> Vec<String> {
        if path.is_empty() {
            return vec![HKCU.to_string(), HKLM.to_string()];
        }
        if path.len() == 1 && path[0] == HKCU {
            return vec!["Software".to_string()];
        }
        if path.len() == 2 && path[0] == HKCU && path[1] == "Software" {
            return vec!["dconf".to_string(), SHELL_KEY.to_string()];
        }
        if path.len() == 1 && path[0] == HKLM {
            return vec!["SOFTWARE".to_string()];
        }
        if path.len() == 2 && path[0] == HKLM && path[1] == "SOFTWARE" {
            return vec!["dconf".to_string(), SHELL_KEY.to_string()];
        }
        let mut names = if let Some((sid, sub)) = self.resolve(path) {
            match sid {
                StoreId::Nfua => {
                    let mut k = self.nfua.keys(&sub);
                    // The live app options sit next to the settings files (only when there are any).
                    if sub.is_empty() && !self.apps.keys(&[]).is_empty() {
                        k.push(APPS_KEY.to_string());
                    }
                    k
                }
                StoreId::NfuaSystem => self.nfua_sys.keys(&sub),
                StoreId::Dconf => self.dconf.keys(&sub),
                StoreId::DconfSystem => self.dconf_sys.keys(&sub),
                StoreId::Apps => self.apps.keys(&sub),
            }
        } else {
            Vec::new()
        };
        for p in &self.pending {
            if p.len() == path.len() + 1 && p[..path.len()] == *path {
                let last = &p[p.len() - 1];
                if !names.contains(last) {
                    names.push(last.clone());
                }
            }
        }
        names.sort_by_key(|a| a.to_lowercase());
        names
    }

    pub fn has_children(&mut self, path: &[String]) -> bool {
        !self.keys(path).is_empty()
    }

    /// Read the store behind `path` now, so read-only checks know its settings files.
    fn load_store(&mut self, path: &[String]) {
        match self.resolve(path) {
            Some((StoreId::Nfua, _)) => self.nfua.load(),
            Some((StoreId::NfuaSystem, _)) => self.nfua_sys.load(),
            _ => {}
        }
    }

    pub fn values(&mut self, path: &[String]) -> BTreeMap<String, Val> {
        let Some((sid, sub)) = self.resolve(path) else {
            return BTreeMap::new();
        };
        match sid {
            StoreId::Nfua => self.nfua.values(&sub),
            StoreId::NfuaSystem => self.nfua_sys.values(&sub),
            StoreId::Dconf => self.dconf.values(&sub),
            StoreId::DconfSystem => self.dconf_sys.values(&sub),
            StoreId::Apps => self.apps.values(&sub),
        }
    }

    pub fn get(&mut self, path: &[String], name: &str) -> Option<Val> {
        self.values(path).remove(name)
    }

    pub fn exists(&mut self, path: &[String]) -> bool {
        if Self::is_fixed_key(path) || self.pending.contains(path) {
            return true;
        }
        let Some((sid, sub)) = self.resolve(path) else {
            return false;
        };
        match sid {
            StoreId::Nfua => self.nfua.has_key(&sub),
            StoreId::NfuaSystem => self.nfua_sys.has_key(&sub),
            StoreId::Dconf => self.dconf.has_key(&sub),
            StoreId::DconfSystem => self.dconf_sys.has_key(&sub),
            StoreId::Apps => self.apps.has_key(&sub),
        }
    }

    /// Resolve a typed path (exact match first, then case-insensitive).
    /// Returns `(longest_existing_prefix, first_missing_name)`.
    pub fn find_path(&mut self, path: &[String]) -> (KeyPath, Option<String>) {
        let mut out: KeyPath = Vec::new();
        for name in path {
            let mut next = out.clone();
            next.push(name.clone());
            if self.exists(&next) {
                out = next;
                continue;
            }
            let kids = self.keys(&out);
            if let Some(hit) = kids.into_iter().find(|k| k.eq_ignore_ascii_case(name)) {
                out.push(hit);
                continue;
            }
            return (out, Some(name.clone()));
        }
        (out, None)
    }

    pub fn note(&self, path: &[String]) -> &'static str {
        self.resolve(path).map(|(sid, _)| sid.note()).unwrap_or("")
    }

    pub fn store_error(&self, path: &[String]) -> Option<&str> {
        let (sid, _) = self.resolve(path)?;
        match sid {
            StoreId::Nfua => self.nfua.error.as_deref(),
            StoreId::NfuaSystem => self.nfua_sys.error.as_deref(),
            StoreId::Dconf => self.dconf.error.as_deref(),
            StoreId::DconfSystem => self.dconf_sys.error.as_deref(),
            StoreId::Apps => self.apps.error.as_deref(),
        }
    }

    pub fn readonly_reason(&self, path: &[String]) -> Option<String> {
        if let Some(ref ro) = self.readonly {
            return Some(ro.clone());
        }
        let Some((sid, sub)) = self.resolve(path) else {
            if path.first().map(String::as_str) == Some(HKLM) {
                return Some(
                    "HKEY_LOCAL_MACHINE holds the system-wide defaults: read-only (they would need root, which the Registry Editor never uses)."
                        .into(),
                );
            }
            return Some(
                "This key is part of the registry's own layout; open one of the keys below it."
                    .into(),
            );
        };
        if !sid.writable() {
            return Some(match sid {
                StoreId::NfuaSystem => self
                    .nfua_sys
                    .readonly_reason(&sub)
                    .unwrap_or_else(|| "This part of the registry is read-only.".into()),
                StoreId::DconfSystem => self.dconf_sys.why_readonly.clone(),
                _ => "This part of the registry is read-only.".into(),
            });
        }
        if sid == StoreId::Nfua {
            if let Some(why) = self.nfua.readonly_reason(&sub) {
                return Some(why);
            }
        }
        if sid == StoreId::Apps && sub.len() != 1 {
            return Some("Open one app's key to change its options.".into());
        }
        if sid == StoreId::Dconf && !stores::dconf_writer_ok() {
            return Some("dconf-service is not installed: dconf is read-only here.".into());
        }
        None
    }

    /// Why an import of `ops` cannot change anything: every key it touches is read-only here.
    /// `None` when at least one row could be written.
    pub fn import_blocked_reason(&self, ops: &[RegOp]) -> Option<String> {
        let mut first = None;
        for (p, _, _) in ops {
            let why = self.readonly_reason(p)?;
            first.get_or_insert(why);
        }
        first
    }

    pub fn canonical(&self, path: &[String], name: Option<&str>) -> String {
        if let Some((sid, mut sub)) = self.resolve(path) {
            if let Some(n) = name {
                sub.push(n.to_string());
            }
            format!("{}:{}", sid.id_str(), sub.join("/"))
        } else {
            format!("registry:{}", path.join("/"))
        }
    }

    pub fn guard_value(&self, path: &[String], name: &str) -> Option<&'static Rule> {
        guards::rule_for(&self.canonical(path, Some(name)))
    }

    pub fn subtree_values(&mut self, path: &[String]) -> Vec<(KeyPath, String, Val)> {
        let mut out = Vec::new();
        for (n, v) in self.values(path) {
            out.push((path.to_vec(), n, v));
        }
        for k in self.keys(path) {
            let mut child = path.to_vec();
            child.push(k);
            out.extend(self.subtree_values(&child));
        }
        out
    }

    pub fn guard_key(&mut self, path: &[String]) -> Option<&'static Rule> {
        let vals: Vec<String> = self
            .subtree_values(path)
            .into_iter()
            .map(|(p, n, _)| self.canonical(&p, Some(&n)))
            .collect();
        guards::rule_for_key(&self.canonical(path, None), &vals)
    }

    pub fn check(&self, ops: &[RegOp]) -> Result<Vec<&'static Rule>, RegError> {
        let mut warns: Vec<&'static Rule> = Vec::new();
        for (path, name, _val) in ops {
            if let Some(why) = self.readonly_reason(path) {
                return Err(RegError::Refused(why, None));
            }
            if let Some(r) = self.guard_value(path, name) {
                if r.level == GuardLevel::Refuse {
                    return Err(RegError::Refused(r.text(), Some(r)));
                }
                if !warns.contains(&r) {
                    warns.push(r);
                }
            }
        }
        warns.sort_by(|a, b| b.level.cmp(&a.level));
        Ok(warns)
    }

    fn store_set_many(
        &mut self,
        sid: StoreId,
        ops: &[(Vec<String>, String, Option<Val>)],
    ) -> Result<(), StoreError> {
        match sid {
            StoreId::Dconf => self.dconf.set_many(ops),
            StoreId::Nfua => {
                for (sub, name, val) in ops {
                    match val {
                        None => self.nfua.delete(sub, name)?,
                        Some(v) => self.nfua.set(sub, name, v)?,
                    }
                }
                Ok(())
            }
            StoreId::Apps => {
                for (sub, name, val) in ops {
                    match val {
                        None => self.apps.delete(sub, name)?,
                        Some(v) => self.apps.set(sub, name, v)?,
                    }
                }
                Ok(())
            }
            StoreId::NfuaSystem => Err(StoreError(
                self.nfua_sys
                    .why_readonly
                    .clone()
                    .unwrap_or_else(|| "read-only".into()),
            )),
            StoreId::DconfSystem => Err(StoreError(self.dconf_sys.why_readonly.clone())),
        }
    }

    /// Single mutation path: check read-only + guards, write fsync'd journal entry first,
    /// apply step by step with reverse rollback on failure, then mark done.
    pub fn apply(
        &mut self,
        ops: &[RegOp],
        what: &str,
        force_warn: bool,
        force_red: bool,
    ) -> Result<JournalEntry, RegError> {
        for (p, _, _) in ops {
            self.load_store(p);
        }
        let warns = self.check(ops)?;
        if let Some(&red) = warns.iter().find(|r| r.is_red()) {
            if !force_red {
                return Err(RegError::NeedsConfirm(red.text(), red));
            }
        }
        if let Some(&yellow) = warns.iter().find(|r| !r.is_red()) {
            if !force_warn {
                return Err(RegError::Refused(yellow.text(), Some(yellow)));
            }
        }

        let mut rows = Vec::with_capacity(ops.len());
        let mut seen: HashMap<(KeyPath, String), Option<Val>> = HashMap::new();
        let mut old_vals: Vec<Option<Val>> = Vec::with_capacity(ops.len());
        for (path, name, val) in ops {
            let key = (path.clone(), name.clone());
            let old = if let Some(prev) = seen.get(&key) {
                prev.clone()
            } else {
                self.get(path, name)
            };
            rows.push(JournalRow {
                path: path_text(path),
                name: name.clone(),
                store: self.canonical(path, Some(name)),
                old: old.as_ref().map(Val::to_text),
                new: val.as_ref().map(Val::to_text),
            });
            old_vals.push(old);
            seen.insert(key, val.clone());
        }

        let mut entry = journal_add(what, rows.clone()).map_err(|e| RegError::Io(e.to_string()))?;

        // Group atomic_many stores (dconf) into batches; other stores 1-per-step so rollback is exact.
        type StepItem = (usize, Vec<String>, String, Option<Val>, Option<Val>);
        let mut steps: Vec<(StoreId, Vec<StepItem>)> = Vec::new();
        for (idx, (path, name, val)) in ops.iter().enumerate() {
            let (sid, sub) = self
                .resolve(path)
                .ok_or_else(|| RegError::Refused("Unknown registry store.".into(), None))?;
            let item = (idx, sub, name.clone(), old_vals[idx].clone(), val.clone());
            if sid.atomic_many() && steps.last().map(|(s, _)| *s == sid).unwrap_or(false) {
                steps.last_mut().unwrap().1.push(item);
            } else {
                steps.push((sid, vec![item]));
            }
        }

        let mut applied_steps: Vec<(StoreId, Vec<StepItem>)> = Vec::new();
        let mut applied_indices: Vec<usize> = Vec::new();
        let multi_step = steps.len() > 1;

        for (sid, items) in steps {
            let batch: Vec<(Vec<String>, String, Option<Val>)> = items
                .iter()
                .map(|(_, sub, name, _, val)| (sub.clone(), name.clone(), val.clone()))
                .collect();
            if let Err(err) = self.store_set_many(sid, &batch) {
                // Reverse rollback of all previously applied steps
                let mut remaining = applied_indices.clone();
                let mut rb_errors = Vec::new();
                for (rb_sid, rb_items) in applied_steps.into_iter().rev() {
                    if rb_sid.atomic_many() && rb_items.len() > 1 {
                        let rb_batch: Vec<(Vec<String>, String, Option<Val>)> = rb_items
                            .iter()
                            .rev()
                            .map(|(_, sub, name, old, _)| (sub.clone(), name.clone(), old.clone()))
                            .collect();
                        if self.store_set_many(rb_sid, &rb_batch).is_ok() {
                            for (idx, _, _, _, _) in &rb_items {
                                remaining.retain(|x| x != idx);
                            }
                            continue;
                        }
                    }
                    for (idx, sub, name, old, _) in rb_items.into_iter().rev() {
                        match self.store_set_many(rb_sid, &[(sub, name.clone(), old)]) {
                            Ok(()) => remaining.retain(|x| *x != idx),
                            Err(rbe) => rb_errors.push(format!("{}: {}", rows[idx].name, rbe)),
                        }
                    }
                }
                if applied_indices.is_empty() {
                    let _ = journal_mark(entry.id, false, Some(&err.0), Some("failed"), Some(&[]));
                } else if remaining.is_empty() {
                    let _ = journal_mark(
                        entry.id,
                        false,
                        Some(&err.0),
                        Some("rolled_back"),
                        Some(&[]),
                    );
                } else {
                    let msg = format!("{} (rollback failed: {})", err.0, rb_errors.join("; "));
                    let _ =
                        journal_mark(entry.id, false, Some(&msg), Some("partial"), Some(&remaining));
                }
                self.refresh();
                return Err(RegError::Store(err));
            }
            for it in &items {
                applied_indices.push(it.0);
            }
            applied_steps.push((sid, items));
            if multi_step {
                let _ = journal_progress(entry.id, &applied_indices);
            }
        }

        let all_idx: Vec<usize> = (0..rows.len()).collect();
        journal_mark(entry.id, true, None, Some("done"), Some(&all_idx))
            .map_err(|e| RegError::Io(e.to_string()))?;
        entry.done = Some(true);
        entry.state = Some("done".into());
        entry.applied = Some(all_idx);

        // Clear any pending empty keys that now have a real value
        for (path, _, val) in ops {
            if val.is_some() {
                self.pending
                    .retain(|p| !(path.len() >= p.len() && path[..p.len()] == p[..]));
            }
        }
        Ok(entry)
    }

    pub fn set_value(
        &mut self,
        path: &[String],
        name: &str,
        val: Val,
        what: &str,
        force_warn: bool,
        force_red: bool,
    ) -> Result<JournalEntry, RegError> {
        self.apply(
            &[(path.to_vec(), name.to_string(), Some(val))],
            what,
            force_warn,
            force_red,
        )
    }

    pub fn check_name(&self, _path: &[String], name: &str) -> Result<(), RegError> {
        if let Some(msg) = stores::check_generic_name(name) {
            return Err(RegError::Refused(msg, None));
        }
        Ok(())
    }

    pub fn next_value_name(&mut self, path: &[String]) -> String {
        let have = self.values(path);
        let mut n = 1usize;
        loop {
            let cand = format!("New Value #{n}");
            if !have.contains_key(&cand) {
                return cand;
            }
            n += 1;
        }
    }

    pub fn new_value(
        &mut self,
        path: &[String],
        val: Val,
        force_red: bool,
    ) -> Result<String, RegError> {
        let name = self.next_value_name(path);
        self.apply(
            &[(path.to_vec(), name.clone(), Some(val))],
            "New value",
            true,
            force_red,
        )?;
        Ok(name)
    }

    #[allow(dead_code)]
    pub fn delete_value(
        &mut self,
        path: &[String],
        name: &str,
        force_red: bool,
    ) -> Result<JournalEntry, RegError> {
        self.apply(
            &[(path.to_vec(), name.to_string(), None)],
            "Delete value",
            true,
            force_red,
        )
    }

    pub fn rename_value(
        &mut self,
        path: &[String],
        old: &str,
        new: &str,
        force_red: bool,
    ) -> Result<Option<JournalEntry>, RegError> {
        if old == new {
            return Ok(None);
        }
        if new.is_empty() {
            return Err(RegError::Refused(
                format!(
                    "The Registry Editor cannot rename {old}. Specify a value name that is not empty."
                ),
                None,
            ));
        }
        self.check_name(path, new)?;
        if self.values(path).contains_key(new) {
            return Err(RegError::Refused(
                format!(
                    "The Registry Editor cannot rename {old}. The specified value name already exists. Type another name and try again."
                ),
                None,
            ));
        }
        let Some(val) = self.get(path, old) else {
            return Err(RegError::Refused(
                format!("The value {old} no longer exists (View > Refresh)."),
                None,
            ));
        };
        let e = self.apply(
            &[
                (path.to_vec(), new.to_string(), Some(val)),
                (path.to_vec(), old.to_string(), None),
            ],
            "Rename value",
            true,
            force_red,
        )?;
        Ok(Some(e))
    }

    pub fn new_key(&mut self, path: &[String], name: Option<&str>) -> Result<KeyPath, RegError> {
        self.load_store(path);
        if let Some(why) = self.readonly_reason(path) {
            return Err(RegError::Refused(why, None));
        }
        if matches!(self.resolve(path), Some((StoreId::Apps, _))) {
            return Err(RegError::Refused(
                "The shell apps' keys are their own: new keys cannot be made here.".into(),
                None,
            ));
        }
        let existing = self.keys(path);
        let chosen = match name {
            Some(n) => n.to_string(),
            None => {
                let mut n = 1usize;
                loop {
                    let cand = format!("New Key #{n}");
                    if !existing.contains(&cand) {
                        break cand;
                    }
                    n += 1;
                }
            }
        };
        self.check_name(path, &chosen)?;
        if existing.contains(&chosen) {
            return Err(RegError::Refused(
                "The Registry Editor cannot create the key: the key name already exists.".into(),
                None,
            ));
        }
        let mut full = path.to_vec();
        full.push(chosen);
        self.pending.insert(full.clone());
        Ok(full)
    }

    /// A settings file's own key (and the folders above it) belong to the app that owns the file.
    fn refuse_file_root(&mut self, path: &[String], verb: &str) -> Result<(), RegError> {
        if let Some((StoreId::Nfua, sub)) = self.resolve(path) {
            self.nfua.load();
            if self.nfua.is_file_root(&sub) {
                return Err(RegError::Refused(
                    format!("This key is a whole settings file of an app: it cannot be {verb} here (change or delete its values instead)."),
                    None,
                ));
            }
        }
        Ok(())
    }

    pub fn key_ops_delete(&mut self, path: &[String]) -> Vec<RegOp> {
        self.subtree_values(path)
            .into_iter()
            .map(|(p, n, _)| (p, n, None))
            .collect()
    }

    fn key_check(&mut self, path: &[String]) -> Result<Option<&'static Rule>, RegError> {
        self.load_store(path);
        if let Some(why) = self.readonly_reason(path) {
            return Err(RegError::Refused(why, None));
        }
        let r = self.guard_key(path);
        if let Some(rule) = r {
            if rule.level == GuardLevel::Refuse {
                return Err(RegError::Refused(rule.text(), Some(rule)));
            }
        }
        Ok(r)
    }

    pub fn delete_key(
        &mut self,
        path: &[String],
        force_red: bool,
    ) -> Result<Option<JournalEntry>, RegError> {
        if Self::is_fixed_key(path) || Self::is_mount_root(path) {
            return Err(RegError::Refused(
                "This key is part of the registry's own layout and cannot be deleted.".into(),
                None,
            ));
        }
        if matches!(self.resolve(path), Some((StoreId::Apps, _))) {
            return Err(RegError::Refused(
                "The shell apps' keys are their own: they cannot be deleted here.".into(),
                None,
            ));
        }
        self.refuse_file_root(path, "deleted")?;
        let ops = self.key_ops_delete(path);
        self.key_check(path)?;
        self.pending
            .retain(|p| !(p.len() >= path.len() && p[..path.len()] == *path));
        if ops.is_empty() {
            return Ok(None);
        }
        let e = self.apply(&ops, "Delete key", true, force_red)?;
        Ok(Some(e))
    }

    pub fn rename_key(
        &mut self,
        path: &[String],
        new_name: &str,
        force_red: bool,
    ) -> Result<Option<JournalEntry>, RegError> {
        if Self::is_fixed_key(path) || Self::is_mount_root(path) || path.len() <= 3 {
            return Err(RegError::Refused(
                "This key is part of the registry's own layout and cannot be renamed.".into(),
                None,
            ));
        }
        if matches!(self.resolve(path), Some((StoreId::Apps, _))) {
            return Err(RegError::Refused(
                "The shell apps' keys are their own: they cannot be renamed here.".into(),
                None,
            ));
        }
        self.refuse_file_root(path, "renamed")?;
        let old_name = &path[path.len() - 1];
        if new_name == old_name {
            return Ok(None);
        }
        let parent = &path[..path.len() - 1];
        self.check_name(parent, new_name)?;
        if self.keys(parent).contains(&new_name.to_string()) {
            return Err(RegError::Refused(
                format!(
                    "The Registry Editor cannot rename {old_name}. The specified key name already exists. Type another name and try again."
                ),
                None,
            ));
        }
        let mut target = parent.to_vec();
        target.push(new_name.to_string());
        self.key_check(path)?;
        self.key_check(&target)?;
        let vals = self.subtree_values(path);
        if self.pending.remove(path) {
            self.pending.insert(target.clone());
        }
        if vals.is_empty() {
            return Ok(None);
        }
        let mut ops: Vec<RegOp> = Vec::with_capacity(vals.len() * 2);
        for (p, n, v) in &vals {
            let mut dst = target.clone();
            dst.extend_from_slice(&p[path.len()..]);
            ops.push((dst, n.clone(), Some(v.clone())));
        }
        for (p, n, _) in vals {
            ops.push((p, n, None));
        }
        let e = self.apply(&ops, "Rename key", true, force_red)?;
        Ok(Some(e))
    }

    // ------------------------------------------------------------ Undo

    pub fn undo_plan(
        &mut self,
        entry: Option<JournalEntry>,
    ) -> Result<(Option<JournalEntry>, Vec<RegOp>, Vec<JournalRow>), RegError> {
        let Some(e) = entry.or_else(journal_last_undoable) else {
            return Ok((None, Vec::new(), Vec::new()));
        };
        let rows: Vec<JournalRow> = match &e.applied {
            Some(indices) => indices
                .iter()
                .filter_map(|&i| e.rows.get(i).cloned())
                .collect(),
            None => e.rows.clone(),
        };
        let mut ops = Vec::with_capacity(rows.len());
        let mut changed = Vec::new();
        for row in rows.into_iter().rev() {
            let path = parse_path(&row.path);
            let cur = self.get(&path, &row.name);
            let cur_t = cur.as_ref().map(Val::to_text);
            if cur_t != row.new {
                changed.push(row.clone());
            }
            let old_val = match &row.old {
                Some(txt) => Some(Val::from_text(txt)?),
                None => None,
            };
            ops.push((path, row.name, old_val));
        }
        Ok((Some(e), ops, changed))
    }

    pub fn undo(
        &mut self,
        entry: Option<JournalEntry>,
        force_red: bool,
    ) -> Result<JournalEntry, RegError> {
        let entry = match entry {
            Some(e) => e,
            None => match journal_last_undoable() {
                Some(e) => e,
                None => {
                    if let Some(bad) = journal_incomplete_entry() {
                        return Err(RegError::Refused(
                            format!(
                                "Cannot undo an earlier change because change #{} ({}) did not finish cleanly.",
                                bad.id, bad.what
                            ),
                            None,
                        ));
                    }
                    return Err(RegError::Refused("There is no change to undo.".into(), None));
                }
            },
        };
        let (_, ops, _) = self.undo_plan(Some(entry.clone()))?;
        let applied = self.apply(&ops, "Undo", true, force_red)?;
        let _ = journal_note_undo(entry.id, applied.id);
        Ok(applied)
    }

    // ------------------------------------------------------------ Export / Import

    pub fn export_text(&mut self, path: &[String]) -> String {
        let mut lines = vec![
            HEADER.to_string(),
            format!(
                "; Exported {} from {}",
                format_local_now(),
                computer_path_text(path)
            ),
            "; One value per line: \"name\"=TYPE:VALUE (TYPE = GVariant type or json). Import with File > Import or nfua-regedit --import FILE.".to_string(),
            String::new(),
        ];

        fn walk(reg: &mut Registry, p: &[String], lines: &mut Vec<String>) {
            if !p.is_empty() && !Registry::is_fixed_key(p) {
                let vals = reg.values(p);
                lines.push(format!("[{}]", path_text(p)));
                let mut names: Vec<String> = vals.keys().cloned().collect();
                names.sort_by_key(|a| a.to_lowercase());
                for name in names {
                    if let Some(val) = vals.get(&name) {
                        let qname = serde_json::to_string(&name).unwrap_or_default();
                        lines.push(format!("{qname}={}", val.to_text()));
                    }
                }
                lines.push(String::new());
            }
            for k in reg.keys(p) {
                let mut next = p.to_vec();
                next.push(k);
                walk(reg, &next, lines);
            }
        }

        walk(self, path, &mut lines);
        let joined = lines.join("\n");
        format!("{}\n", joined.trim_end_matches('\n'))
    }

    pub fn import_plan(&mut self, text: &str) -> Result<(Vec<RegOp>, Vec<String>), BadValue> {
        let mut lines = text.lines();
        let first = lines
            .next()
            .map(|l| l.trim().trim_start_matches('\u{feff}'))
            .unwrap_or("");
        if first != HEADER {
            return Err(BadValue(format!(
                "This is not a Registry Editor export (the first line must be \"{HEADER}\")."
            )));
        }
        let mut ops = Vec::new();
        let mut problems = Vec::new();
        let mut cur: Option<KeyPath> = None;

        for (idx, raw) in lines.enumerate() {
            let line_no = idx + 2;
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let inner = &line[1..line.len() - 1];
                if let Some(del_target) = inner.strip_prefix('-') {
                    let p = parse_path(del_target);
                    if self.exists(&p) {
                        ops.extend(self.key_ops_delete(&p));
                    }
                    cur = None;
                } else {
                    let p = parse_path(inner);
                    if p.first().map(|h| HIVES.contains(&h.as_str())).unwrap_or(false) {
                        cur = Some(p);
                    } else {
                        problems.push(format!("line {line_no}: unknown key {inner}"));
                        cur = None;
                    }
                }
                continue;
            }
            let Some(ref cur_path) = cur else {
                problems.push(format!("line {line_no}: a value outside a key"));
                continue;
            };
            let Some((name, rest)) = parse_quoted_name_eq(line) else {
                problems.push(format!("line {line_no}: expected \"name\"=TYPE:VALUE"));
                continue;
            };
            let val = if rest == "-" {
                None
            } else {
                match Val::from_text(rest) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        problems.push(format!("line {line_no}: {e}"));
                        continue;
                    }
                }
            };
            let old = self.get(cur_path, &name);
            if old == val {
                continue;
            }
            ops.push((cur_path.clone(), name, val));
        }
        Ok((ops, problems))
    }

    #[allow(dead_code)]
    pub fn import_text(
        &mut self,
        text: &str,
        what: &str,
        force_red: bool,
    ) -> Result<Option<JournalEntry>, RegError> {
        let (ops, problems) = self.import_plan(text)?;
        if !problems.is_empty() {
            return Err(RegError::Bad(BadValue(problems.join("\n"))));
        }
        if ops.is_empty() {
            return Ok(None);
        }
        let e = self.apply(&ops, what, true, force_red)?;
        Ok(Some(e))
    }

    // ------------------------------------------------------------ Find

    pub fn find(
        &mut self,
        needle: &str,
        start: &[String],
        after: Option<(&[String], Option<&str>)>,
        look_keys: bool,
        look_values: bool,
        look_data: bool,
        whole: bool,
    ) -> Option<FindHit> {
        let t = needle.to_lowercase();
        let hit = |s: &str| -> bool {
            if whole {
                s.to_lowercase() == t
            } else {
                s.to_lowercase().contains(&t)
            }
        };

        let mut passed = match after {
            None => true,
            Some((ap, None)) if ap == start => true,
            _ => false,
        };

        let mut stack: Vec<KeyPath> = vec![start.to_vec()];
        while let Some(p) = stack.pop() {
            if p != start {
                if !passed {
                    if let Some((ap, None)) = after {
                        if ap == p.as_slice() {
                            passed = true;
                        }
                    }
                } else if look_keys {
                    if let Some(last) = p.last() {
                        if hit(last) {
                            return Some(FindHit::Key(p));
                        }
                    }
                }
            }

            if !p.is_empty() {
                let vals = self.values(&p);
                let mut names: Vec<String> = vals.keys().cloned().collect();
                names.sort_by_key(|a| a.to_lowercase());
                for n in names {
                    if !passed {
                        if let Some((ap, Some(an))) = after {
                            if ap == p.as_slice() && an == n {
                                passed = true;
                            }
                        }
                        continue;
                    }
                    if look_values && hit(&n) {
                        return Some(FindHit::Value(p, n));
                    }
                    if look_data {
                        if let Some(v) = vals.get(&n) {
                            if hit(&v.data_text()) {
                                return Some(FindHit::Value(p, n));
                            }
                        }
                    }
                }
            }

            let kids = self.keys(&p);
            for k in kids.into_iter().rev() {
                let mut next = p.clone();
                next.push(k);
                stack.push(next);
            }
        }
        None
    }
}

/// Parse `"json-escaped-name"=REST` from a `.reg` line.
fn parse_quoted_name_eq(line: &str) -> Option<(String, &str)> {
    if !line.starts_with('"') {
        return None;
    }
    let bytes = line.as_bytes();
    let mut i = 1usize;
    let mut esc = false;
    while i < bytes.len() {
        if esc {
            esc = false;
        } else if bytes[i] == b'\\' {
            esc = true;
        } else if bytes[i] == b'"' {
            let quoted = &line[..=i];
            let rest = &line[i + 1..];
            if let Some(after_eq) = rest.strip_prefix('=') {
                let name: String = serde_json::from_str(quoted).ok()?;
                return Some((name, after_eq));
            }
            return None;
        }
        i += 1;
    }
    None
}


#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::values::GVal;
    use std::os::unix::fs::PermissionsExt;

    /// A private NFUA settings folder + journal for one test (removed on drop).
    pub(crate) struct Sandbox {
        pub root: PathBuf,
        pub dir: PathBuf,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            TEST_JOURNAL.with(|j| *j.borrow_mut() = None);
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// A registry over a private settings folder (wm, session, power, calc, theme.json) and a
    /// private journal; never the real `~/.config/nfua`, never the real journal.
    pub(crate) fn sandbox(tag: &str) -> (Registry, Sandbox) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "nfua-regedit-reg-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("nfua");
        for d in ["wm", "session", "power", "calc"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(
            root.join("wm/config.json"),
            r#"{"selective_composite_auto": false, "general": {"theme": "Plain", "focus_hint": true}}"#,
        )
        .unwrap();
        fs::write(
            root.join("session/config.json"),
            r#"{"window_manager": "nfua-wm", "gtk_theme_dark": "Dark", "services": ["taskbar", "desktop"]}"#,
        )
        .unwrap();
        fs::write(root.join("power/config.json"), r#"{"sleep_after": 0, "plan": "balanced"}"#).unwrap();
        fs::write(
            root.join("calc/settings.json"),
            r#"{"precision": 12, "view": {"mode": "standard", "history_open": false}}"#,
        )
        .unwrap();
        fs::write(root.join("theme.json"), r#"{"mode": "dark"}"#).unwrap();
        TEST_JOURNAL.with(|j| *j.borrow_mut() = Some(dir.join("journal").join("changes.jsonl")));
        let mut reg = Registry::new();
        reg.readonly = None;
        reg.nfua = NfuaConfigStore::with_roots(vec![root.clone()], None);
        (reg, Sandbox { root, dir })
    }

    fn file_json(sb: &Sandbox, rel: &str) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(sb.root.join(rel)).unwrap()).unwrap()
    }

    #[test]
    fn test_parse_path() {
        assert_eq!(
            parse_path("Computer\\HKCU/software\\NFUA"),
            vec!["HKEY_CURRENT_USER", "software", "NFUA"]
        );
        assert_eq!(
            parse_path("hklm\\SOFTWARE\\NFUA"),
            vec!["HKEY_LOCAL_MACHINE", "SOFTWARE", "NFUA"]
        );
        assert!(parse_path("").is_empty());
        assert!(parse_path("\\\\//").is_empty());
    }

    #[test]
    fn legacy_desktop_settings_are_not_mounted_anywhere() {
        let (mut reg, _sb) = sandbox("mounts");
        assert_eq!(reg.keys(&parse_path("HKCU\\Software")), vec!["dconf", "NFUA"]);
        assert_eq!(reg.keys(&parse_path("HKLM\\SOFTWARE")), vec!["dconf", "NFUA"]);
        for p in ["HKCU\\Software\\Xfce", "HKLM\\SOFTWARE\\Xfce"] {
            let path = parse_path(p);
            assert!(reg.resolve(&path).is_none(), "{p}");
            assert!(!reg.exists(&path), "{p}");
            assert_eq!(reg.find_path(&path).1.as_deref(), Some("Xfce"));
        }
        assert!(Registry::is_mount_root(&parse_path("HKCU\\Software\\NFUA")));
        assert!(Registry::is_mount_root(&parse_path("HKLM\\SOFTWARE\\NFUA")));
        assert!(!Registry::is_mount_root(&parse_path("HKCU\\Software\\Xfce")));
        for sid in [StoreId::Nfua, StoreId::NfuaSystem, StoreId::Dconf, StoreId::DconfSystem, StoreId::Apps] {
            let text = format!("{} {}", sid.id_str(), sid.note()).to_ascii_lowercase();
            assert!(!text.contains("xf"), "{text}");
        }
    }

    #[test]
    fn nfua_settings_files_show_as_nested_keys_and_typed_values() {
        let (mut reg, _sb) = sandbox("browse");
        let nfua = parse_path("HKCU\\Software\\NFUA");
        assert_eq!(reg.keys(&nfua), vec!["calc", "power", "session", "theme", "wm"]);
        assert_eq!(reg.keys(&parse_path("HKCU\\Software\\NFUA\\wm")), vec!["config"]);
        let gen = parse_path("HKCU\\Software\\NFUA\\wm\\config\\general");
        let vals = reg.values(&gen);
        assert_eq!(vals["theme"].reg_type(), "REG_SZ");
        assert_eq!(vals["focus_hint"].reg_type(), "REG_DWORD");
        let sess = reg.values(&parse_path("HKCU\\Software\\NFUA\\session\\config"));
        assert_eq!(sess["services"].reg_type(), "REG_MULTI_SZ");
        assert_eq!(sess["services"].data_text(), "taskbar desktop");
        // Case-insensitive address bar, as for the other stores.
        assert_eq!(reg.find_path(&parse_path("hkcu\\software\\nfua\\WM\\Config\\GENERAL")), (gen, None));
        // Read-only where no settings file is.
        assert!(reg.readonly_reason(&nfua).is_some());
        assert!(reg.readonly_reason(&parse_path("HKCU\\Software\\NFUA\\wm")).is_some());
        assert!(reg.readonly_reason(&parse_path("HKCU\\Software\\NFUA\\calc\\settings")).is_none());
        // No live app options here: no Apps key.
        assert!(!reg.keys(&nfua).contains(&APPS_KEY.to_string()));
    }

    #[test]
    fn modify_rename_delete_and_undo_nested_json_values() {
        let (mut reg, sb) = sandbox("cycle");
        let view = parse_path("HKCU\\Software\\NFUA\\calc\\settings\\view");
        let top = parse_path("HKCU\\Software\\NFUA\\calc\\settings");
        let before = file_json(&sb, "calc/settings.json");

        reg.set_value(&top, "precision", Val::of_gval(GVal::Int32(20)), "Modify", true, false).unwrap();
        assert_eq!(file_json(&sb, "calc/settings.json")["precision"], json!(20));
        reg.rename_value(&view, "mode", "kind", false).unwrap();
        let after = file_json(&sb, "calc/settings.json");
        assert_eq!(after["view"]["kind"], json!("standard"));
        assert!(after["view"].get("mode").is_none());
        let name = reg.new_value(&view, Val::default_for("as"), false).unwrap();
        assert_eq!(name, "New Value #1");
        assert_eq!(file_json(&sb, "calc/settings.json")["view"]["New Value #1"], json!([]));
        // New key: shown at once, written with its first value.
        let made = reg.new_key(&top, None).unwrap();
        assert_eq!(made.last().map(String::as_str), Some("New Key #1"));
        assert!(reg.keys(&top).contains(&"New Key #1".to_string()));
        reg.set_value(&made, "x", Val::of_gval(GVal::Str("y".into())), "Modify", true, false).unwrap();
        assert_eq!(file_json(&sb, "calc/settings.json")["New Key #1"]["x"], json!("y"));
        // Delete key: the whole object goes.
        reg.delete_key(&view, false).unwrap();
        assert!(file_json(&sb, "calc/settings.json").get("view").is_none());
        assert!(!reg.keys(&top).contains(&"view".to_string()));

        // Undo, newest first, back to the original file content.
        for _ in 0..5 {
            reg.undo(None, false).unwrap();
        }
        assert_eq!(file_json(&sb, "calc/settings.json"), before);
        assert!(matches!(reg.undo(None, false), Err(RegError::Refused(m, _)) if m.contains("no change")));
        // The journal is owner-only.
        let jp = journal_path();
        assert_eq!(fs::metadata(&jp).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn settings_files_and_folders_keep_their_layout() {
        let (mut reg, sb) = sandbox("layout");
        for p in ["HKCU\\Software\\NFUA\\calc\\settings", "HKCU\\Software\\NFUA\\calc"] {
            let path = parse_path(p);
            assert!(matches!(reg.delete_key(&path, true), Err(RegError::Refused(_, _))), "{p}");
            assert!(matches!(reg.rename_key(&path, "other", true), Err(RegError::Refused(_, _))), "{p}");
        }
        assert!(matches!(reg.new_key(&parse_path("HKCU\\Software\\NFUA\\calc"), None), Err(RegError::Refused(_, _))));
        assert!(matches!(
            reg.set_value(&parse_path("HKCU\\Software\\NFUA\\calc"), "x", Val::default_for("s"), "Modify", true, true),
            Err(RegError::Refused(_, _))
        ));
        assert!(sb.root.join("calc/settings.json").is_file());
        assert!(!sb.root.join("calc/other.json").exists());
    }

    #[test]
    fn test_export_import_round_trip() {
        let (mut reg, sb) = sandbox("export");
        let top = parse_path("HKCU\\Software\\NFUA\\calc\\settings");
        let text = reg.export_text(&top);
        assert!(text.starts_with(HEADER));
        assert!(text.contains("[HKEY_CURRENT_USER\\Software\\NFUA\\calc\\settings\\view]"));
        // Nothing changed yet: importing the export is a no-op.
        assert!(reg.import_plan(&text).unwrap().0.is_empty());
        let edit = format!(
            "{HEADER}\n[HKEY_CURRENT_USER\\Software\\NFUA\\calc\\settings\\view]\n\"mode\"=s:'scientific'\n\"history_open\"=-\n\"gone\"=-\n"
        );
        let (ops, probs) = reg.import_plan(&edit).unwrap();
        assert!(probs.is_empty());
        assert_eq!(ops.len(), 2); // "gone" does not exist: skipped
        reg.import_text(&edit, "Import test", false).unwrap();
        let after = file_json(&sb, "calc/settings.json");
        assert_eq!(after["view"], json!({"mode": "scientific"}));
    }

    #[test]
    fn test_export_file_permissions_and_nofollow() {
        let dir = std::env::temp_dir().join(format!("nfua-regedit-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("out.reg");
        write_export_file(&p, "NFUA Registry Editor Version 1.0\n").unwrap();
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Symlink refused by O_NOFOLLOW
        let sym = dir.join("sym.reg");
        std::os::unix::fs::symlink(dir.join("victim"), &sym).unwrap();
        assert!(write_export_file(&sym, "bad").is_err());
        assert!(write_export_file(Path::new("/nonexistent-dir/x.reg"), "x").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hklm_and_fixed_keys_readonly_and_guards_enforced() {
        let (mut reg, sb) = sandbox("guards");
        let sys = sb.dir.join("system");
        fs::create_dir_all(sys.join("wm")).unwrap();
        fs::write(sys.join("wm/config.json"), r#"{"selective_composite_auto": true}"#).unwrap();
        reg.nfua_sys = NfuaConfigStore::with_roots(vec![sys.clone()], Some("system defaults: read-only".into()));

        for p in ["", "HKCU", "HKCU\\Software", "HKLM\\SOFTWARE", "HKLM\\SOFTWARE\\NFUA\\wm\\config", "HKLM\\SOFTWARE\\dconf"] {
            assert!(reg.readonly_reason(&parse_path(p)).is_some(), "expected read-only for {p:?}");
        }
        let hklm = parse_path("HKLM\\SOFTWARE\\NFUA\\wm\\config");
        assert_eq!(reg.values(&hklm).len(), 1);
        assert!(matches!(
            reg.set_value(&hklm, "selective_composite_auto", Val::of_gval(GVal::Bool(false)), "Modify", true, true),
            Err(RegError::Refused(_, _))
        ));
        assert_eq!(fs::read_to_string(sys.join("wm/config.json")).unwrap(), r#"{"selective_composite_auto": true}"#);

        let wm = parse_path("HKCU\\Software\\NFUA\\wm\\config");
        let sess = parse_path("HKCU\\Software\\NFUA\\session\\config");
        let power = parse_path("HKCU\\Software\\NFUA\\power\\config");
        let t = Val::of_gval(GVal::Bool(true));
        // Critical (typed) without force_red: needs confirmation, nothing written.
        assert!(matches!(
            reg.set_value(&wm, "selective_composite_auto", t.clone(), "Modify", true, false),
            Err(RegError::NeedsConfirm(_, r)) if r.level == GuardLevel::Critical
        ));
        assert!(matches!(
            reg.set_value(&sess, "window_manager", Val::of_gval(GVal::Str("x".into())), "Modify", true, false),
            Err(RegError::NeedsConfirm(_, r)) if r.level == GuardLevel::Critical
        ));
        // Danger (red Yes / No).
        assert!(matches!(
            reg.set_value(&power, "sleep_after", Val::of_gval(GVal::Int32(5)), "Modify", true, false),
            Err(RegError::NeedsConfirm(_, r)) if r.level == GuardLevel::Danger
        ));
        // Warn (yellow) refused without force_warn.
        assert!(matches!(
            reg.set_value(&sess, "gtk_theme_dark", Val::of_gval(GVal::Str("x".into())), "Modify", false, false),
            Err(RegError::Refused(_, Some(r))) if r.level == GuardLevel::Warn
        ));
        assert_eq!(file_json(&sb, "wm/config.json")["selective_composite_auto"], json!(false));
        assert_eq!(file_json(&sb, "power/config.json")["sleep_after"], json!(0));
        // With confirmation it goes through.
        reg.set_value(&power, "sleep_after", Val::of_gval(GVal::Int32(5)), "Modify", true, true).unwrap();
        assert_eq!(file_json(&sb, "power/config.json")["sleep_after"], json!(5));
        // Whole-key guards see the worst value inside.
        assert_eq!(reg.guard_key(&parse_path("HKCU\\Software\\NFUA\\wm")).map(|r| r.level), Some(GuardLevel::Critical));
        assert_eq!(reg.guard_key(&parse_path("HKCU\\Software\\NFUA\\calc")), None);
    }

    #[test]
    fn read_only_session_never_writes() {
        let (mut reg, sb) = sandbox("ro");
        reg.readonly = Some("Started read-only (test).".into());
        let top = parse_path("HKCU\\Software\\NFUA\\calc\\settings");
        let before = fs::read_to_string(sb.root.join("calc/settings.json")).unwrap();
        assert!(matches!(
            reg.set_value(&top, "precision", Val::of_gval(GVal::Int32(1)), "Modify", true, true),
            Err(RegError::Refused(_, _))
        ));
        assert!(reg.delete_key(&parse_path("HKCU\\Software\\NFUA\\calc\\settings\\view"), true).is_err());
        assert!(reg.new_key(&top, None).is_err());
        assert_eq!(fs::read_to_string(sb.root.join("calc/settings.json")).unwrap(), before);
        assert!(journal_read().is_empty());
    }

    #[test]
    fn live_app_options_sit_under_their_own_apps_key() {
        let (mut reg, _sb) = sandbox("apps");
        let mut t = crate::stores::TreeNode::default();
        t.put(&["Clock".to_string(), "seconds".to_string()], Val::of_gval(GVal::Bool(true)));
        reg.apps.set_fake(t);
        let nfua = parse_path("HKCU\\Software\\NFUA");
        assert!(reg.keys(&nfua).contains(&APPS_KEY.to_string()));
        let apps = parse_path("HKCU\\Software\\NFUA\\Apps");
        assert_eq!(reg.resolve(&apps).map(|r| r.0), Some(StoreId::Apps));
        assert!(Registry::is_mount_root(&apps));
        assert_eq!(reg.keys(&apps), vec!["Clock"]);
        let clock = parse_path("HKCU\\Software\\NFUA\\Apps\\Clock");
        assert_eq!(reg.values(&clock).len(), 1);
        assert!(reg.readonly_reason(&apps).is_some());
        assert!(reg.delete_key(&clock, true).is_err());
        assert!(reg.new_key(&clock, None).is_err());
    }

    #[test]
    fn test_journal_lifecycle_partial_blocks_undo() {
        let (_reg, sb) = sandbox("jnl");
        let e1 = journal_add(
            "Modify",
            vec![JournalRow {
                path: "HKEY_CURRENT_USER\\Software\\NFUA\\demo\\k".into(),
                name: "v".into(),
                store: "nfua:demo/k/v".into(),
                old: Some("i:1".into()),
                new: Some("i:2".into()),
            }],
        )
        .unwrap();
        // Unfinished entry blocks undo
        assert!(journal_last_undoable().is_none());
        assert_eq!(journal_incomplete_entry().map(|e| e.id), Some(e1.id));

        journal_mark(e1.id, true, None, Some("done"), Some(&[0])).unwrap();
        assert_eq!(journal_last_undoable().map(|e| e.id), Some(e1.id));
        assert!(journal_incomplete_entry().is_none());

        // Clean rolled-back entry does NOT block prior undoable entry
        let e2 = journal_add("Batch", vec![]).unwrap();
        journal_mark(e2.id, false, Some("err"), Some("rolled_back"), Some(&[])).unwrap();
        assert_eq!(journal_last_undoable().map(|e| e.id), Some(e1.id));

        // Partial entry DOES block undo
        let e3 = journal_add("Batch partial", vec![]).unwrap();
        journal_mark(e3.id, false, Some("partial err"), Some("partial"), Some(&[0])).unwrap();
        assert!(journal_last_undoable().is_none());
        assert_eq!(journal_incomplete_entry().map(|e| e.id), Some(e3.id));

        // Resolving partial entry via note_undo unblocks e1
        journal_note_undo(e3.id, 99).unwrap();
        assert_eq!(journal_last_undoable().map(|e| e.id), Some(e1.id));

        // Garbage lines (truncated write, binary junk) are skipped, not fatal.
        let jp = journal_path();
        let mut f = fs::OpenOptions::new().append(true).open(&jp).unwrap();
        f.write_all(b"{\"id\": 9, \"rows\": [tru\n\xff\xfe\n[]\n").unwrap();
        drop(f);
        assert_eq!(journal_last_undoable().map(|e| e.id), Some(e1.id));

        // Verify permissions 0700 on dir, 0600 on file
        let dmode = fs::metadata(sb.dir.join("journal")).unwrap().permissions().mode() & 0o777;
        let fmode = fs::metadata(&jp).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);
        assert_eq!(fmode, 0o600);
    }

    #[test]
    fn test_import_rejects_bad_header_and_reports_line_errors() {
        let (mut reg, _sb) = sandbox("badimport");
        assert!(reg.import_plan("REGEDIT4\n").is_err());
        assert!(reg.import_plan("").is_err());
        let bad = format!(
            "{HEADER}\n[HKEY_CURRENT_USER\\Software\\NFUA\\calc\\settings]\n\"x\"=q:99999999\nnot a line\n[NOWHERE\\x]\n\"y\"=s:'z'\n"
        );
        let (_ops, probs) = reg.import_plan(&bad).unwrap();
        assert_eq!(probs.len(), 4, "{probs:?}");
    }

    #[test]
    fn find_searches_nfua_settings_keys_values_and_data() {
        let (mut reg, _sb) = sandbox("find");
        match reg.find("focus_hint", &[], Some((&[], None)), true, true, true, false) {
            Some(FindHit::Value(p, n)) => {
                assert_eq!(p, parse_path("HKCU\\Software\\NFUA\\wm\\config\\general"));
                assert_eq!(n, "focus_hint");
            }
            other => panic!("expected a value hit, got {other:?}"),
        }
        let general = parse_path("HKCU\\Software\\NFUA\\wm\\config\\general");
        let hit = reg.find("balanced", &[], Some((&general, Some("theme"))), false, false, true, true);
        assert_eq!(hit, None, "power comes before wm: searching on from wm finds nothing later");
        let hit = reg.find("balanced", &[], None, false, false, true, true);
        assert_eq!(hit, Some(FindHit::Value(parse_path("HKCU\\Software\\NFUA\\power\\config"), "plan".into())));
        assert!(matches!(reg.find("view", &[], None, true, false, false, true), Some(FindHit::Key(_))));
    }

    #[test]
    fn import_of_only_read_only_keys_is_refused_up_front() {
        // Manual QA 2026-12-03: a read-only window offered "Import" for a file that changes only
        // read-only keys, then said "Not all data was successfully written" (nothing was).
        let (mut reg, _sb) = sandbox("roimport");
        reg.load_store(&parse_path("HKCU\\Software\\NFUA"));
        let hklm = parse_path("HKLM\\SOFTWARE\\NFUA\\wm\\config");
        let hkcu = parse_path("HKCU\\Software\\NFUA\\wm\\config");
        let v = Some(Val::of_gval(GVal::Bool(true)));
        let only_hklm: Vec<RegOp> = vec![(hklm.clone(), "a".into(), v.clone())];
        assert!(reg.import_blocked_reason(&only_hklm).is_some());
        let mixed: Vec<RegOp> = vec![(hklm, "a".into(), v.clone()), (hkcu.clone(), "b".into(), v.clone())];
        assert_eq!(reg.import_blocked_reason(&mixed), None);
        assert_eq!(reg.import_blocked_reason(&[]), None);
        reg.readonly = Some("Started read-only (test).".into());
        let why = reg.import_blocked_reason(&[(hkcu, "b".into(), v)]).unwrap();
        assert!(why.contains("read-only"), "{why}");
    }
}
