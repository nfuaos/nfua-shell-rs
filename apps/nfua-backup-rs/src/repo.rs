//! Unified repository facade over plain folders (`FolderRepo`) and encrypted restic
//! repositories (`ResticRepo`) mirroring `nfua_backup.repo`.

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nfua_common_rs::paths;
use serde_json::{json, Map, Value};

use crate::conditions::which;
use crate::drives;
use crate::engine::{self, CancelHandle, SnapshotEntry};
use crate::fmt_util::{format_stamp, now_unix, parse_iso_timestamp};
use crate::keyring;
use crate::restore;
use crate::runner;
use crate::safety;
use crate::secret::Secret;
use crate::settings::{self, BackupSettings, FOLDER};

pub const MISSING_RESTIC: &str =
    "restic is not installed. Install the restic package to use encrypted backups.";
const HOME_TAG: &str = "nfua-home:";
const TAG: &str = "nfua";
/// Every encrypted version starts out tagged partial; the tag is swapped for
/// [`COMPLETE_TAG`] only after restic finished with every file read.
const PARTIAL_TAG: &str = "nfua-partial";
const COMPLETE_TAG: &str = "nfua-complete";
const WARNINGS_TAG: &str = "nfua-warnings:";

/// Completeness of an encrypted version from its tags. Versions made before the completeness
/// tags existed count as complete unless they carry a warning count.
fn restic_tags_complete(tags: &[&str]) -> bool {
    if tags.contains(&PARTIAL_TAG) {
        return false;
    }
    if tags.contains(&COMPLETE_TAG) {
        return true;
    }
    !tags.iter().any(|t| t.starts_with(WARNINGS_TAG))
}

/// One encrypted version as far as retention is concerned.
#[derive(Debug, Clone)]
struct SnapMeta {
    id: String,
    name: String,
    time: f64,
    complete: bool,
    /// Carries one of the completeness tags (versions made before them do not).
    marked: bool,
}

impl SnapMeta {
    fn from_json(sn: &Value) -> Self {
        let tags: Vec<&str> = sn
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let t = sn
            .get("time")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp);
        Self {
            id: sn.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            name: format_stamp(t),
            time: t.unwrap_or(0.0),
            complete: restic_tags_complete(&tags),
            marked: tags.contains(&PARTIAL_TAG) || tags.contains(&COMPLETE_TAG),
        }
    }
}

/// Partial versions older than the newest complete one: a later complete version replaces them.
fn stale_partials(snaps: &[SnapMeta]) -> Vec<&SnapMeta> {
    let Some(newest) = snaps
        .iter()
        .filter(|s| s.complete)
        .map(|s| s.time)
        .fold(None, |acc: Option<f64>, t| Some(acc.map_or(t, |a| a.max(t))))
    else {
        return Vec::new();
    };
    snaps
        .iter()
        .filter(|s| !s.complete && s.time < newest && !s.id.is_empty())
        .collect()
}

#[derive(Debug, Clone)]
pub enum RepoError {
    NeedPassword(String),
    Failed(String),
}

impl RepoError {
    pub fn message(&self) -> &str {
        match self {
            Self::NeedPassword(s) | Self::Failed(s) => s,
        }
    }

    pub fn is_need_password(&self) -> bool {
        matches!(self, Self::NeedPassword(_))
    }
}

impl std::fmt::Display for RepoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone)]
pub struct VersionRow {
    pub name: String,
    pub id: String,
    pub short_id: Option<String>,
    pub time: Option<f64>,
    pub status: String,
    pub files: u64,
    pub bytes: u64,
    pub bytes_new: u64,
    pub warnings: u64,
    pub mode: Option<String>,
    pub path: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ChildEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: Option<f64>,
}

/// RAII handle for a staged version view (`home/` and `root/`). Removes staging folder on drop.
pub struct OpenedView {
    pub view_path: PathBuf,
    cleanup_dir: Option<PathBuf>,
}

impl Drop for OpenedView {
    fn drop(&mut self) {
        if let Some(ref d) = self.cleanup_dir {
            let _ = engine::rmtree(d);
        }
    }
}

pub fn restic_bin() -> Option<PathBuf> {
    if let Some(v) = env::var_os("NFUA_BACKUP_RESTIC").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    which("restic")
}

pub fn restic_version() -> Option<String> {
    let b = restic_bin()?;
    let out = Command::new(b).arg("version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let idx = text.find("restic ")?;
    let ver = text[idx + 7..].split_whitespace().next()?;
    Some(ver.to_string())
}

pub fn repo_key(target: &Path) -> String {
    let rem = runner::remembered();
    let base = rem
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            rem.get("source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let sub = if !base.is_empty() {
        rem.get("subpath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        safety::realpath_lenient(target)
            .to_string_lossy()
            .to_string()
    };
    let head = if base.is_empty() { "path" } else { base };
    format!(
        "{}:{}/{}/{}.encrypted",
        head,
        sub.trim_matches('/'),
        FOLDER,
        engine::set_name()
    )
}

/// Validate an untrusted `nfua-home:` snapshot tag: must be an absolute path
/// with strictly normal components (no `..`, `.`, `\0`, `\`, or bare `/`).
pub fn parse_safe_home_tag(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || !raw.starts_with('/') {
        return None;
    }
    let p = Path::new(raw);
    let mut normal_count = 0usize;
    for comp in p.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(_) => normal_count += 1,
            Component::ParentDir | Component::CurDir | Component::Prefix(_) => return None,
        }
    }
    if normal_count == 0 {
        None
    } else {
        Some(p.to_path_buf())
    }
}

/// Validate and convert `home_str` into a strict relative path under `stage`
/// (rejecting `..`, `.`, empty, `\0`, `\`, and non-stripped absolute paths).
pub fn safe_stage_rel_home(home_str: &str) -> Option<PathBuf> {
    if home_str.is_empty() || home_str.contains('\0') || home_str.contains('\\') {
        return None;
    }
    let rel = home_str.trim_start_matches('/');
    if rel.is_empty() {
        return None;
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    let mut count = 0usize;
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => count += 1,
            Component::ParentDir | Component::CurDir | Component::RootDir | Component::Prefix(_) => {
                return None;
            }
        }
    }
    if count == 0 {
        None
    } else {
        Some(rel_path.to_path_buf())
    }
}

pub fn to_view(abs_path: &str, home: &str) -> Option<String> {
    if abs_path == home {
        return Some("home".to_string());
    }
    let home_prefix = format!("{}/", home.trim_end_matches('/'));
    if let Some(rest) = abs_path.strip_prefix(&home_prefix) {
        return Some(format!("home/{rest}"));
    }
    let abs_prefix = format!("{}/", abs_path.trim_end_matches('/'));
    if home.starts_with(&abs_prefix) {
        return None;
    }
    Some(format!("root/{}", abs_path.trim_start_matches('/')))
}

pub fn to_abs(view: &str, home: &str) -> String {
    let (kind, rest) = match view.split_once('/') {
        Some((k, r)) => (k, r),
        None => (view, ""),
    };
    if kind == "home" {
        if rest.is_empty() {
            home.to_string()
        } else {
            format!("{}/{}", home.trim_end_matches('/'), rest)
        }
    } else {
        format!("/{rest}")
    }
}

