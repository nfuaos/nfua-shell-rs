//! Core data models and injectable execution context (`Ctx`) mirroring `nfua_cleanup/base.py`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::guard::{self, Fence, Refused};

pub const APP: &str = "nfua-cleanup";
pub const NAME: &str = "Disk Cleanup";
pub const VERSION: &str = "0.1.0";
pub const DAY: f64 = 86400.0;
pub const SAMPLE: usize = 200;

/// Injectable command runner `(exit_code, stdout, stderr)`.
pub type CmdRunner = Arc<dyn Fn(&[String], u64) -> (i32, String, String) + Send + Sync>;

/// Injectable context for scanning & cleaning (everything mockable for sandbox tests).
#[derive(Clone)]
pub struct Ctx {
    pub uid: u32,
    pub home: Option<String>,
    pub root: String,
    pub proc: String,
    pub fixed_now: Option<f64>,
    pub env: HashMap<String, String>,
    pub protect: Vec<String>,
    pub runner: CmdRunner,
}

impl Ctx {
    pub fn for_user() -> Self {
        let env_map: HashMap<String, String> = env::vars().collect();
        let uid = unsafe { libc::getuid() };
        let home = env_map
            .get("HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .or_else(passwd_home_dir);
        let root = env_map
            .get("NFUA_CLEANUP_ROOT")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "/".to_string());
        let proc = env_map
            .get("NFUA_CLEANUP_PROC")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "/proc".to_string());

        let home = home.map(|h| guard::normpath(&h));
        let mut protect = Vec::new();
        if let Some(ref h) = home {
            protect.push(format!("{h}/.config"));
        }
        Self {
            uid,
            home,
            root: guard::normpath(&root),
            proc,
            fixed_now: None,
            env: env_map,
            protect,
            runner: Arc::new(default_run),
        }
    }

    pub fn now(&self) -> f64 {
        if let Some(t) = self.fixed_now {
            return t;
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }

    /// Map a system path under `self.root` (`"/"` for real, stand-in tree for tests).
    pub fn at(&self, path: &str) -> String {
        if self.root == "/" {
            path.to_string()
        } else {
            let trimmed = path.trim_start_matches('/');
            if trimmed.is_empty() {
                self.root.clone()
            } else {
                format!("{}/{trimmed}", self.root)
            }
        }
    }

    /// Resolve XDG base directory strictly under `self.home` (untrusted or overlapping paths fall back to default).
    pub fn xdg(&self, var: &str, default_rel: &str) -> String {
        let home = self.home.as_deref().unwrap_or("/tmp");
        if let Some(v) = self.env.get(var) {
            if !v.is_empty() && guard::normal(v) && guard::inside(v, home) && v != home {
                if matches!(var, "XDG_CACHE_HOME" | "XDG_STATE_HOME") {
                    let dot_config = format!("{home}/.config");
                    let dot_share = format!("{home}/.local/share");
                    let overlaps = guard::inside(v, &dot_config)
                        || guard::inside(&dot_config, v)
                        || guard::inside(v, &dot_share)
                        || guard::inside(&dot_share, v);
                    if overlaps {
                        return format!("{home}/{default_rel}");
                    }
                }
                return v.clone();
            }
        }
        format!("{home}/{default_rel}")
    }

    pub fn cache_home(&self) -> String {
        self.xdg("XDG_CACHE_HOME", ".cache")
    }

    pub fn data_home(&self) -> String {
        self.xdg("XDG_DATA_HOME", ".local/share")
    }

    pub fn state_home(&self) -> String {
        self.xdg("XDG_STATE_HOME", ".local/state")
    }

    pub fn config_home(&self) -> String {
        self.xdg("XDG_CONFIG_HOME", ".config")
    }

    pub fn run(&self, argv: &[&str], timeout_secs: u64) -> (i32, String, String) {
        let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        (self.runner)(&owned, timeout_secs)
    }

    pub fn run_owned(&self, argv: &[String], timeout_secs: u64) -> (i32, String, String) {
        (self.runner)(argv, timeout_secs)
    }

    pub fn fence(&self, roots: &[String], system: bool) -> Result<Fence, Refused> {
        if !system && self.home.is_none() {
            return Err(Refused("home folder is unknown".to_string()));
        }
        let mut protect = self.protect.clone();
        if !system {
            if let Some(ref home) = self.home {
                let cfg = format!("{home}/.config");
                if !protect.iter().any(|p| p == &cfg) {
                    protect.push(cfg);
                }
            }
        }
        Fence::new_with_proc(
            roots,
            if system { None } else { self.home.as_deref() },
            &protect,
            &self.root,
            Some(&self.proc),
        )
    }

    pub fn pid_alive(&self, pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        Path::new(&self.proc).join(pid.to_string()).is_dir()
    }
}

fn passwd_home_dir() -> Option<String> {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*pw).pw_dir)
            .to_str()
            .ok()
            .map(ToString::to_string)
    }
}

