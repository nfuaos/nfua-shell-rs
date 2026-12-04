//! Unified repository facade over plain folders (`FolderRepo`) and encrypted restic
//! repositories (`ResticRepo`) mirroring `nfua_backup.repo`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::conditions::which;
use crate::drives;
use crate::engine::{self, CancelHandle, SnapshotEntry};
use crate::fmt_util::{format_stamp, now_unix, parse_iso_timestamp};
use crate::keyring;
use crate::restore;
use crate::runner;
use crate::safety;
use crate::settings::{self, BackupSettings, FOLDER};

pub const MISSING_RESTIC: &str =
    "restic is not installed. Install the restic package to use encrypted backups.";
const HOME_TAG: &str = "nfua-home:";
const TAG: &str = "nfua";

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

    pub fn prune_plan(&self) -> Vec<String> {
        let mut fake = engine::snapshots(&self.sdir);
        fake.push(SnapshotEntry {
            name: format_stamp(None),
            path: PathBuf::new(),
            time: Some(now_unix()),
            manifest: Map::new(),
        });
        engine::prune_plan(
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
        let Ok(mut f) = fs::File::open(root.join(rel)) else {
            return Ok(Vec::new());
        };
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
    pw: Option<String>,
    cancel_state: Arc<Mutex<ResticCancelState>>,
    ls_cache: HashMap<String, HashMap<String, Vec<ChildEntry>>>,
}

impl ResticRepo {
    pub const CANCEL_GRACE: Duration = Duration::from_secs(30);
    pub const KILL_GRACE: Duration = Duration::from_secs(30);

    pub fn new(s: BackupSettings, target: PathBuf) -> Self {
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

    pub fn password(&mut self) -> Result<String, RepoError> {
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

    fn build_cmd(&mut self, args: &[&str]) -> Result<Command, RepoError> {
        let bin = restic_bin().ok_or_else(|| RepoError::Failed(MISSING_RESTIC.to_string()))?;
        let pw = self.password()?;
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env("RESTIC_PASSWORD", pw)
            .env("RESTIC_REPOSITORY", &self.repo_path)
            .env("RESTIC_CACHE_DIR", settings::cache_dir().join("restic"))
            .env("RESTIC_PROGRESS_FPS", "2")
            .env("LC_ALL", "C")
            .env_remove("RESTIC_PASSWORD_FILE")
            .env_remove("RESTIC_PASSWORD_COMMAND");
        Ok(cmd)
    }

    fn run_cmd(&mut self, args: &[&str], check: bool) -> Result<std::process::Output, RepoError> {
        let mut cmd = self.build_cmd(args)?;
        let out = cmd
            .output()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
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
        self.pw = Some(password.to_string());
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
        self.pw = Some(password.to_string());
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

    pub fn versions(&mut self) -> Result<Vec<VersionRow>, RepoError> {
        if !self.exists_repo() {
            return Ok(Vec::new());
        }
        let host = engine::set_name();
        let out = self.run_cmd(
            &["snapshots", "--json", "--no-lock", "--tag", TAG, "--host", &host],
            true,
        )?;
        let raw = String::from_utf8_lossy(&out.stdout);
        let arr: Vec<Value> = serde_json::from_str(if raw.trim().is_empty() { "[]" } else { &raw })
            .unwrap_or_default();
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
                .find_map(|x| x.strip_prefix(HOME_TAG).map(PathBuf::from))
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
                status: if warn > 0 {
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

    pub fn prune_plan(&mut self) -> Result<Vec<String>, RepoError> {
        if !self.exists_repo() {
            return Ok(Vec::new());
        }
        let host = engine::set_name();
        let keep = self.keep_args();
        let mut args: Vec<&str> = vec![
            "forget",
            "--dry-run",
            "--json",
            "--no-lock",
            "--tag",
            TAG,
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
        let mut res = Vec::new();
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

    pub fn prune(&mut self) -> Result<Vec<String>, RepoError> {
        let before: HashMap<String, String> = self
            .versions()?
            .into_iter()
            .map(|v| (v.id, v.name))
            .collect();
        safety::check_write(&self.repo_path).map_err(RepoError::Failed)?;
        let host = engine::set_name();
        let keep = self.keep_args();
        let mut args: Vec<&str> = vec![
            "forget",
            "--prune",
            "--tag",
            TAG,
            "--host",
            &host,
            "--group-by",
            "host",
        ];
        for k in &keep {
            args.push(k);
        }
        let _ = self.run_cmd(&args, false);
        let after: std::collections::HashSet<String> =
            self.versions()?.into_iter().map(|v| v.id).collect();
        Ok(before
            .into_iter()
            .filter(|(id, _)| !after.contains(id))
            .map(|(_, name)| name)
            .collect())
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
        let _ = fs::write(&exf, format!("{}\n", ex.join("\n")));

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
        argv.push(b.to_string_lossy().to_string());
        argv.push("backup".into());
        argv.push("--json".into());
        argv.push("--host".into());
        argv.push(engine::set_name());
        argv.push("--tag".into());
        argv.push(TAG.into());
        argv.push("--tag".into());
        argv.push(format!("{HOME_TAG}{home_str}"));
        argv.push("--exclude-file".into());
        argv.push(exf.to_string_lossy().to_string());
        argv.push("--exclude-caches".into());
        argv.extend(abs_src);

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("RESTIC_PASSWORD", pw)
            .env("RESTIC_REPOSITORY", &self.repo_path)
            .env("RESTIC_CACHE_DIR", cache.join("restic"))
            .env("RESTIC_PROGRESS_FPS", "2")
            .env("LC_ALL", "C")
            .env_remove("RESTIC_PASSWORD_FILE")
            .env_remove("RESTIC_PASSWORD_COMMAND");
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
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
        let status = child
            .wait()
            .map_err(|e| RepoError::Failed(e.to_string()))?;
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
        if !errors.is_empty() {
            let wtag = format!("nfua-warnings:{}", errors.len());
            let _ = self.run_cmd(&["tag", "--add", &wtag, &sid], false);
        }
        let pruned = self.prune().unwrap_or_default();
        let t = summary
            .get("backup_start")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp)
            .unwrap_or_else(now_unix);
        let mut out = Map::new();
        out.insert("name".into(), json!(format_stamp(Some(t))));
        out.insert("id".into(), json!(sid));
        out.insert(
            "status".into(),
            json!(if errors.is_empty() { "ok" } else { "warnings" }),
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
        let mut cmd = self.build_cmd(&["dump", "--no-lock", &v.id, &abs])?;
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| RepoError::Failed(format!("restic could not be started: {e}")))?;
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
        let home_str = v
            .home
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| settings::home().to_string_lossy().to_string());
        let base = settings::cache_dir().join(format!(
            "staging-{}-{}",
            format_stamp(None),
            std::process::id()
        ));
        safety::check_write(&base).map_err(RepoError::Failed)?;
        let stage = base.join("stage");
        let view = base.join("view");
        fs::create_dir_all(&stage).map_err(|e| RepoError::Failed(e.to_string()))?;
        fs::create_dir_all(&view).map_err(|e| RepoError::Failed(e.to_string()))?;

        let mut args_owned: Vec<String> = vec![
            "restore".into(),
            "--no-lock".into(),
            v.id.clone(),
            "--target".into(),
            stage.to_string_lossy().to_string(),
        ];
        for it in items {
            let clean = restore::check_item(it).map_err(RepoError::Failed)?;
            args_owned.push("--include".into());
            args_owned.push(escape_restic_pattern(&to_abs(&clean, &home_str)));
        }
        let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
        if let Err(e) = self.run_cmd(&arg_refs, true) {
            let _ = engine::rmtree(&base);
            return Err(e);
        }
        let h_stage = stage.join(home_str.trim_start_matches('/'));
        if h_stage.is_dir() {
            let _ = fs::rename(&h_stage, view.join("home"));
        }
        let _ = fs::rename(&stage, view.join("root"));
        Ok(OpenedView {
            view_path: view,
            cleanup_dir: Some(base),
        })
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
}