pub fn escape_restic_pattern(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn restic_excludes(lines: &[String], home: &str) -> Vec<String> {
    let mut out = Vec::new();
    for p in lines {
        let q = p.trim_end_matches('/');
        if q.is_empty() {
            continue;
        }
        if q.starts_with('/') {
            out.push(format!("{home}{q}"));
        } else {
            out.push(q.to_string());
        }
    }
    out
}

// =========================================================================
// FolderRepo
// =========================================================================

pub struct FolderRepo {
    pub s: BackupSettings,
    pub target: PathBuf,
    pub sdir: PathBuf,
    pub cancel_handle: CancelHandle,
}

impl FolderRepo {
    pub fn new(s: BackupSettings, target: PathBuf) -> Self {
        let sdir = engine::set_dir(&target);
        Self {
            s,
            target,
            sdir,
            cancel_handle: CancelHandle::default(),
        }
    }

    fn row(sn: SnapshotEntry) -> VersionRow {
        let m = &sn.manifest;
        VersionRow {
            name: sn.name.clone(),
            id: sn.name,
            short_id: None,
            time: sn.time,
            status: m
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
            files: m.get("files").and_then(Value::as_u64).unwrap_or(0),
            bytes: m.get("bytes").and_then(Value::as_u64).unwrap_or(0),
            bytes_new: m.get("bytes_new").and_then(Value::as_u64).unwrap_or(0),
            warnings: m.get("warning_count").and_then(Value::as_u64).unwrap_or(0),
            mode: m.get("mode").and_then(Value::as_str).map(String::from),
            path: Some(sn.path),
            home: None,
        }
    }

    pub fn versions(&self) -> Vec<VersionRow> {
        engine::snapshots(&self.sdir)
            .into_iter()
            .map(Self::row)
            .collect()
    }

    pub fn find(&self, name: &str) -> Option<VersionRow> {
        engine::find(&self.sdir, name).map(Self::row)
    }

    pub fn plan(&self) -> Map<String, Value> {
        let snaps = engine::snapshots(&self.sdir);
        let latest = snaps.first().map(|s| s.path.as_path());
        engine::plan(&self.s, &self.target, latest)
    }

    pub fn need_room(&self, est: &Map<String, Value>) -> u64 {
        let bnew = est.get("bytes_new").and_then(Value::as_u64).unwrap_or(0);
        ((bnew as f64) * 1.05) as u64 + 64 * 1024 * 1024
    }

    pub fn backup(
        &self,
        est: &Map<String, Value>,
        progress: &mut dyn FnMut(Map<String, Value>),
        stop: &dyn Fn() -> bool,
    ) -> Result<Map<String, Value>, RepoError> {
        let man = engine::run_backup(
            &self.s,
            &self.target,
            Some(est),
            &self.cancel_handle,
            progress,
            stop,
        )
        .map_err(RepoError::Failed)?;
        let mut out = Map::new();
        for k in [
            "name",
            "status",
            "files",
            "bytes",
            "bytes_new",
            "files_new",
            "pruned",
            "mode",
            "complete",
            "prune_skipped",
        ] {
            if let Some(v) = man.get(k) {
                out.insert(k.into(), v.clone());
            }
        }
        out.insert(
            "warnings".into(),
            man.get("warning_count").cloned().unwrap_or(json!(0)),
        );
        Ok(out)
    }

    /// Versions the next complete backup would remove.
    pub fn prune_plan(&self) -> Vec<String> {
        let mut fake = engine::snapshots(&self.sdir);
        let mut next = Map::new();
        next.insert("complete".into(), json!(true));
        fake.push(SnapshotEntry {
            name: format_stamp(None),
            path: PathBuf::new(),
            time: Some(now_unix()),
            manifest: next,
        });
        engine::retention_plan(
            &fake,
            self.s.keep_last,
            self.s.keep_daily,
            self.s.keep_weekly,
            self.s.keep_monthly,
            None,
        )
        .1
    }

    pub fn delete(&self, v: &VersionRow) -> Result<(), RepoError> {
        engine::delete(&self.sdir, &v.name).map_err(RepoError::Failed)
    }

    pub fn links(&self) -> bool {
        if self.sdir.is_dir() {
            drives::links_work(&self.sdir)
        } else {
            drives::identify(&self.target).links
        }
    }

    pub fn exists(&self, v: &VersionRow, rel: &str) -> bool {
        v.path
            .as_ref()
            .map(|p| fs::symlink_metadata(p.join(rel)).is_ok())
            .unwrap_or(false)
    }

    pub fn children(&self, v: &VersionRow, rel: &str) -> Vec<ChildEntry> {
        let Some(ref root) = v.path else {
            return Vec::new();
        };
        let base = if rel.is_empty() {
            root.clone()
        } else {
            root.join(rel)
        };
        let Ok(rd) = fs::read_dir(&base) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if rel.is_empty() && name != "home" && name != "root" {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64());
            out.push(ChildEntry {
                name,
                is_dir,
                size: meta.len(),
                mtime,
            });
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        out
    }

    pub fn head(&self, v: &VersionRow, rel: &str, limit: usize) -> Result<Vec<u8>, RepoError> {
        let Some(ref root) = v.path else {
            return Ok(Vec::new());
        };
        let Ok(mut f) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(rel))
        else {
            return Ok(Vec::new());
        };
        if !f.metadata().is_ok_and(|m| m.is_file()) {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; limit];
        let n = f.read(&mut buf).unwrap_or(0);
        buf.truncate(n);
        Ok(buf)
    }

    pub fn opened(&self, v: &VersionRow) -> Result<OpenedView, RepoError> {
        let p = v
            .path
            .clone()
            .ok_or_else(|| RepoError::Failed("missing snapshot path".into()))?;
        Ok(OpenedView {
            view_path: p,
            cleanup_dir: None,
        })
    }
}

// =========================================================================
// ResticRepo (encrypted)
// =========================================================================

#[derive(Default)]
struct ResticCancelState {
    pid: i32,
    sig: i32,
    when: Option<Instant>,
}

pub struct ResticRepo {
    pub s: BackupSettings,
    pub target: PathBuf,
    pub repo_path: PathBuf,
    pub key: String,
    pw: Option<Secret>,
    cancel_state: Arc<Mutex<ResticCancelState>>,
    ls_cache: HashMap<String, HashMap<String, Vec<ChildEntry>>>,
}

/// Longest backup password accepted.
const MAX_PASSWORD_BYTES: usize = 1024 * 1024;
/// How long the password writer waits for restic to read it.
const PASSWORD_FEED_DEADLINE: Duration = Duration::from_secs(120);

/// Anonymous pipe carrying the restic passphrase via `--password-file /dev/fd/<fd>`,
/// keeping the passphrase completely out of child process `environ` (`/proc/<pid>/environ`).
///
/// Nothing is written when the pipe is made: the child is started first and only then
/// [`PasswordPipe::start`] feeds the password from a separate thread, so a password larger
/// than the pipe buffer can never block before its reader exists.
struct PasswordPipe {
    read_fd: Option<OwnedFd>,
    write_fd: Option<OwnedFd>,
    secret: Option<Secret>,
}

/// Running password writer. Dropping it cancels the write (if still going) and waits for it.
struct PasswordFeeder {
    cancel: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl PasswordFeeder {
    /// Wait for the writer and return how it ended.
    #[cfg(test)]
    fn finish(mut self) -> std::io::Result<()> {
        match self.handle.take() {
            Some(h) => h
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("password writer panicked"))),
            None => Ok(()),
        }
    }
}

impl Drop for PasswordFeeder {
    fn drop(&mut self) {
        self.cancel.store(true, AtomicOrdering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Write `secret` into the non-blocking pipe `fd`, giving up on cancel, on the deadline or when
/// the reader is gone. The write end closes when `fd` is dropped here.
fn feed_password(
    fd: OwnedFd,
    secret: Secret,
    cancel: &AtomicBool,
    deadline: Instant,
) -> std::io::Result<()> {
    let data = secret.as_bytes();
    let mut off = 0usize;
    while off < data.len() {
        if cancel.load(AtomicOrdering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "password write cancelled",
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "restic did not read the password",
            ));
        }
        let wait_ms = (deadline - now).as_millis().min(100) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms.max(1)) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if rc == 0 {
            continue;
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "restic closed the password pipe",
            ));
        }
        let rest = &data[off..];
        let n = unsafe { libc::write(fd.as_raw_fd(), rest.as_ptr().cast(), rest.len()) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) {
                continue;
            }
            return Err(e);
        }
        off += n as usize;
    }
    Ok(())
}