/// Default command runner (`no shell`, `LC_ALL=C`, `DEBIAN_FRONTEND=noninteractive`, `stdin=/dev/null`).
pub fn default_run(argv: &[String], timeout_secs: u64) -> (i32, String, String) {
    if argv.is_empty() {
        return (127, String::new(), "empty command".to_string());
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("DEBIAN_FRONTEND", "noninteractive");

    match run_captured(&mut cmd, timeout_secs) {
        Ok(Captured::Done(rc, stdout, stderr)) => (rc, stdout, stderr),
        Ok(Captured::TimedOut) => (
            124,
            String::new(),
            format!("{}: no answer in {} s", argv[0], timeout_secs),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            (127, String::new(), format!("{}: not installed", argv[0]))
        }
        Err(e) => (1, String::new(), format!("{}: {e}", argv[0])),
    }
}

/// Outcome of [`run_captured`].
#[derive(Debug)]
pub enum Captured {
    /// Child exited: `(exit_code, stdout, stderr)` (lossy UTF-8; signal death = 1).
    Done(i32, String, String),
    /// Child exceeded the timeout; it was killed and reaped.
    TimedOut,
}

/// Spawn `cmd` with piped stdout/stderr and wait up to `timeout_secs`.
///
/// Both pipes are drained on their own threads while the child runs, so a
/// child writing more than the pipe buffer (64 KiB) can never block forever
/// (the old "poll `try_wait`, read after exit" loop deadlocked until the
/// timeout on large `dpkg-query` / `snap list` / restore-point listings).
/// The child is always reaped, also on timeout.
pub fn run_captured(cmd: &mut Command, timeout_secs: u64) -> std::io::Result<Captured> {
    use std::io::Read;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_t = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_t = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));

    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut nap = Duration::from_millis(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => {
                std::thread::sleep(nap);
                // Back off to 200 ms: long jobs (hours-long deletes) don't spin.
                nap = (nap * 2).min(Duration::from_millis(200));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    };
    // A grandchild may keep the pipe open after a timeout; only join readers
    // when the child itself exited normally.
    let Some(status) = status else {
        return Ok(Captured::TimedOut);
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    Ok(Captured::Done(
        status.code().unwrap_or(1),
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveInfo {
    pub mount: String,
    pub path: String,
    pub fstype: String,
    pub source: String,
    pub label: String,
    pub name: String,
    #[serde(skip_serializing)]
    pub dev: u64,
    pub size: u64,
    pub free: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryMeta {
    pub id: String,
    pub name: String,
    pub description: String,
    pub system: bool,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelRow {
    pub version: String,
    pub packages: Vec<String>,
    pub size: u64,
    pub running: bool,
    pub newest: bool,
    pub fallback: bool,
    pub blocked: bool,
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub size: u64,
    pub files: u64,
    pub items: Vec<String>,
    pub available: bool,
    pub reason: String,
    pub view: Option<String>,
    pub options: Value,
    pub extra: Map<String, Value>,
    pub estimate: bool,
}

impl Default for ScanResult {
    fn default() -> Self {
        Self {
            size: 0,
            files: 0,
            items: Vec::new(),
            available: true,
            reason: String::new(),
            view: None,
            options: json!({}),
            extra: Map::new(),
            estimate: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryReport {
    pub id: String,
    pub name: String,
    pub description: String,
    pub system: bool,
    pub default: bool,
    pub size: u64,
    pub files: u64,
    pub available: bool,
    pub reason: String,
    pub view: Option<String>,
    pub items: Vec<String>,
    pub options: Value,
    pub estimate: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CategoryReport {
    pub fn from_meta_scan(meta: CategoryMeta, scan: ScanResult) -> Self {
        let items: Vec<String> = scan.items.into_iter().take(SAMPLE).collect();
        Self {
            id: meta.id,
            name: meta.name,
            description: meta.description,
            system: meta.system,
            default: meta.default,
            size: scan.size,
            files: scan.files,
            available: scan.available,
            reason: scan.reason,
            view: scan.view,
            items,
            options: scan.options,
            estimate: scan.estimate,
            extra: scan.extra,
        }
    }

    pub fn offered_kernels_size(&self) -> u64 {
        self.extra
            .get("offered")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    pub fn kernels(&self) -> Vec<KernelRow> {
        self.options
            .get("kernels")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    pub fn journal_sizes(&self) -> Vec<String> {
        self.options
            .get("sizes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn journal_ages(&self) -> Vec<String> {
        self.options
            .get("ages")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn journal_estimate(&self, size_key: &str) -> Option<u64> {
        self.options
            .get("estimates")
            .and_then(|e| e.get(size_key))
            .and_then(Value::as_u64)
    }

    pub fn view_exists(&self) -> bool {
        self.view
            .as_deref()
            .map(|p| Path::new(p).is_dir())
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub app: String,
    pub drive: Option<DriveInfo>,
    pub drives: Vec<DriveInfo>,
    pub system: bool,
    pub categories: Vec<CategoryReport>,
    pub total_default: u64,
    pub total: u64,
    pub seconds: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CleanedResult {
    pub id: String,
    pub freed: u64,
    pub files: u64,
    pub problems: Vec<String>,
    pub skipped: Vec<String>,
    pub detail: String,
}

impl CleanedResult {
    pub fn capped(mut self) -> Self {
        self.problems.truncate(50);
        self.skipped.truncate(50);
        self
    }
}

/// Helper to read `uname -r` release string (or `$NFUA_CLEANUP_UNAME` in sandbox tests).
pub fn kernel_uname_release(ctx: &Ctx) -> String {
    if ctx.root != "/" {
        if let Some(v) = ctx.env.get("NFUA_CLEANUP_UNAME").filter(|s| !s.is_empty()) {
            return v.clone();
        }
    }
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            let cstr = std::ffi::CStr::from_ptr(uts.release.as_ptr());
            return cstr.to_string_lossy().into_owned();
        }
    }
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string()
}