impl PasswordPipe {
    fn create(password: &Secret) -> Result<Self, RepoError> {
        if password.len() > MAX_PASSWORD_BYTES {
            return Err(RepoError::Failed("backup password is too long".to_string()));
        }
        let mut fds = [-1 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(RepoError::Failed(format!(
                "could not create password pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok(Self {
            read_fd: Some(read_fd),
            write_fd: Some(write_fd),
            secret: Some(password.clone()),
        })
    }

    fn raw_fd(&self) -> libc::c_int {
        self.read_fd.as_ref().map_or(-1, |fd| fd.as_raw_fd())
    }

    fn dev_fd_path(&self) -> String {
        format!("/dev/fd/{}", self.raw_fd())
    }

    /// Call once the reader has been spawned: closes this process's copy of the read end and
    /// feeds the password from a separate thread.
    fn start(self) -> PasswordFeeder {
        self.start_with_deadline(PASSWORD_FEED_DEADLINE)
    }

    fn start_with_deadline(mut self, limit: Duration) -> PasswordFeeder {
        drop(self.read_fd.take());
        let cancel = Arc::new(AtomicBool::new(false));
        let (Some(fd), Some(secret)) = (self.write_fd.take(), self.secret.take()) else {
            return PasswordFeeder {
                cancel,
                handle: None,
            };
        };
        unsafe {
            let fl = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            if fl >= 0 {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
        let flag = Arc::clone(&cancel);
        let deadline = Instant::now() + limit;
        let handle = std::thread::Builder::new()
            .name("nfua-backup-pw".into())
            .spawn(move || feed_password(fd, secret, &flag, deadline))
            .ok();
        PasswordFeeder { cancel, handle }
    }
}

/// Remove stale `staging-<stamp>-<pid>` directories left behind in the backup cache dir
/// by dead processes (best-effort; never removes live processes' staging folders).
pub fn prune_stale_staging() {
    // Read-only mode removes nothing, not even stale scratch folders.
    if safety::gate().is_some() {
        return;
    }
    let cache = settings::cache_dir();
    let Ok(rd) = fs::read_dir(&cache) else {
        return;
    };
    let my_pid = std::process::id();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("staging-") {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink() || !m.is_dir())
            .unwrap_or(true)
        {
            continue;
        }
        let pid_opt = name.rsplit('-').next().and_then(|s| s.parse::<u32>().ok());
        let stale = match pid_opt {
            Some(pid) if pid == my_pid => false,
            Some(pid) if pid > 0 => {
                let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
                rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
            _ => true,
        };
        if stale && safety::check_write(&path).is_ok() {
            let _ = engine::rmtree(&path);
        }
    }
}

impl ResticRepo {
    pub const CANCEL_GRACE: Duration = Duration::from_secs(30);
    pub const KILL_GRACE: Duration = Duration::from_secs(30);

    pub fn new(s: BackupSettings, target: PathBuf) -> Self {
        prune_stale_staging();
        let sdir = engine::set_dir(&target);
        let repo_path = PathBuf::from(format!("{}.encrypted", sdir.to_string_lossy()));
        let key = repo_key(&target);
        Self {
            s,
            target,
            repo_path,
            key,
            pw: None,
            cancel_state: Arc::new(Mutex::new(ResticCancelState::default())),
            ls_cache: HashMap::new(),
        }
    }

    pub fn password(&mut self) -> Result<Secret, RepoError> {
        if self.pw.is_none() {
            let found = keyring::lookup(&self.key).map_err(RepoError::Failed)?;
            self.pw = found;
        }
        self.pw.clone().ok_or_else(|| {
            RepoError::NeedPassword(
                "The encrypted backup needs its password (it is not in the keyring yet)."
                    .to_string(),
            )
        })
    }

    fn build_cmd(&mut self, args: &[&str]) -> Result<(Command, PasswordPipe), RepoError> {
        let bin = restic_bin().ok_or_else(|| RepoError::Failed(MISSING_RESTIC.to_string()))?;
        let pw = self.password()?;
        let pipe = PasswordPipe::create(&pw)?;
        let read_fd = pipe.raw_fd();
        let mut cmd = Command::new(bin);
        cmd.arg("--password-file")
            .arg(pipe.dev_fd_path())
            .args(args)
            .stdin(Stdio::null())
            .env("RESTIC_REPOSITORY", &self.repo_path)
            .env("RESTIC_CACHE_DIR", settings::cache_dir().join("restic"))
            .env("RESTIC_PROGRESS_FPS", "2")
            .env("LC_ALL", "C")
            .env_remove("RESTIC_PASSWORD")
            .env_remove("RESTIC_PASSWORD_FILE")
            .env_remove("RESTIC_PASSWORD_COMMAND");
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(read_fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok((cmd, pipe))
    }

    fn run_cmd(&mut self, args: &[&str], check: bool) -> Result<std::process::Output, RepoError> {
        let (mut cmd, pipe) = self.build_cmd(args)?;
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
        // The reader exists now; feed the password while its output is collected.
        let feeder = pipe.start();
        let out = child.wait_with_output();
        drop(feeder);
        let out = out.map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
        if check && !out.status.success() {
            let code = out.status.code().unwrap_or(-1);
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if code == 12 || err.contains("wrong password") || err.contains("no key found") {
                return Err(RepoError::NeedPassword(
                    "The password does not open this encrypted backup.".to_string(),
                ));
            }
            let last = err
                .lines()
                .last()
                .map(String::from)
                .unwrap_or_else(|| format!("code {code}"));
            return Err(RepoError::Failed(format!(
                "restic {}: {last}",
                args.first().copied().unwrap_or("")
            )));
        }
        Ok(out)
    }

    pub fn exists_repo(&self) -> bool {
        self.repo_path.join("config").is_file()
    }

    pub fn check_password(&mut self, password: &str) -> Result<bool, RepoError> {
        if !self.exists_repo() {
            return Ok(true);
        }
        let old = self.pw.take();
        self.pw = Some(Secret::from_text(password));
        let res = self.run_cmd(&["cat", "config"], true);
        self.pw = old;
        match res {
            Ok(_) => Ok(true),
            Err(RepoError::NeedPassword(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn set_password(&mut self, password: &str) -> Result<(), RepoError> {
        safety::require().map_err(RepoError::Failed)?;
        if restic_bin().is_none() {
            return Err(RepoError::Failed(MISSING_RESTIC.to_string()));
        }
        if !self.check_password(password)? {
            return Err(RepoError::NeedPassword(
                "This password does not open the encrypted backup on this drive.".to_string(),
            ));
        }
        keyring::store(&self.key, password, None).map_err(RepoError::Failed)?;
        self.pw = Some(Secret::from_text(password));
        Ok(())
    }

    pub fn init(&mut self) -> Result<(), RepoError> {
        if self.exists_repo() {
            return Ok(());
        }
        safety::check_write(&self.repo_path).map_err(RepoError::Failed)?;
        if let Some(p) = self.repo_path.parent() {
            fs::create_dir_all(p).map_err(|e| RepoError::Failed(e.to_string()))?;
        }
        self.run_cmd(&["init"], true)?;
        Ok(())
    }

    fn raw_snapshots(&mut self) -> Result<Vec<Value>, RepoError> {
        if !self.exists_repo() {
            return Ok(Vec::new());
        }
        let host = engine::set_name();
        let out = self.run_cmd(
            &["snapshots", "--json", "--no-lock", "--tag", TAG, "--host", &host],
            true,
        )?;
        let raw = String::from_utf8_lossy(&out.stdout);
        Ok(serde_json::from_str(if raw.trim().is_empty() { "[]" } else { &raw })
            .unwrap_or_default())
    }

    fn snap_metas(&mut self) -> Result<Vec<SnapMeta>, RepoError> {
        Ok(self
            .raw_snapshots()?
            .iter()
            .map(SnapMeta::from_json)
            .collect())
    }

    pub fn versions(&mut self) -> Result<Vec<VersionRow>, RepoError> {
        if !self.exists_repo() {
            return Ok(Vec::new());
        }
        let arr = self.raw_snapshots()?;
        let mut rows = Vec::new();
        for sn in arr {
            let t = sn
                .get("time")
                .and_then(Value::as_str)
                .and_then(parse_iso_timestamp);
            let sm = sn.get("summary").and_then(Value::as_object);
            let tags: Vec<&str> = sn
                .get("tags")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let home_dir = tags
                .iter()
                .find_map(|x| x.strip_prefix(HOME_TAG).and_then(parse_safe_home_tag))
                .unwrap_or_else(settings::home);
            let warn = tags
                .iter()
                .find_map(|x| {
                    x.strip_prefix("nfua-warnings:")
                        .and_then(|n| n.parse::<u64>().ok())
                })
                .unwrap_or(0);
            rows.push(VersionRow {
                name: format_stamp(t),
                id: sn
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                short_id: sn
                    .get("short_id")
                    .and_then(Value::as_str)
                    .map(String::from),
                time: t,
                status: if warn > 0 || !restic_tags_complete(&tags) {
                    "warnings".to_string()
                } else {
                    "ok".to_string()
                },
                files: sm
                    .and_then(|m| m.get("total_files_processed"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                bytes: sm
                    .and_then(|m| m.get("total_bytes_processed"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                bytes_new: sm
                    .and_then(|m| m.get("data_added_packed"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                warnings: warn,
                mode: Some("encrypted".to_string()),
                path: None,
                home: Some(home_dir),
            });
        }
        rows.sort_by(|a, b| {
            b.time
                .unwrap_or(0.0)
                .partial_cmp(&a.time.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(rows)
    }

    pub fn find(&mut self, name: &str) -> Result<Option<VersionRow>, RepoError> {
        let vs = self.versions()?;
        if vs.is_empty() {
            return Ok(None);
        }
        if matches!(name, "" | "latest" | "newest") {
            return Ok(vs.into_iter().next());
        }
        if let Some(exact) = vs.iter().find(|v| {
            v.name == name || v.id == name || v.short_id.as_deref() == Some(name)
        }) {
            return Ok(Some(exact.clone()));
        }
        let norm = name.replace(' ', "_").replace(':', "");
        Ok(vs
            .into_iter()
            .find(|v| v.name.starts_with(&norm) || v.id.starts_with(name)))
    }

    pub fn plan(&self) -> Map<String, Value> {
        let mut est = engine::plan(&self.s, &self.target, None);
        let b = est.get("bytes").cloned().unwrap_or(json!(0));
        est.insert("bytes_new".into(), b);
        est.insert(
            "note".into(),
            json!("encrypted: only changed parts are stored, compressed; the new size is known after the backup"),
        );
        est
    }

    pub fn need_room(&self) -> u64 {
        64 * 1024 * 1024
    }

    /// Exact H-35 cancel ladder: ONE SIGINT, then SIGTERM after 30s, then SIGKILL after 30s.
    pub fn cancel_pid(&self, pid: i32) {
        if pid <= 0 {
            return;
        }
        let Ok(mut st) = self.cancel_state.try_lock() else {
            return;
        };
        let now = Instant::now();
        let since = st.when.filter(|_| st.pid == pid).map(|w| now.duration_since(w));
        let sig = if let Some(since) = since {
            if st.sig == libc::SIGINT && since >= Self::CANCEL_GRACE {
                libc::SIGTERM
            } else if st.sig == libc::SIGTERM && since >= Self::KILL_GRACE {
                libc::SIGKILL
            } else {
                return;
            }
        } else {
            libc::SIGINT
        };
        st.pid = pid;
        st.sig = sig;
        st.when = Some(now);
        unsafe {
            libc::killpg(pid, sig);
        }
    }

    fn keep_args(&self) -> Vec<String> {
        let mut a = vec![
            "--keep-last".to_string(),
            self.s.keep_last.max(1).to_string(),
        ];
        if self.s.keep_daily > 0 {
            a.push("--keep-within-daily".into());
            a.push(format!("{}d", self.s.keep_daily));
        }
        if self.s.keep_weekly > 0 {
            a.push("--keep-within-weekly".into());
            a.push(format!("{}d", self.s.keep_weekly * 7));
        }
        if self.s.keep_monthly > 0 {
            a.push("--keep-within-monthly".into());
            a.push(format!("{}m", self.s.keep_monthly));
        }
        a
    }

    /// `--tag` filter that selects complete versions only (restic ANDs comma-joined tags).
    fn complete_filter() -> String {
        format!("{TAG},{COMPLETE_TAG}")
    }

    pub fn prune_plan(&mut self) -> Result<Vec<String>, RepoError> {
        if !self.exists_repo() {
            return Ok(Vec::new());
        }
        let metas = self.snap_metas()?;
        let mut res: Vec<String> = stale_partials(&metas)
            .into_iter()
            .map(|m| m.name.clone())
            .collect();
        let host = engine::set_name();
        let keep = self.keep_args();
        let filter = Self::complete_filter();
        let mut args: Vec<&str> = vec![
            "forget",
            "--dry-run",
            "--json",
            "--no-lock",
            "--tag",
            &filter,
            "--host",
            &host,
            "--group-by",
            "host",
        ];
        for k in &keep {
            args.push(k);
        }
        let out = self.run_cmd(&args, false)?;
        let raw = String::from_utf8_lossy(&out.stdout);
        let groups: Vec<Value> = serde_json::from_str(if raw.trim().is_empty() { "[]" } else { &raw })
            .unwrap_or_default();
        for g in groups {
            if let Some(rem) = g.get("remove").and_then(Value::as_array) {
                for sn in rem {
                    let t = sn
                        .get("time")
                        .and_then(Value::as_str)
                        .and_then(parse_iso_timestamp);
                    res.push(format_stamp(t));
                }
            }
        }
        Ok(res)
    }

    /// Retention after a complete backup. The keep rules count complete versions only, so a
    /// partial version can never push the newest complete one out; partial versions older than
    /// the newest complete one are removed. Must never run after a partial backup.
    pub fn prune(&mut self) -> Result<Vec<String>, RepoError> {
        safety::check_write(&self.repo_path).map_err(RepoError::Failed)?;
        let before = self.snap_metas()?;

        // Versions made before the completeness tags existed get theirs first.
        let legacy = |complete: bool| -> Vec<String> {
            before
                .iter()
                .filter(|m| !m.marked && m.complete == complete && !m.id.is_empty())
                .map(|m| m.id.clone())
                .collect()
        };
        let mut metas = before.clone();
        for (complete, tag) in [(true, COMPLETE_TAG), (false, PARTIAL_TAG)] {
            let ids = legacy(complete);
            if ids.is_empty() {
                continue;
            }
            let mut args: Vec<&str> = vec!["tag", "--add", tag];
            args.extend(ids.iter().map(String::as_str));
            self.run_cmd(&args, true)?;
            // Tagging rewrites the version, which gives it a new ID.
            metas = self.snap_metas()?;
        }

        let stale: Vec<String> = stale_partials(&metas)
            .into_iter()
            .map(|m| m.id.clone())
            .collect();
        if !stale.is_empty() {
            let mut args: Vec<&str> = vec!["forget"];
            args.extend(stale.iter().map(String::as_str));
            self.run_cmd(&args, true)?;
        }

        let host = engine::set_name();
        let keep = self.keep_args();
        let filter = Self::complete_filter();
        let mut args: Vec<&str> = vec![
            "forget",
            "--tag",
            &filter,
            "--host",
            &host,
            "--group-by",
            "host",
        ];
        for k in &keep {
            args.push(k);
        }
        self.run_cmd(&args, true)?;

        let after: std::collections::HashSet<String> =
            self.snap_metas()?.into_iter().map(|m| m.name).collect();
        let gone: Vec<String> = before
            .into_iter()
            .map(|m| m.name)
            .filter(|n| !after.contains(n))
            .collect();
        if !gone.is_empty() {
            self.run_cmd(&["prune"], true)?;
        }
        Ok(gone)
    }

    pub fn delete(&mut self, v: &VersionRow) -> Result<(), RepoError> {
        safety::require().map_err(RepoError::Failed)?;
        safety::check_write(&self.repo_path).map_err(RepoError::Failed)?;
        let _ = self.run_cmd(&["unlock"], false);
        self.run_cmd(&["forget", "--prune", &v.id], true)?;
        Ok(())
    }

    pub fn backup(
        &mut self,
        progress: &mut dyn FnMut(Map<String, Value>),
        stop: &dyn Fn() -> bool,
    ) -> Result<Map<String, Value>, RepoError> {
        safety::require().map_err(RepoError::Failed)?;
        let b = restic_bin().ok_or_else(|| RepoError::Failed(MISSING_RESTIC.to_string()))?;
        let pw = self.password()?;
        self.init()?;
        safety::check_write(&self.repo_path).map_err(RepoError::Failed)?;
        let _ = self.run_cmd(&["unlock"], false);

        let home_pb = settings::home();
        let home_str = home_pb.to_string_lossy().to_string();
        let src = settings::present_sources(&settings::sources(&self.s, None), None);
        if src.is_empty() {
            return Err(RepoError::Failed(
                "Nothing to back up: none of the chosen folders exists.".to_string(),
            ));
        }
        let abs_src: Vec<String> = src
            .iter()
            .map(|x| {
                if x.kind == "home" {
                    if x.path.is_empty() {
                        home_str.clone()
                    } else {
                        home_pb.join(&x.path).to_string_lossy().to_string()
                    }
                } else {
                    x.path.clone()
                }
            })
            .collect();
        let mut ex = restic_excludes(&engine::exclude_lines(&self.s, &self.target, &src), &home_str);
        ex.push(escape_restic_pattern(&self.repo_path.to_string_lossy()));
        let cache = settings::cache_dir();
        let _ = fs::create_dir_all(&cache);
        let exf = cache.join("restic-excludes");
        if let Ok(mut f) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&exf)
        {
            let _ = f.write_all(format!("{}\n", ex.join("\n")).as_bytes());
        }

        let mut argv: Vec<String> = Vec::new();
        if let Some(nice) = which("nice") {
            argv.push(nice.to_string_lossy().to_string());
            argv.push("-n".into());
            argv.push("10".into());
        }
        if let Some(ionice) = which("ionice") {
            argv.push(ionice.to_string_lossy().to_string());
            argv.push("-c2".into());
            argv.push("-n7".into());
        }
        let pipe = PasswordPipe::create(&pw)?;
        let read_fd = pipe.raw_fd();
        argv.push(b.to_string_lossy().to_string());
        argv.push("--password-file".into());
        argv.push(pipe.dev_fd_path());
        argv.push("backup".into());
        argv.push("--json".into());
        argv.push("--host".into());
        argv.push(engine::set_name());
        argv.push("--tag".into());
        argv.push(TAG.into());
        argv.push("--tag".into());
        argv.push(format!("{HOME_TAG}{home_str}"));
        // Partial until proven complete (see below), so an interrupted run never counts.
        argv.push("--tag".into());
        argv.push(PARTIAL_TAG.into());
        argv.push("--exclude-file".into());
        argv.push(exf.to_string_lossy().to_string());
        argv.push("--exclude-caches".into());
        argv.extend(abs_src);

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("RESTIC_REPOSITORY", &self.repo_path)
            .env("RESTIC_CACHE_DIR", cache.join("restic"))
            .env("RESTIC_PROGRESS_FPS", "2")
            .env("LC_ALL", "C")
            .env_remove("RESTIC_PASSWORD")
            .env_remove("RESTIC_PASSWORD_FILE")
            .env_remove("RESTIC_PASSWORD_COMMAND");
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                if libc::fcntl(read_fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
        // Feed the password only now that restic (its reader) is running.
        let feeder = pipe.start();
        let pid = child.id() as i32;

        let mut stdout = child.stdout.take().ok_or_else(|| RepoError::Failed("no stdout".into()))?;
        let mut stderr = child.stderr.take().ok_or_else(|| RepoError::Failed("no stderr".into()))?;
        let out_fd = stdout.as_raw_fd();
        let err_fd = stderr.as_raw_fd();
        let mut out_open = true;
        let mut err_open = true;
        let mut out_buf: Vec<u8> = Vec::new();
        let mut err_buf: Vec<u8> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut err_lines: Vec<String> = Vec::new();
        let mut summary = Map::new();
        let mut last_report = Instant::now() - Duration::from_secs(1);
        let mut chunk = [0u8; 65536];

        while out_open || err_open {
            if stop() {
                self.cancel_pid(pid);
            }
            let mut fds = [
                libc::pollfd {
                    fd: if out_open { out_fd } else { -1 },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if err_open { err_fd } else { -1 },
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) };
            if rc <= 0 {
                continue;
            }
            if out_open && (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => out_open = false,
                    Ok(n) => {
                        out_buf.extend_from_slice(&chunk[..n]);
                        let mut start = 0;
                        for i in 0..out_buf.len() {
                            if out_buf[i] == b'\n' {
                                if let Ok(val) = serde_json::from_slice::<Value>(&out_buf[start..i])
                                {
                                    if let Some(obj) = val.as_object() {
                                        match obj.get("message_type").and_then(Value::as_str) {
                                            Some("status") => {
                                                let now = Instant::now();
                                                if now.duration_since(last_report)
                                                    >= Duration::from_millis(500)
                                                {
                                                    last_report = now;
                                                    let pct = (100.0
                                                        * obj
                                                            .get("percent_done")
                                                            .and_then(Value::as_f64)
                                                            .unwrap_or(0.0))
                                                    .min(99.0);
                                                    let secs = obj
                                                        .get("seconds_remaining")
                                                        .and_then(Value::as_u64)
                                                        .unwrap_or(0);
                                                    let mut pm = Map::new();
                                                    pm.insert("phase".into(), json!("encrypted"));
                                                    pm.insert("percent".into(), json!(pct));
                                                    pm.insert("rate".into(), Value::Null);
                                                    pm.insert(
                                                        "eta".into(),
                                                        json!(format!(
                                                            "{}:{:02}:{:02}",
                                                            secs / 3600,
                                                            (secs / 60) % 60,
                                                            secs % 60
                                                        )),
                                                    );
                                                    progress(pm);
                                                }
                                            }
                                            Some("error") => {
                                                let item = obj
                                                    .get("item")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("");
                                                let msg = obj
                                                    .get("error")
                                                    .and_then(|e| {
                                                        e.get("message")
                                                            .and_then(Value::as_str)
                                                            .or_else(|| e.as_str())
                                                    })
                                                    .unwrap_or("");
                                                errors.push(format!("{item}: {msg}"));
                                            }
                                            Some("summary") => {
                                                summary = obj.clone();
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                start = i + 1;
                            }
                        }
                        if start > 0 {
                            out_buf.drain(..start);
                        }
                    }
                }
            }
            if err_open && (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => err_open = false,
                    Ok(n) => {
                        err_buf.extend_from_slice(&chunk[..n]);
                        let mut start = 0;
                        for i in 0..err_buf.len() {
                            if err_buf[i] == b'\n' {
                                let line = String::from_utf8_lossy(&err_buf[start..i])
                                    .trim()
                                    .to_string();
                                start = i + 1;
                                if !line.is_empty() && err_lines.len() < 200 {
                                    err_lines.push(line);
                                }
                            }
                        }
                        if start > 0 {
                            err_buf.drain(..start);
                        }
                    }
                }
            }
        }
        let status = child.wait();
        drop(feeder);
        let status = status.map_err(|e| RepoError::Failed(e.to_string()))?;
        let rc = status.code().unwrap_or(1);

        for ln in &err_lines {
            if let Ok(val) = serde_json::from_str::<Value>(ln) {
                if val.get("message_type").and_then(Value::as_str) == Some("error") {
                    let item = val.get("item").and_then(Value::as_str).unwrap_or("");
                    let msg = val
                        .get("error")
                        .and_then(|e| {
                            e.get("message")
                                .and_then(Value::as_str)
                                .or_else(|| e.as_str())
                        })
                        .unwrap_or("");
                    errors.push(format!("{item}: {msg}"));
                }
            } else if ln.starts_with("error") {
                errors.push(ln.clone());
            }
        }
        if rc == 3 && errors.is_empty() {
            errors.push("some files could not be read".to_string());
        }
        if stop() {
            return Err(RepoError::Failed("cancelled".to_string()));
        }
        let sid = summary
            .get("snapshot_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if (rc != 0 && rc != 3) || sid.is_empty() {
            let msg = err_lines
                .iter()
                .rev()
                .find(|x| !x.is_empty() && !x.starts_with('{'))
                .cloned()
                .unwrap_or_else(|| format!("code {rc}"));
            if rc == 12 || msg.contains("wrong password") {
                return Err(RepoError::NeedPassword(
                    "The password does not open this encrypted backup.".to_string(),
                ));
            }
            return Err(RepoError::Failed(format!("restic stopped: {msg}")));
        }
        // Exit 3 means some files could not be read: the version is partial. Only a clean
        // exit with no error lines makes it complete.
        let mut complete = rc == 0 && errors.is_empty();
        if complete {
            complete = self
                .run_cmd(
                    &["tag", "--remove", PARTIAL_TAG, "--add", COMPLETE_TAG, &sid],
                    true,
                )
                .is_ok();
        } else {
            let wtag = format!("{WARNINGS_TAG}{}", errors.len());
            let _ = self.run_cmd(&["tag", "--add", &wtag, &sid], false);
        }
        // Never prune after a partial run: older versions may hold files this run missed.
        let pruned = if complete {
            self.prune().unwrap_or_default()
        } else {
            Vec::new()
        };
        let t = summary
            .get("backup_start")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp)
            .unwrap_or_else(now_unix);
        let name = format_stamp(Some(t));
        // Tagging rewrites the version under a new ID.
        let id = self
            .snap_metas()
            .ok()
            .and_then(|ms| ms.into_iter().find(|m| m.name == name).map(|m| m.id))
            .filter(|id| !id.is_empty())
            .unwrap_or(sid);
        let mut out = Map::new();
        out.insert("name".into(), json!(name));
        out.insert("id".into(), json!(id));
        out.insert("complete".into(), json!(complete));
        if !complete {
            out.insert("prune_skipped".into(), json!(true));
        }
        out.insert(
            "status".into(),
            json!(if complete { "ok" } else { "warnings" }),
        );
        out.insert(
            "files".into(),
            summary
                .get("total_files_processed")
                .cloned()
                .unwrap_or(json!(0)),
        );
        out.insert(
            "bytes".into(),
            summary
                .get("total_bytes_processed")
                .cloned()
                .unwrap_or(json!(0)),
        );
        out.insert(
            "bytes_new".into(),
            summary
                .get("data_added_packed")
                .cloned()
                .unwrap_or(json!(0)),
        );
        out.insert(
            "files_new".into(),
            summary.get("files_new").cloned().unwrap_or(json!(0)),
        );
        out.insert("warnings".into(), json!(errors.len()));
        out.insert("pruned".into(), json!(pruned));
        out.insert("mode".into(), json!("encrypted"));
        Ok(out)
    }

    pub fn listing(&mut self, v: &VersionRow) -> Result<HashMap<String, Vec<ChildEntry>>, RepoError> {
        if let Some(cached) = self.ls_cache.get(&v.id) {
            return Ok(cached.clone());
        }
        let out = self.run_cmd(&["ls", "--json", "--no-lock", &v.id], true)?;
        let home_str = v
            .home
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| settings::home().to_string_lossy().to_string());
        let mut kids: HashMap<String, Vec<ChildEntry>> = HashMap::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Ok(d) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if d.get("struct_type").and_then(Value::as_str) != Some("node") {
                continue;
            }
            let Some(vp) = to_view(d.get("path").and_then(Value::as_str).unwrap_or(""), &home_str)
            else {
                continue;
            };
            if vp == "home" {
                continue;
            }
            let parent = match vp.rsplit_once('/') {
                Some((p, _)) => p.to_string(),
                None => String::new(),
            };
            kids.entry(parent).or_default().push(ChildEntry {
                name: d
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                is_dir: d.get("type").and_then(Value::as_str) == Some("dir"),
                size: d.get("size").and_then(Value::as_u64).unwrap_or(0),
                mtime: d
                    .get("mtime")
                    .and_then(Value::as_str)
                    .and_then(parse_iso_timestamp),
            });
        }
        let root_keys: Vec<String> = kids
            .keys()
            .filter(|k| k.starts_with("root/"))
            .cloned()
            .collect();
        for k in root_keys {
            let mut cur = k;
            while let Some((parent, name)) = cur.rsplit_once('/') {
                let p_owned = parent.to_string();
                let n_owned = name.to_string();
                let list = kids.entry(p_owned.clone()).or_default();
                if !list.iter().any(|c| c.name == n_owned) {
                    list.push(ChildEntry {
                        name: n_owned,
                        is_dir: true,
                        size: 0,
                        mtime: None,
                    });
                }
                cur = p_owned;
            }
        }
        let has_home = kids.contains_key("home") || kids.keys().any(|k| k.starts_with("home/"));
        let has_root = kids.contains_key("root") || kids.keys().any(|k| k.starts_with("root/"));
        if has_home {
            kids.entry(String::new()).or_default().push(ChildEntry {
                name: "home".into(),
                is_dir: true,
                size: 0,
                mtime: None,
            });
        }
        if has_root {
            kids.entry(String::new()).or_default().push(ChildEntry {
                name: "root".into(),
                is_dir: true,
                size: 0,
                mtime: None,
            });
        }
        for list in kids.values_mut() {
            list.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
        }
        self.ls_cache.insert(v.id.clone(), kids.clone());
        Ok(kids)
    }

    pub fn exists(&mut self, v: &VersionRow, rel: &str) -> Result<bool, RepoError> {
        let kids = self.listing(v)?;
        let (parent, name) = match rel.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", rel),
        };
        Ok(kids
            .get(parent)
            .map(|list| list.iter().any(|c| c.name == name))
            .unwrap_or(false))
    }

    pub fn head(&mut self, v: &VersionRow, rel: &str, limit: usize) -> Result<Vec<u8>, RepoError> {
        let home_str = v
            .home
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| settings::home().to_string_lossy().to_string());
        let abs = to_abs(rel, &home_str);
        let (mut cmd, pipe) = self.build_cmd(&["dump", "--no-lock", &v.id, &abs])?;
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
        let _feeder = pipe.start();
        let mut buf = vec![0u8; limit];
        let mut read_total = 0;
        if let Some(mut stdout) = child.stdout.take() {
            while read_total < limit {
                match stdout.read(&mut buf[read_total..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => read_total += n,
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        buf.truncate(read_total);
        Ok(buf)
    }

    pub fn opened(&mut self, v: &VersionRow, items: &[String]) -> Result<OpenedView, RepoError> {
        self.opened_with(v, items, &settings::home(), &mut |_| {}, &|| false)
    }

    /// Unpack `items` of `v` into a private staging folder. The free space for the
    /// staging copy (and for the restored copy, when `dest` is on the same disk) is
    /// checked first; `progress` gets 0.0..=1.0 while restic works, and `stop()` kills
    /// restic and removes the partial staging folder.
    pub fn opened_with(
        &mut self,
        v: &VersionRow,
        items: &[String],
        dest: &Path,
        progress: &mut dyn FnMut(f64),
        stop: &dyn Fn() -> bool,
    ) -> Result<OpenedView, RepoError> {
        let home_str = v
            .home
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| settings::home().to_string_lossy().to_string());
        let mut includes: Vec<String> = Vec::new();
        for it in items {
            let clean = restore::check_item(it).map_err(RepoError::Failed)?;
            includes.push("--include".into());
            includes.push(escape_restic_pattern(&to_abs(&clean, &home_str)));
        }
        let need = selection_bytes(&self.listing(v)?, items);
        if stop() {
            return Err(RepoError::Failed(restore::cancelled_text()));
        }

        let base = settings::cache_dir().join(format!(
            "staging-{}-{}",
            format_stamp(None),
            std::process::id()
        ));
        safety::check_write(&base).map_err(RepoError::Failed)?;
        let stage = base.join("stage");
        let view = base.join("view");
        paths::create_dir_0700(&base).map_err(|e| RepoError::Failed(e.to_string()))?;
        let res = (|| {
            paths::create_dir_0700(&stage).map_err(|e| RepoError::Failed(e.to_string()))?;
            paths::create_dir_0700(&view).map_err(|e| RepoError::Failed(e.to_string()))?;
            check_staging_space(&base, dest, need).map_err(RepoError::Failed)?;
            let mut args_owned: Vec<String> = vec![
                "restore".into(),
                "--json".into(),
                "--no-lock".into(),
                v.id.clone(),
                "--target".into(),
                stage.to_string_lossy().to_string(),
            ];
            args_owned.extend(includes);
            let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
            self.run_watched(&arg_refs, progress, stop)?;
            if let Some(rel_home) = safe_stage_rel_home(&home_str) {
                let h_stage = stage.join(&rel_home);
                if fs::symlink_metadata(&h_stage)
                    .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                {
                    fs::rename(&h_stage, view.join("home")).map_err(|e| {
                        RepoError::Failed(format!("{}: {e}", h_stage.display()))
                    })?;
                }
            }
            fs::rename(&stage, view.join("root"))
                .map_err(|e| RepoError::Failed(format!("{}: {e}", stage.display())))?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = engine::rmtree(&base);
            return Err(e);
        }
        Ok(OpenedView {
            view_path: view,
            cleanup_dir: Some(base),
        })
    }

    /// Run restic like `run_cmd(args, true)`, but watch it: progress lines from `--json`
    /// go to `progress`, and `stop()` kills the child through its process handle.
    fn run_watched(
        &mut self,
        args: &[&str],
        progress: &mut dyn FnMut(f64),
        stop: &dyn Fn() -> bool,
    ) -> Result<(), RepoError> {
        let (mut cmd, pipe) = self.build_cmd(args)?;
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
        // The reader exists now; feed the password while the child is watched. Dropping the
        // feeder afterwards cancels a write that a killed child never consumed.
        let feeder = pipe.start();
        let result = watch_child(child, args, progress, stop);
        drop(feeder);
        result
    }
}

/// Wait for a restic child with piped stdout/stderr: forward `--json` progress, kill it
/// through its handle when `stop()` turns true, and map a failed exit like `run_cmd`.
fn watch_child(
    mut child: std::process::Child,
    args: &[&str],
    progress: &mut dyn FnMut(f64),
    stop: &dyn Fn() -> bool,
) -> Result<(), RepoError> {
    use std::io::BufRead;
    use std::sync::mpsc::{self, RecvTimeoutError};

    let (tx, rx) = mpsc::channel::<f64>();
    let out_t = child.stdout.take().map(|o| {
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(o).lines() {
                let Ok(l) = line else { break };
                if let Some(p) = restic_restore_progress(&l) {
                    let _ = tx.send(p);
                }
            }
        })
    });
    let err_t = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = e.read_to_end(&mut b);
            b
        })
    });
    let join_readers = |out_t: Option<std::thread::JoinHandle<()>>,
                        err_t: Option<std::thread::JoinHandle<Vec<u8>>>| {
        if let Some(t) = out_t {
            let _ = t.join();
        }
        err_t.and_then(|t| t.join().ok()).unwrap_or_default()
    };
    let status = loop {
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            join_readers(out_t, err_t);
            return Err(RepoError::Failed(restore::cancelled_text()));
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                join_readers(out_t, err_t);
                return Err(RepoError::Failed(format!("restic: {e}")));
            }
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(p) => progress(p),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let err_b = join_readers(out_t, err_t);
    while let Ok(p) = rx.try_recv() {
        progress(p);
    }
    if !status.success() {
        let code = status.code().unwrap_or(-1);
        let err = String::from_utf8_lossy(&err_b).trim().to_string();
        if code == 12 || err.contains("wrong password") || err.contains("no key found") {
            return Err(RepoError::NeedPassword(
                "The password does not open this encrypted backup.".to_string(),
            ));
        }
        let last = err
            .lines()
            .last()
            .map(String::from)
            .unwrap_or_else(|| format!("code {code}"));
        return Err(RepoError::Failed(format!(
            "restic {}: {last}",
            args.first().copied().unwrap_or("")
        )));
    }
    Ok(())
}

/// `percent_done` of a `restic restore --json` status line.
fn restic_restore_progress(line: &str) -> Option<f64> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("message_type").and_then(Value::as_str) != Some("status") {
        return None;
    }
    v.get("percent_done")
        .and_then(Value::as_f64)
        .map(|p| p.clamp(0.0, 1.0))
}

/// Bytes of every file at or below the selected items, from a restic listing.
fn selection_bytes(kids: &HashMap<String, Vec<ChildEntry>>, items: &[String]) -> u64 {
    let mut total = 0u64;
    for it in items {
        let it = it.trim_matches('/');
        let (parent, name) = it.rsplit_once('/').unwrap_or(("", it));
        let Some(entry) = kids.get(parent).and_then(|l| l.iter().find(|c| c.name == name)) else {
            continue;
        };
        if !entry.is_dir {
            total = total.saturating_add(entry.size);
            continue;
        }
        let prefix = format!("{it}/");
        for (dir, list) in kids {
            if dir == it || dir.starts_with(&prefix) {
                for c in list.iter().filter(|c| !c.is_dir) {
                    total = total.saturating_add(c.size);
                }
            }
        }
    }
    total
}

/// Refuse to unpack when the staging disk cannot hold the selection (twice over when the
/// restored files land on that same disk).
fn check_staging_space(stage: &Path, dest: &Path, bytes: u64) -> Result<(), String> {
    let (sdev, sfree) = crate::restore_fs::volume_of(stage)
        .map_err(|e| format!("{}: {e}", stage.display()))?;
    let same_disk = crate::restore_fs::volume_of(dest).is_ok_and(|(d, _)| d == sdev);
    let want = restore::space_needed(if same_disk {
        bytes.saturating_mul(2)
    } else {
        bytes
    });
    if want > sfree {
        return Err(restore::space_error(stage, want, sfree));
    }
    Ok(())
}

#[cfg(test)]
mod staging_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn sh(script: &str) -> std::process::Child {
        Command::new("/bin/sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    fn watch_child_reports_progress_and_cancel_kills_the_child() {
        let child = sh(
            "echo '{\"message_type\":\"status\",\"percent_done\":0.25}'; \
             echo 'not json'; exec sleep 30",
        );
        let pid = child.id() as libc::pid_t;
        let seen = AtomicBool::new(false);
        let mut got = Vec::new();
        let mut progress = |p: f64| {
            got.push(p);
            seen.store(true, Ordering::SeqCst);
        };
        let stop = || seen.load(Ordering::SeqCst);
        let started = Instant::now();
        let res = watch_child(child, &["restore"], &mut progress, &stop);
        assert!(started.elapsed() < Duration::from_secs(10), "cancel must not wait for the child");
        match res {
            Err(RepoError::Failed(m)) => assert_eq!(m, restore::cancelled_text()),
            other => panic!("expected cancel, got {other:?}"),
        }
        assert_eq!(got, vec![0.25]);
        // The child was killed and reaped through its handle.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "restic stand-in still running");
    }

    #[test]
    fn run_watched_feeds_the_password_to_restic() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nfua-backup-watched-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let standin = dir.join("restic");
        // `--password-file /dev/fd/N <args>`: exit 12 ("wrong password") unless the pipe
        // carries exactly the cached password.
        std::fs::write(
            &standin,
            "#!/bin/sh\n[ \"$1\" = --password-file ] || exit 2\n\
             pw=$(cat \"$2\")\n[ \"$pw\" = 'watched pass phrase' ] || { echo 'wrong password' >&2; exit 12; }\n\
             echo '{\"message_type\":\"status\",\"percent_done\":0.5}'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut repo = ResticRepo {
            s: BackupSettings::default(),
            target: dir.clone(),
            repo_path: dir.join("set.encrypted"),
            key: "test".into(),
            pw: Some(Secret::from_text("watched pass phrase")),
            cancel_state: Arc::new(Mutex::new(ResticCancelState::default())),
            ls_cache: HashMap::new(),
        };
        let prev = std::env::var_os("NFUA_BACKUP_RESTIC");
        std::env::set_var("NFUA_BACKUP_RESTIC", &standin);
        let mut got = Vec::new();
        let started = Instant::now();
        let res = repo.run_watched(&["restore", "latest"], &mut |p| got.push(p), &|| false);
        match prev {
            Some(v) => std::env::set_var("NFUA_BACKUP_RESTIC", v),
            None => std::env::remove_var("NFUA_BACKUP_RESTIC"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(started.elapsed() < Duration::from_secs(20), "password feed stalled");
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(got, vec![0.5]);
    }

    #[test]
    fn watch_child_maps_a_failed_exit() {
        let child = sh("echo 'Fatal: unable to open repository' >&2; exit 1");
        let res = watch_child(child, &["restore"], &mut |_| {}, &|| false);
        match res {
            Err(RepoError::Failed(m)) => {
                assert!(m.contains("restic restore: Fatal: unable to open repository"), "{m}")
            }
            other => panic!("expected failure, got {other:?}"),
        }
        let child = sh("echo 'wrong password or no key found' >&2; exit 12");
        assert!(matches!(
            watch_child(child, &["restore"], &mut |_| {}, &|| false),
            Err(RepoError::NeedPassword(_))
        ));
        let child = sh("exit 0");
        assert!(watch_child(child, &["restore"], &mut |_| {}, &|| false).is_ok());
    }

    #[test]
    fn selection_bytes_sums_every_file_below_the_items() {
        let entry = |name: &str, is_dir: bool, size: u64| ChildEntry {
            name: name.into(),
            is_dir,
            size,
            mtime: None,
        };
        let mut kids: HashMap<String, Vec<ChildEntry>> = HashMap::new();
        kids.insert(String::new(), vec![entry("home", true, 0)]);
        kids.insert("home".into(), vec![entry("Docs", true, 0), entry("a.txt", false, 5)]);
        kids.insert("home/Docs".into(), vec![entry("b.txt", false, 7), entry("sub", true, 0)]);
        kids.insert("home/Docs/sub".into(), vec![entry("c.txt", false, 11)]);
        kids.insert("home/Docsx".into(), vec![entry("z.txt", false, 1000)]);
        assert_eq!(selection_bytes(&kids, &["home/Docs".into()]), 18);
        assert_eq!(selection_bytes(&kids, &["home/a.txt".into()]), 5);
        assert_eq!(selection_bytes(&kids, &["home/missing".into()]), 0);
        assert_eq!(selection_bytes(&kids, &["home".into()]), 1023);
    }

    #[test]
    fn staging_space_counts_twice_on_the_same_disk() {
        let tmp = std::env::temp_dir();
        let (_, free) = crate::restore_fs::volume_of(&tmp).unwrap();
        assert!(check_staging_space(&tmp, &tmp, 1024).is_ok());
        // Fits once, but not twice (staging copy + restored copy on the same disk).
        let once = free.saturating_sub(restore::space_needed(0)).saturating_mul(2) / 3;
        if once > 0 && restore::space_needed(once) <= free {
            assert!(check_staging_space(&tmp, &tmp, once).is_err());
        }
        let err = check_staging_space(&tmp, &tmp, free).unwrap_err();
        assert!(err.contains("free space") || err.contains("вільного місця"), "{err}");
    }
}

// =========================================================================
// Unified Repo enum
// =========================================================================

pub enum Repo {
    Folders(FolderRepo),
    Encrypted(ResticRepo),
}

impl Repo {
    pub fn open(s: BackupSettings, target: PathBuf) -> Self {
        if s.kind == "encrypted" {
            Self::Encrypted(ResticRepo::new(s, target))
        } else {
            Self::Folders(FolderRepo::new(s, target))
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Folders(_) => "folders",
            Self::Encrypted(_) => "encrypted",
        }
    }

    pub fn location_dir(&self) -> &Path {
        match self {
            Self::Folders(r) => &r.sdir,
            Self::Encrypted(r) => &r.repo_path,
        }
    }

    pub fn versions(&mut self) -> Result<Vec<VersionRow>, RepoError> {
        match self {
            Self::Folders(r) => Ok(r.versions()),
            Self::Encrypted(r) => r.versions(),
        }
    }

    pub fn find(&mut self, name: &str) -> Result<Option<VersionRow>, RepoError> {
        match self {
            Self::Folders(r) => Ok(r.find(name)),
            Self::Encrypted(r) => r.find(name),
        }
    }

    pub fn plan(&self) -> Map<String, Value> {
        match self {
            Self::Folders(r) => r.plan(),
            Self::Encrypted(r) => r.plan(),
        }
    }

    pub fn need_room(&self, est: &Map<String, Value>) -> u64 {
        match self {
            Self::Folders(r) => r.need_room(est),
            Self::Encrypted(r) => r.need_room(),
        }
    }

    pub fn prune_plan(&mut self) -> Result<Vec<String>, RepoError> {
        match self {
            Self::Folders(r) => Ok(r.prune_plan()),
            Self::Encrypted(r) => r.prune_plan(),
        }
    }

    pub fn links(&self) -> bool {
        match self {
            Self::Folders(r) => r.links(),
            Self::Encrypted(_) => true,
        }
    }

    pub fn delete(&mut self, v: &VersionRow) -> Result<(), RepoError> {
        match self {
            Self::Folders(r) => r.delete(v),
            Self::Encrypted(r) => r.delete(v),
        }
    }

    pub fn exists(&mut self, v: &VersionRow, rel: &str) -> Result<bool, RepoError> {
        match self {
            Self::Folders(r) => Ok(r.exists(v, rel)),
            Self::Encrypted(r) => r.exists(v, rel),
        }
    }

    pub fn children(&mut self, v: &VersionRow, rel: &str) -> Result<Vec<ChildEntry>, RepoError> {
        match self {
            Self::Folders(r) => Ok(r.children(v, rel)),
            Self::Encrypted(r) => Ok(r.listing(v)?.get(rel).cloned().unwrap_or_default()),
        }
    }

    pub fn head(&mut self, v: &VersionRow, rel: &str, limit: usize) -> Result<Vec<u8>, RepoError> {
        match self {
            Self::Folders(r) => r.head(v, rel, limit),
            Self::Encrypted(r) => r.head(v, rel, limit),
        }
    }

    pub fn opened(&mut self, v: &VersionRow, items: &[String]) -> Result<OpenedView, RepoError> {
        match self {
            Self::Folders(r) => r.opened(v),
            Self::Encrypted(r) => r.opened(v, items),
        }
    }

    /// [`Repo::opened`] with free-space check, progress and cancel (encrypted backups).
    pub fn opened_with(
        &mut self,
        v: &VersionRow,
        items: &[String],
        dest: &Path,
        progress: &mut dyn FnMut(f64),
        stop: &dyn Fn() -> bool,
    ) -> Result<OpenedView, RepoError> {
        match self {
            Self::Folders(r) => r.opened(v),
            Self::Encrypted(r) => r.opened_with(v, items, dest, progress, stop),
        }
    }
}

#[cfg(test)]
mod sec_tests {
    use super::*;

    /// Spawn `sh -c script` with the pipe's read end as `$1`, the way restic gets it.
    fn spawn_reader(pipe: &PasswordPipe, script: &str) -> std::process::Child {
        let read_fd = pipe.raw_fd();
        let path = pipe.dev_fd_path();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script, "sh", &path])
            .env_remove("RESTIC_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(read_fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().unwrap()
    }

    #[test]
    fn password_pipe_delivers_secret_via_dev_fd_without_env() {
        let pipe = PasswordPipe::create(&Secret::from_text("s3cr3t-passphrase!")).unwrap();
        let child = spawn_reader(&pipe, "cat \"$1\" && test -z \"${RESTIC_PASSWORD:-}\"");
        let feeder = pipe.start();
        let out = child.wait_with_output().unwrap();
        feeder.finish().unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "s3cr3t-passphrase!");
    }

    #[test]
    fn password_larger_than_the_pipe_buffer_reaches_a_slow_reader() {
        // 200 KiB: far beyond the 64 KiB pipe buffer. Making the pipe must not block, and the
        // whole password must arrive even though the reader starts late.
        let big: String = (0..200 * 1024).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        let secret = Secret::from_text(&big);
        let started = Instant::now();
        let pipe = PasswordPipe::create(&secret).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        let child = spawn_reader(&pipe, "sleep 0.3; cat \"$1\" | wc -c");
        let feeder = pipe.start();
        let out = child.wait_with_output().unwrap();
        feeder.finish().expect("whole password written");
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            (200 * 1024).to_string()
        );
    }

    #[test]
    fn password_writer_gives_up_when_the_reader_never_reads() {
        let secret = Secret::from_text(&"x".repeat(200 * 1024));
        // Reader exits without reading: the writer must stop instead of hanging.
        let pipe = PasswordPipe::create(&secret).unwrap();
        let child = spawn_reader(&pipe, "exit 0");
        let feeder = pipe.start();
        let _ = child.wait_with_output().unwrap();
        let t = Instant::now();
        assert!(feeder.finish().is_err());
        assert!(t.elapsed() < Duration::from_secs(5));

        // Reader alive but never reading: the deadline ends the writer.
        let pipe = PasswordPipe::create(&secret).unwrap();
        let mut child = spawn_reader(&pipe, "sleep 5");
        let feeder = pipe.start_with_deadline(Duration::from_millis(300));
        let t = Instant::now();
        let err = feeder.finish().expect_err("deadline");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(3));
        let _ = child.kill();
        let _ = child.wait();

        // Dropping the feeder cancels a pending write promptly.
        let pipe = PasswordPipe::create(&secret).unwrap();
        let mut child = spawn_reader(&pipe, "sleep 5");
        let feeder = pipe.start();
        let t = Instant::now();
        drop(feeder);
        assert!(t.elapsed() < Duration::from_secs(2));
        let _ = child.kill();
        let _ = child.wait();
    }

    fn meta(time: &str, tags: &[&str]) -> SnapMeta {
        SnapMeta::from_json(&json!({
            "id": format!("id-{time}"),
            "time": time,
            "tags": tags,
        }))
    }

    #[test]
    fn restic_completeness_from_tags() {
        assert!(restic_tags_complete(&["nfua", COMPLETE_TAG]));
        assert!(!restic_tags_complete(&["nfua", PARTIAL_TAG]));
        assert!(!restic_tags_complete(&["nfua", PARTIAL_TAG, COMPLETE_TAG]));
        // Made before the completeness tags: a warning count means partial.
        assert!(restic_tags_complete(&["nfua", "nfua-home:/home/u"]));
        assert!(!restic_tags_complete(&["nfua", "nfua-warnings:3"]));
        let m = meta("2026-11-28T10:00:00Z", &["nfua"]);
        assert!(m.complete && !m.marked);
        assert!(meta("2026-11-28T10:00:00Z", &["nfua", PARTIAL_TAG]).marked);
    }

    #[test]
    fn restic_stale_partials_are_only_those_older_than_newest_complete() {
        let snaps = vec![
            meta("2026-11-28T12:00:00Z", &["nfua", PARTIAL_TAG]),
            meta("2026-11-28T11:00:00Z", &["nfua", COMPLETE_TAG]),
            meta("2026-11-28T10:00:00Z", &["nfua", PARTIAL_TAG, "nfua-warnings:2"]),
            meta("2026-11-27T10:00:00Z", &["nfua", "nfua-warnings:1"]),
            meta("2026-11-26T10:00:00Z", &["nfua", COMPLETE_TAG]),
        ];
        let stale: Vec<&str> = stale_partials(&snaps).iter().map(|m| m.id.as_str()).collect();
        assert_eq!(stale, vec!["id-2026-11-28T10:00:00Z", "id-2026-11-27T10:00:00Z"]);

        // Only partial versions: nothing is stale and nothing is removed.
        let only_partial = vec![
            meta("2026-11-28T12:00:00Z", &["nfua", PARTIAL_TAG]),
            meta("2026-11-27T12:00:00Z", &["nfua", "nfua-warnings:1"]),
        ];
        assert!(stale_partials(&only_partial).is_empty());
    }

    #[test]
    fn restic_keep_rules_select_complete_versions_only() {
        assert_eq!(ResticRepo::complete_filter(), "nfua,nfua-complete");
    }

    #[test]
    fn unencrypted_folders_exclude_nfua_secrets() {
        let s = BackupSettings::default();
        assert_eq!(s.kind, "folders");
        let ex = settings::excludes(&s);
        for p in [
            "/.local/share/nfua/clipboard/",
            "/.local/share/nfua/eventviewer/",
            "/.config/nfua/actioncenter/home-assistant.json",
            "/.config/nfua/taskbar/calendars.json",
        ] {
            assert!(ex.iter().any(|x| x == p), "missing exclude {p}");
        }
    }
}
