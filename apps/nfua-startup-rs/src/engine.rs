//! NFUA Startup backend engine: inventory, disk state, saved choices, atomic writes + backups,
//! process matching, systemd unit queries, live start/stop/restart, login check, and start costs.

use crate::catalog::{self, Catalog, CatalogItem, ItemKind, RenameTable};
use crate::inifile::{self, DE};
use crate::sysunits::{self, AutomationConfig};
use nfua_common_rs::config as libconfig;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const APP_ID: &str = "startup";
pub const OLD_NAME: &str = "autorunstuner";
pub const SESSION_CONFIG_DIR: &str = "/etc/xdg/xdg-nfua";

const INTERPRETERS: &[&str] = &["python3", "python", "bash", "sh", "dash"];
const PROGRAM_DIRS: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
    "/usr/games",
];
const PROPS: &str = "Id,LoadState,ActiveState,SubState,Result,UnitFileState,CPUUsageNSec,\
    MemoryCurrent,ExecMainStartTimestampMonotonic,ExecMainExitTimestampMonotonic,\
    ExecMainStatus,MainPID,NextElapseUSecRealtime,LastTriggerUSec";

// ---------------------------------------------------------------------------
// Time formatting helpers (pure libc localtime_r, zero chrono dep)
// ---------------------------------------------------------------------------

pub fn now_stamp() -> String {
    format_localtime("%Y%m%d-%H%M%S")
}

pub fn now_iso() -> String {
    format_localtime("%Y-%m-%d %H:%M:%S")
}

fn format_localtime(fmt: &str) -> String {
    // SAFETY: standard POSIX `time` + `localtime_r` + `strftime`.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let cfmt = std::ffi::CString::new(fmt).unwrap_or_default();
        let mut buf = [0u8; 64];
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), cfmt.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

pub fn real_home_dir() -> Option<PathBuf> {
    // SAFETY: `getuid` + `getpwuid` read static passwd entry.
    unsafe {
        let uid = libc::getuid();
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        Some(PathBuf::from(s))
    }
}

fn canonical_or_raw(p: &Path) -> PathBuf {
    resolve_no_follow_missing(p)
}

fn resolve_no_follow_missing(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let mut suffix = Vec::new();
    let mut cur = p;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(mut base) = fs::canonicalize(parent) {
            for s in suffix.into_iter().rev() {
                base.push(s);
            }
            return base;
        }
        cur = parent;
    }
    p.to_path_buf()
}

fn is_forbidden_fake_bin(fb: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(fb) else {
        return true;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return true;
    }
    let canon = resolve_no_follow_missing(fb);
    if canon == Path::new("/") {
        return true;
    }
    const SYSTEM_BINS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/snap"];
    SYSTEM_BINS.iter().any(|&sys| canon.starts_with(Path::new(sys)))
}

fn is_outside_real_home(p: &Path, real_home: &Path) -> bool {
    let resolved = resolve_no_follow_missing(p);
    resolved != Path::new("/") && !resolved.starts_with(real_home) && !real_home.starts_with(&resolved)
}

// ---------------------------------------------------------------------------
// Ask-first rule
// ---------------------------------------------------------------------------

pub fn asks_first(it: &CatalogItem, on: bool, live: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if !on && (it.essential || it.confirm.is_some()) {
        if let Some(ref c) = it.confirm {
            if !c.is_empty() {
                lines.push(c.clone());
            } else {
                lines.push(format!("{} is marked essential.", it.name));
            }
        } else {
            lines.push(format!("{} is marked essential.", it.name));
        }
    }
    if !on {
        if let Some(ref w) = it.warn {
            if !w.is_empty() {
                lines.push(w.clone());
            }
        }
    }
    if on {
        if let Some(ref w) = it.warn_on {
            if !w.is_empty() {
                lines.push(w.clone());
            }
        }
    }
    if live {
        let mut s = "Applies now (starts or stops it)".to_string();
        if !on && it.closes_windows {
            s.push_str(" and closes its open windows.");
        } else {
            s.push('.');
        }
        lines.push(s);
    }
    lines
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
    pub sysroot: PathBuf,
    pub projects: PathBuf,
    pub autostart: PathBuf,
    pub config_dirs: Vec<PathBuf>,
    pub fake_bin: Option<PathBuf>,
    pub desktops: Vec<String>,
    pub desktop: String,
    pub app_config: PathBuf,
    pub config_file: PathBuf,
    pub app_data: PathBuf,
    pub stash: PathBuf,
    pub backups: PathBuf,
    pub originals: PathBuf,
    pub costs_file: PathBuf,
    pub renames: RenameTable,
}

impl Paths {
    pub fn from_env() -> Self {
        let home = env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(real_home_dir)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let config = env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let data = env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"));
        let cache = env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"));
        let sysroot = env::var_os("NFUA_STARTUP_SYSROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));

        let projects = env::var_os("NFUA_STARTUP_PROJECTS")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("NFUA_APPS_DIR").filter(|v| !v.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| {
                // `nfua-shell` marks a folder that holds the app folders: `~/.local/share/nfua`
                // also exists on packaged systems, but there it has only per-app user data.
                [data.join("nfua"), PathBuf::from("/usr/share/nfua")]
                    .into_iter()
                    .find(|d| d.join("nfua-shell").is_dir())
                    .unwrap_or_else(|| PathBuf::from("/usr/lib/nfua"))
            });

        let autostart = config.join("autostart");
        let raw_dirs = env::var("XDG_CONFIG_DIRS").unwrap_or_else(|_| "/etc/xdg".into());
        let mut dirs: Vec<PathBuf> = raw_dirs
            .split(':')
            .filter(|d| d.starts_with('/'))
            .map(normalize_path_lexical)
            .collect();
        let sess_dir = PathBuf::from(SESSION_CONFIG_DIR);
        if !dirs.iter().any(|d| d == &sess_dir) {
            dirs.insert(0, sess_dir);
        }
        let mut config_dirs = Vec::new();
        for d in dirs {
            if !config_dirs.iter().any(|x| x == &d) {
                config_dirs.push(d);
            }
        }

        let fake_bin = env::var_os("NFUA_STARTUP_FAKE_BIN")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let desktops: Vec<String> = env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_uppercase()
            .split(':')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let desktop = desktops.first().cloned().unwrap_or_default();
        let renames = catalog::load_rename_table(&projects);

        let mut p = Self {
            home,
            config,
            data,
            cache,
            sysroot,
            projects,
            autostart,
            config_dirs,
            fake_bin,
            desktops,
            desktop,
            app_config: PathBuf::new(),
            config_file: PathBuf::new(),
            app_data: PathBuf::new(),
            stash: PathBuf::new(),
            backups: PathBuf::new(),
            originals: PathBuf::new(),
            costs_file: PathBuf::new(),
            renames,
        };
        p.settle(false);
        p
    }

    pub fn settle(&mut self, migrate: bool) {
        let pick = |base: &Path| -> PathBuf {
            let new_dir = base.join("nfua").join(APP_ID);
            let old_dir = base.join(OLD_NAME);
            if migrate && !new_dir.exists() && old_dir.is_dir() {
                let _ = copy_dir_recursive(&old_dir, &new_dir);
            }
            if new_dir.exists() || !old_dir.is_dir() {
                new_dir
            } else {
                old_dir
            }
        };
        self.app_config = pick(&self.config);
        self.config_file = self.app_config.join("config.json");
        self.app_data = pick(&self.data);
        self.stash = self.app_data.join("stash");
        self.backups = self.app_data.join("backups");
        self.originals = self.app_data.join("originals");
        self.costs_file = pick(&self.cache).join("costs.json");
    }

    pub fn sys(&self, path: &str) -> PathBuf {
        self.sysroot.join(path.trim_start_matches('/'))
    }

    pub fn expand(&self, s: &str) -> String {
        let mut out = s.to_string();
        if out.contains("{projects}/") {
            out = self.expand_projects_placeholders(&out);
        }
        if out.contains("{home}/.local/bin/") {
            out = self.expand_bin_placeholders(&out);
        }
        out.replace("{config}", &self.config.to_string_lossy())
            .replace("{projects}", &self.projects.to_string_lossy())
            .replace("{home}", &self.home.to_string_lossy())
    }

    fn expand_projects_placeholders(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(pos) = rest.find("{projects}/") {
            out.push_str(&rest[..pos]);
            let after = &rest[pos + "{projects}/".len()..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
                .unwrap_or(after.len());
            let token = &after[..end];
            let mut parts = token.splitn(3, '/');
            let folder_raw = parts.next().unwrap_or("");
            let file_raw = parts.next();
            let tail = parts.next();

            let folder = self.app_folder(folder_raw);
            out.push_str("{projects}/");
            out.push_str(&folder);
            if let Some(f) = file_raw {
                let mut chosen = f.to_string();
                for v in catalog::name_variants(f, &self.renames) {
                    if self.projects.join(&folder).join(&v).exists() {
                        chosen = v;
                        break;
                    }
                }
                out.push('/');
                out.push_str(&chosen);
            }
            if let Some(t) = tail {
                out.push('/');
                out.push_str(t);
            }
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    }

    fn expand_bin_placeholders(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        let needle = "{home}/.local/bin/";
        while let Some(pos) = rest.find(needle) {
            out.push_str(&rest[..pos]);
            let after = &rest[pos + needle.len()..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '/' | '"' | '\''))
                .unwrap_or(after.len());
            let name = &after[..end];
            out.push_str(needle);
            out.push_str(&self.bin_name(name));
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    }

    pub fn bin_name(&self, name: &str) -> String {
        let dir = self.home.join(".local").join("bin");
        for v in catalog::name_variants(name, &self.renames) {
            if dir.join(&v).symlink_metadata().is_ok() {
                return v;
            }
        }
        name.to_string()
    }

    pub fn app_folder(&self, name: &str) -> String {
        for v in catalog::name_variants(name, &self.renames) {
            if self.projects.join(&v).is_dir() {
                return v;
            }
        }
        name.to_string()
    }

    pub fn argv0_variants(&self, a0: &str) -> Vec<String> {
        let parts: Vec<&str> = a0.split('/').collect();
        let opts: Vec<Vec<String>> = parts
            .iter()
            .map(|p| {
                if p.is_empty() {
                    vec![String::new()]
                } else {
                    catalog::name_variants(p, &self.renames)
                }
            })
            .collect();
        let mut acc: Vec<Vec<String>> = vec![Vec::new()];
        for opt in &opts {
            let mut next = Vec::new();
            for prefix in &acc {
                for choice in opt {
                    let mut row = prefix.clone();
                    row.push(choice.clone());
                    next.push(row);
                }
            }
            acc = next;
        }
        let mut out = Vec::new();
        for combo in acc {
            let s = combo.join("/");
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    pub fn autostart_file(&self, path: &str) -> (String, Vec<String>) {
        let p = Path::new(path);
        let dir = p.parent().unwrap_or_else(|| Path::new(""));
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let names = catalog::name_variants(fname, &self.renames);
        for v in &names {
            let cand = dir.join(v);
            if cand.symlink_metadata().is_ok() {
                return (cand.to_string_lossy().into_owned(), names);
            }
        }
        let first = names.first().map(String::as_str).unwrap_or(fname);
        (dir.join(first).to_string_lossy().into_owned(), names)
    }

    pub fn system_autostart(&self, names: &[String]) -> Option<String> {
        for dir in &self.config_dirs {
            for n in names {
                let rel = dir.join("autostart").join(n);
                let full = self.sys(&rel.to_string_lossy());
                if full.is_file() {
                    return Some(full.to_string_lossy().into_owned());
                }
            }
        }
        None
    }

    pub fn packaged_command(&self, path: &str) -> Option<(String, String)> {
        let p = Path::new(path);
        let dir = p.parent()?;
        let fname = p.file_name()?.to_str()?;
        let local_bin = self.home.join(".local").join("bin");
        if canonical_or_raw(dir) != canonical_or_raw(&local_bin) || p.symlink_metadata().is_ok() {
            return None;
        }
        let mut names = catalog::name_variants(fname, &self.renames);
        let extras: Vec<String> = names
            .iter()
            .filter(|v| !v.starts_with("nfua-"))
            .map(|v| format!("nfua-{v}"))
            .collect();
        names.extend(extras);
        for v in names {
            let cmd = format!("/usr/bin/{v}");
            let real = self.sys(&cmd);
            if !real.is_file() {
                continue;
            }
            let text = fs::read_to_string(&real).unwrap_or_default();
            if let Some(target) = parse_py_wrapper(&text) {
                return Some((cmd, target));
            }
            return Some((cmd.clone(), cmd));
        }
        None
    }
}

fn parse_py_wrapper(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()? != "#!/bin/sh" {
        return None;
    }
    let second = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let rest = second.strip_prefix("exec /usr/bin/python3 ")?;
    let target = rest.strip_suffix(" \"$@\"")?;
    if target.starts_with('/') && !target.contains(char::is_whitespace) {
        Some(target.to_string())
    } else {
        None
    }
}

fn normalize_path_lexical(s: &str) -> PathBuf {
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop();
        } else {
            parts.push(seg);
        }
    }
    PathBuf::from(format!("/{}", parts.join("/")))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_p = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_p)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), dst_p)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// External command runner (strips automation markers, enforces sandbox)
// ---------------------------------------------------------------------------

pub struct Runner {
    fake_bin: Option<PathBuf>,
    probe_only: bool,
    auto_cfg: AutomationConfig,
}

impl Runner {
    pub fn new(paths: &Paths, readonly: bool, auto_cfg: AutomationConfig) -> Result<Self, String> {
        let real_h = real_home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let real_canon = resolve_no_follow_missing(&real_h);
        let sandboxed = is_outside_real_home(&paths.home, &real_canon);
        let has_sandbox_env = env::var("NFUA_STARTUP_SANDBOX")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let valid_fake_bin = paths.fake_bin.as_deref().is_some_and(|fb| !is_forbidden_fake_bin(fb));
        let paths_isolated = Engine::sandbox_paths_isolated(paths);
        let mut probe_only = false;

        if (sandboxed || has_sandbox_env) && !(valid_fake_bin && has_sandbox_env && paths_isolated) {
            if readonly && sandboxed && paths.fake_bin.is_none() && !has_sandbox_env {
                probe_only = true;
            } else {
                return Err(
                    "sandbox needs valid NFUA_STARTUP_FAKE_BIN, NFUA_STARTUP_SANDBOX, and isolated paths outside real HOME (tests only)"
                        .into(),
                );
            }
        }
        Ok(Self {
            fake_bin: paths.fake_bin.clone(),
            probe_only,
            auto_cfg,
        })
    }

    pub fn clean_env(&self) -> Vec<(String, String)> {
        env::vars()
            .filter(|(k, _)| !sysunits::is_marker_key(k, &self.auto_cfg))
            .collect()
    }

    fn resolve(&self, prog: &str) -> Result<PathBuf, String> {
        if let Some(ref fb) = self.fake_bin {
            let base = Path::new(prog)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(prog);
            let cand = fb.join(base);
            if cand
                .metadata()
                .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
                .unwrap_or(false)
            {
                return Ok(cand);
            }
            return Err(format!(
                "test sandbox: no fake {base} in NFUA_STARTUP_FAKE_BIN"
            ));
        }
        if matches!(prog, "python3" | "python") {
            return Ok(PathBuf::from("/usr/bin/python3"));
        }
        Ok(PathBuf::from(prog))
    }

    pub fn run(&self, argv: &[String]) -> (i32, String, String) {
        if argv.is_empty() {
            return (-1, String::new(), "empty command".into());
        }
        if self.probe_only {
            let ok_probe = argv[0] == "systemctl"
                && argv.iter().skip(1).take(2).any(|a| a == "show");
            if !ok_probe {
                return (
                    -1,
                    String::new(),
                    format!(
                        "read-only probe on a throwaway HOME: refusing {}",
                        argv.iter().take(3).cloned().collect::<Vec<_>>().join(" ")
                    ),
                );
            }
        }
        let prog = match self.resolve(&argv[0]) {
            Ok(p) => p,
            Err(e) => return (-1, String::new(), e),
        };
        let mut cmd = Command::new(prog);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(self.clean_env())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: `setsid` in pre_exec isolates child session like Python `start_new_session=True`.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(child) => wait_with_timeout(child, RUN_TIMEOUT),
            Err(e) => (-1, String::new(), e.to_string()),
        }
    }
}

/// Same limit as the original's `run(timeout=15)`: a stuck `systemctl` or quit command must
/// never freeze the window or the CLI.
const RUN_TIMEOUT: Duration = Duration::from_secs(15);

/// Collect a child's output, killing its whole session (it is a `setsid` leader, so its
/// process group id is its own pid) once `limit` passes. The child is always reaped.
fn wait_with_timeout(mut child: std::process::Child, limit: Duration) -> (i32, String, String) {
    use std::io::Read;
    use std::sync::mpsc;
    fn drain<R: Read + Send + 'static>(r: Option<R>) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        if let Some(mut r) = r {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = r.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        rx
    }
    let out_rx = drain(child.stdout.take());
    let err_rx = drain(child.stderr.take());
    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                let pid = child.id() as libc::pid_t;
                if pid > 0 {
                    // SAFETY: signals only our own child's process group (pgid == its pid).
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                break child.wait().ok();
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(_) => break child.wait().ok(),
        }
    };
    // A daemon the command forked may keep the pipes open and EOF would never come: give the
    // readers only a short grace after the command itself has ended.
    let grace = Instant::now() + Duration::from_millis(1000);
    let take = |rx: &mpsc::Receiver<Vec<u8>>| -> String {
        let left = grace.saturating_duration_since(Instant::now());
        rx.recv_timeout(left)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let out = take(&out_rx);
    let err = take(&err_rx);
    if timed_out {
        return (-1, out, "timed out".into());
    }
    (status.and_then(|s| s.code()).unwrap_or(-1), out, err)
}

// ---------------------------------------------------------------------------
// Process inspection (/proc)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub rss: Option<u64>,
    pub pss: Option<u64>,
    pub mem_source: &'static str,
    pub cpu: f64,
    pub age: Option<f64>,
}

pub fn norm_argv(argv: &[String]) -> Vec<String> {
    let mut slice = argv;
    if slice.len() > 1 {
        let base = Path::new(&slice[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&slice[0]);
        let is_py3 = base
            .strip_prefix("python3.")
            .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false);
        if INTERPRETERS.contains(&base) || is_py3 {
            slice = &slice[1..];
            while let Some(first) = slice.first() {
                if matches!(first.as_str(), "-u" | "-I" | "-s" | "-E" | "-B" | "-S") {
                    slice = &slice[1..];
                } else {
                    break;
                }
            }
        }
    }
    slice.to_vec()
}

pub fn same_cmd(exec_argv: &[String], proc_argv: &[String], prefix: bool) -> bool {
    let a = norm_argv(exec_argv);
    let b = norm_argv(proc_argv);
    if a.is_empty() || (if prefix { b.len() < a.len() } else { a.len() != b.len() }) {
        return false;
    }
    let tail_match = if prefix {
        b[1..a.len()] == a[1..]
    } else {
        b[1..] == a[1..]
    };
    if !tail_match {
        return false;
    }
    if a[0].contains('/') {
        a[0] == b[0] || canonical_or_raw(Path::new(&a[0])) == canonical_or_raw(Path::new(&b[0]))
    } else {
        Path::new(&b[0])
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s == a[0])
            .unwrap_or(false)
    }
}

pub fn list_processes() -> Vec<(u32, Vec<String>)> {
    // SAFETY: `getuid` and `getpid` are always safe.
    let uid = unsafe { libc::getuid() };
    let me = unsafe { libc::getpid() as u32 };
    let tag_bytes = env::var("NFUA_STARTUP_SANDBOX")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|t| format!("NFUA_STARTUP_SANDBOX={t}").into_bytes());

    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return out;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(ns) = name.to_str() else {
            continue;
        };
        if !ns.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = ns.parse::<u32>() else {
            continue;
        };
        if pid == me {
            continue;
        }
        let base = ent.path();
        let Ok(meta) = fs::metadata(&base) else {
            continue;
        };
        if meta.uid() != uid {
            continue;
        }
        let Ok(raw) = fs::read(base.join("cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        if let Some(ref tb) = tag_bytes {
            let Ok(env_raw) = fs::read(base.join("environ")) else {
                continue;
            };
            if !env_raw.split(|&b| b == 0).any(|entry| entry == tb.as_slice()) {
                continue;
            }
        }
        let trimmed = raw
            .iter()
            .rposition(|&b| b != 0)
            .map(|idx| &raw[..=idx])
            .unwrap_or(&[]);
        if trimmed.is_empty() {
            continue;
        }
        let argv: Vec<String> = trimmed
            .split(|&b| b == 0)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        out.push((pid, argv));
    }
    out
}

fn read_mem_kb(path: &Path, prefixes: &[&str]) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        for &p in prefixes {
            if let Some(rest) = line.strip_prefix(p) {
                if let Some(num) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    out.insert(p.to_string(), num);
                }
                break;
            }
        }
    }
    out
}

pub fn proc_info(pid: u32) -> ProcInfo {
    let base = PathBuf::from(format!("/proc/{pid}"));
    let rollup = read_mem_kb(&base.join("smaps_rollup"), &["Pss:", "Rss:"]);
    let status_mem = read_mem_kb(&base.join("status"), &["VmRSS:"]);
    let mut rss_kb = status_mem
        .get("VmRSS:")
        .copied()
        .or_else(|| rollup.get("Rss:").copied());
    if rss_kb.is_none() {
        if let Ok(statm) = fs::read_to_string(base.join("statm")) {
            let parts: Vec<&str> = statm.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(pages) = parts[1].parse::<u64>() {
                    // SAFETY: `sysconf(_SC_PAGESIZE)` is safe.
                    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
                    rss_kb = Some((pages * ps) / 1024);
                }
            }
        }
    }
    let rss = rss_kb.map(|kb| kb * 1024);
    let (pss, mem_source) = if let Some(&pkb) = rollup.get("Pss:") {
        (Some(pkb * 1024), "PSS")
    } else if let Some(r) = rss {
        (Some(r), "RSS")
    } else {
        (None, "PSS")
    };

    let mut cpu = 0.0f64;
    let mut age = None;
    if let Ok(stat_txt) = fs::read_to_string(base.join("stat")) {
        if let Some((_, after)) = stat_txt.rsplit_once(')') {
            let fields: Vec<&str> = after.split_whitespace().collect();
            if fields.len() > 19 {
                // SAFETY: `sysconf(_SC_CLK_TCK)` is safe.
                let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
                let utime: f64 = fields[11].parse().unwrap_or(0.0);
                let stime: f64 = fields[12].parse().unwrap_or(0.0);
                let start: f64 = fields[19].parse().unwrap_or(0.0);
                cpu = (utime + stime) / tck;
                if let Ok(up_txt) = fs::read_to_string("/proc/uptime") {
                    if let Some(up) = up_txt
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        age = Some((up - start / tck).max(0.0));
                    }
                }
            }
        }
    }

    ProcInfo {
        pid,
        rss,
        pss,
        mem_source,
        cpu,
        age,
    }
}

pub fn systemd_escape(s: &str) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii() && (ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_'))
            || (ch == '.' && i > 0)
        {
            out.push(ch);
        } else if ch == '/' {
            out.push('-');
        } else {
            let mut buf = [0u8; 4];
            for b in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("\\x{b:02x}"));
            }
        }
    }
    out
}

pub fn autostart_unit(path: &str) -> String {
    let fname = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    let stem = fname.strip_suffix(".desktop").unwrap_or(fname);
    format!("app-{}@autostart.service", systemd_escape(stem))
}

// ---------------------------------------------------------------------------
// Item status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct CostEntry {
    pub cpu_ms: Option<u64>,
    pub mem: Option<u64>,
    pub run_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ItemStatus {
    pub installed: bool,
    pub on_disk: bool,
    pub pids: Vec<ProcInfo>,
    pub desktop: String,
    pub only: Option<String>,
    pub unit_loaded: bool,
    pub active: Option<String>,
    pub sub: Option<String>,
    pub result: Option<String>,
    pub exit: Option<String>,
    pub next: Option<String>,
    pub last: Option<String>,
    pub run_ms: Option<f64>,
    pub cost: Option<CostEntry>,
    pub cost_time: Option<String>,
}

impl ItemStatus {
    pub fn total_pss(&self) -> u64 {
        self.pids
            .iter()
            .map(|p| p.pss.or(p.rss).unwrap_or(0))
            .sum()
    }
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

pub struct Engine {
    pub p: Paths,
    pub run: Runner,
    pub readonly: bool,
    pub interactive: bool,
    pub catalog: Catalog,
    pub items: Vec<CatalogItem>,
    pub gone: Vec<CatalogItem>,
    pub cfg: Value,
    units: HashMap<(String, String), HashMap<String, String>>,
    stamp: Option<String>,
    auto_cfg: AutomationConfig,
}

impl Engine {
    pub fn new(readonly: bool) -> Result<Self, String> {
        let mut p = Paths::from_env();
        let auto_cfg = sysunits::load_automation_config(Some(&p.projects));
        let run = Runner::new(&p, readonly, sysunits::load_automation_config(Some(&p.projects)))?;

        let init_ro = readonly || Self::agent_readonly_guard_parts(&p, &auto_cfg).is_some();
        if !init_ro {
            p.settle(true);
        }

        let empty_cat = Catalog {
            items: Vec::new(),
            ignored_files: HashSet::new(),
            user_file: p.app_config.join(catalog::USER_FILE),
            user_ids: Vec::new(),
            errors: Vec::new(),
        };
        let mut eng = Self {
            p,
            run,
            readonly,
            interactive: false,
            catalog: empty_cat,
            items: Vec::new(),
            gone: Vec::new(),
            cfg: json!({}),
            units: HashMap::new(),
            stamp: None,
            auto_cfg,
        };
        if !init_ro {
            eng.clean_stale_temps();
        }
        eng.build_items();
        eng.load_config(init_ro);
        Ok(eng)
    }

    fn sandbox_paths_isolated(p: &Paths) -> bool {
        let Some(real_h) = real_home_dir() else {
            return false;
        };
        let real_canon = resolve_no_follow_missing(&real_h);
        if real_canon == Path::new("/") {
            return false;
        }
        let user_sd = p.config.join("systemd").join("user");
        let checked = [
            p.home.as_path(),
            p.config.as_path(),
            p.data.as_path(),
            p.cache.as_path(),
            p.autostart.as_path(),
            p.app_config.as_path(),
            p.config_file.as_path(),
            p.app_data.as_path(),
            p.stash.as_path(),
            p.backups.as_path(),
            p.originals.as_path(),
            p.costs_file.as_path(),
            user_sd.as_path(),
        ];
        checked.iter().all(|path| is_outside_real_home(path, &real_canon))
    }

    fn in_test_sandbox_parts(p: &Paths) -> bool {
        let has_sb = env::var("NFUA_STARTUP_SANDBOX")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        has_sb
            && p.fake_bin.as_deref().is_some_and(|fb| !is_forbidden_fake_bin(fb))
            && Self::sandbox_paths_isolated(p)
    }

    fn agent_readonly_guard_parts(p: &Paths, auto_cfg: &AutomationConfig) -> Option<String> {
        if Self::in_test_sandbox_parts(p) {
            return None;
        }
        if sysunits::agent_in_tree(None, Path::new("/proc"), auto_cfg) {
            return Some(format!(
                "refused: read-only in an {} (use a test sandbox)",
                auto_cfg.label
            ));
        }
        None
    }

    pub fn agent_readonly_guard(&self) -> Option<String> {
        Self::agent_readonly_guard_parts(&self.p, &self.auto_cfg)
    }

    pub fn in_test_sandbox(&self) -> bool {
        Self::in_test_sandbox_parts(&self.p)
    }

    fn clean_stale_temps(&self) {
        let dirs = [
            self.p.autostart.clone(),
            self.p.config.clone(),
            self.p.app_config.clone(),
            self.p.config.join("systemd").join("user"),
            self.p
                .costs_file
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        ];
        for dir in &dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for ent in entries.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                let pid_str = if name.starts_with('.') {
                    name.rsplit_once(".art-").map(|(_, p)| p)
                } else {
                    name.rsplit_once(".json.tmp").map(|(_, p)| p)
                };
                if let Some(ps) = pid_str {
                    if !ps.is_empty()
                        && ps.chars().all(|c| c.is_ascii_digit())
                        && !Path::new(&format!("/proc/{ps}")).exists()
                    {
                        let _ = fs::remove_file(ent.path());
                    }
                }
            }
        }
    }

    // ---- inventory

    fn program_exists(&self, prog: &str) -> bool {
        if prog.contains('/') {
            return self.p.sys(prog).exists();
        }
        PROGRAM_DIRS
            .iter()
            .any(|d| self.p.sys(&format!("{d}/{prog}")).exists())
    }

    pub fn system_entry(&self, it: &CatalogItem) -> PathBuf {
        let fname = it
            .file
            .as_deref()
            .and_then(|f| Path::new(f).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
        self.p.sys(&format!("etc/xdg/autostart/{fname}"))
    }

    pub fn stash_path(&self, it: &CatalogItem) -> PathBuf {
        let fname = it
            .file
            .as_deref()
            .and_then(|f| Path::new(f).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
        self.p.stash.join(fname)
    }

    fn program_present(&self, it: &CatalogItem) -> bool {
        if it.kind == ItemKind::XdgGen {
            let script_ok = it.script.as_deref().map(|s| Path::new(s).exists()).unwrap_or(false);
            let file_ok = it.file.as_deref().map(|f| Path::new(f).exists()).unwrap_or(false);
            return script_ok || file_ok || self.stash_path(it).exists();
        }
        if it.kind != ItemKind::KeptOff {
            return true;
        }
        let Ok(text) = fs::read_to_string(self.system_entry(it)) else {
            return false;
        };
        let progs = inifile::entry_programs(&text);
        if progs.is_empty() {
            return true;
        }
        progs.iter().any(|p| self.program_exists(p))
    }

    fn build_items(&mut self) {
        self.gone.clear();
        self.items.clear();
        let mut known: HashSet<String> = HashSet::new();
        self.catalog = catalog::load(&self.p.app_config);

        let raw_items = self.catalog.items.clone();
        let mut built: Vec<CatalogItem> = Vec::new();
        for mut it in raw_items {
            it.file = it.file.map(|s| self.p.expand(&s));
            it.script = it.script.map(|s| self.p.expand(&s));
            it.template = it.template.map(|s| self.p.expand(&s));
            it.desc = self.p.expand(&it.desc);
            it.off_means = self.p.expand(&it.off_means);
            it.confirm = it.confirm.map(|s| self.p.expand(&s));
            it.warn = it.warn.map(|s| self.p.expand(&s));
            it.warn_on = it.warn_on.map(|s| self.p.expand(&s));
            it.quit = it.quit.into_iter().map(|a| self.p.expand(&a)).collect();
            self.apply_packaged_paths(&mut it);

            if let Some(pk) = it.packaged.take() {
                if let Some(pk_file) = pk.file {
                    let expanded_file = self.p.expand(&pk_file);
                    let fname = Path::new(&expanded_file)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    if self.p.system_autostart(&[fname]).is_some() {
                        it.unit = None;
                        it.unit_names.clear();
                        if let Some(k) = pk.kind {
                            it.kind = k;
                        }
                        it.file = Some(expanded_file);
                        if let Some(sc) = pk.script {
                            it.script = Some(self.p.expand(&sc));
                        }
                        if let Some(pu) = pk.proof_unit {
                            it.proof_unit = Some(self.p.expand(&pu));
                        }
                        if let Some(su) = pk.stop_units {
                            it.stop_units = su.into_iter().map(|x| self.p.expand(&x)).collect();
                        }
                    }
                }
            }

            if let Some(ref f) = it.file.clone() {
                if Path::new(f).parent() == Some(self.p.autostart.as_path()) {
                    let (resolved, names) = self.p.autostart_file(f);
                    for n in &names {
                        known.insert(n.clone());
                    }
                    let mut final_file = resolved;
                    if it.kind == ItemKind::Xdg
                        && !names.iter().any(|n| self.p.autostart.join(n).symlink_metadata().is_ok())
                    {
                        if let Some(sys_f) = self.p.system_autostart(&names) {
                            if let Some(base) = Path::new(&sys_f).file_name().and_then(|s| s.to_str()) {
                                final_file = self.p.autostart.join(base).to_string_lossy().into_owned();
                            }
                        }
                    }
                    if it.kind == ItemKind::Xdg {
                        if let Some(base) = Path::new(&final_file).file_name().and_then(|s| s.to_str()) {
                            it.sys_file = self.p.system_autostart(&[base.to_string()]);
                        }
                    }
                    it.file = Some(final_file);
                }
                if it.user && !self.user_item_file_allowed(&it) {
                    self.catalog.errors.push(format!(
                        "{}: file path escapes allowed autostart/user-systemd scope",
                        it.id
                    ));
                    continue;
                }
                if let Some(base) = it
                    .file
                    .as_deref()
                    .and_then(|fp| Path::new(fp).file_name())
                    .and_then(|s| s.to_str())
                {
                    known.insert(base.to_string());
                }
            } else if it.user && !self.user_item_file_allowed(&it) {
                self.catalog.errors.push(format!(
                    "{}: file path missing or outside allowed scope",
                    it.id
                ));
                continue;
            }

            if it.kind == ItemKind::UserUnit {
                if let Some(ref u) = it.unit {
                    it.unit_names = catalog::name_variants(u, &self.p.renames);
                }
            }

            if it.optional && !self.installed(&it) {
                continue;
            }
            if !self.program_present(&it) {
                self.gone.push(it);
                continue;
            }
            built.push(it);
        }

        // Unknown user autostart entries -> "Other"
        if let Ok(entries) = fs::read_dir(&self.p.autostart) {
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            let sess_prefix = format!("{}/", self.p.sys(SESSION_CONFIG_DIR).to_string_lossy());
            for n in names {
                if !n.ends_with(".desktop")
                    || known.contains(&n)
                    || self.catalog.ignored_files.contains(&n)
                {
                    continue;
                }
                let path = self.p.autostart.join(&n);
                let text = fs::read_to_string(&path).unwrap_or_default();
                let sys_file = self.p.system_autostart(std::slice::from_ref(&n));
                let has_exec_line = inifile::get(&text, DE, "Exec")
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                let is_bare_kept_off = !has_exec_line
                    && inifile::is_hidden(&text)
                    && sys_file
                        .as_deref()
                        .map(|sf| !sf.starts_with(&sess_prefix))
                        .unwrap_or(true);
                let has_exec = has_exec_line || (sys_file.is_some() && !is_bare_kept_off);
                let stem = n.strip_suffix(".desktop").unwrap_or(&n);
                let disp_name = inifile::get(&text, DE, "Name")
                    .unwrap_or_else(|| stem.to_string())
                    .replace(" (disabled)", "");
                let desc = inifile::get(&text, DE, "Comment")
                    .filter(|s| !s.is_empty())
                    .or_else(|| inifile::get(&text, DE, "Exec").filter(|s| !s.is_empty()))
                    .unwrap_or_else(|| n.clone());

                let mut it = CatalogItem {
                    id: format!("other:{stem}"),
                    group: "Other".into(),
                    kind: if has_exec { ItemKind::Xdg } else { ItemKind::KeptOff },
                    file: Some(path.to_string_lossy().into_owned()),
                    sys_file: if is_bare_kept_off { None } else { sys_file },
                    unit: None,
                    unit_names: Vec::new(),
                    unit_auto: None,
                    proof_unit: None,
                    name: disp_name,
                    owner: "not in the catalog".into(),
                    desc,
                    script: None,
                    template: None,
                    quit: Vec::new(),
                    match_exact: Vec::new(),
                    match_args: None,
                    match_alt: Vec::new(),
                    match_prefix: Vec::new(),
                    stop_units: Vec::new(),
                    off_means: "It is no longer started when you sign in.".into(),
                    confirm: None,
                    warn: None,
                    warn_on: None,
                    essential: false,
                    optional: false,
                    oneshot: false,
                    scheduled: false,
                    closes_windows: false,
                    user: false,
                    packaged: None,
                };
                if it.kind == ItemKind::Xdg {
                    it.unit_auto = it.file.as_deref().map(autostart_unit);
                }
                built.push(it);
                known.insert(n);
            }
        }

        // Uncatalogued packaged session entries -> "Other"
        let pkg_dir = self.p.sys(&format!("{SESSION_CONFIG_DIR}/autostart"));
        if let Ok(entries) = fs::read_dir(&pkg_dir) {
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for n in names {
                if !n.ends_with(".desktop")
                    || known.contains(&n)
                    || self.catalog.ignored_files.contains(&n)
                {
                    continue;
                }
                let Some(sys_file) = self.p.system_autostart(std::slice::from_ref(&n)) else {
                    continue;
                };
                let text = fs::read_to_string(&sys_file).unwrap_or_default();
                let exec_val = inifile::get(&text, DE, "Exec").unwrap_or_default();
                if exec_val.trim().is_empty() {
                    continue;
                }
                let stem = n.strip_suffix(".desktop").unwrap_or(&n);
                let disp_name = inifile::get(&text, DE, "Name").unwrap_or_else(|| stem.to_string());
                let desc = inifile::get(&text, DE, "Comment")
                    .filter(|s| !s.is_empty())
                    .unwrap_or(exec_val);
                let user_path = self.p.autostart.join(&n).to_string_lossy().into_owned();
                let ua = autostart_unit(&user_path);
                built.push(CatalogItem {
                    id: format!("other:{stem}"),
                    group: "Other".into(),
                    kind: ItemKind::Xdg,
                    file: Some(user_path),
                    sys_file: Some(sys_file),
                    unit: None,
                    unit_names: Vec::new(),
                    unit_auto: Some(ua),
                    proof_unit: None,
                    name: disp_name,
                    owner: "package (not in the catalog)".into(),
                    desc,
                    script: None,
                    template: None,
                    quit: Vec::new(),
                    match_exact: Vec::new(),
                    match_args: None,
                    match_alt: Vec::new(),
                    match_prefix: Vec::new(),
                    stop_units: Vec::new(),
                    off_means: "It is no longer started when you sign in.".into(),
                    confirm: None,
                    warn: None,
                    warn_on: None,
                    essential: false,
                    optional: false,
                    oneshot: false,
                    scheduled: false,
                    closes_windows: false,
                    user: false,
                    packaged: None,
                });
            }
        }

        for it in &mut built {
            if matches!(it.kind, ItemKind::Xdg | ItemKind::XdgGen) && it.unit_auto.is_none() {
                it.unit_auto = it.file.as_deref().map(autostart_unit);
            }
        }

        self.items = built;
    }

    fn apply_packaged_paths(&self, it: &mut CatalogItem) {
        if let Some(ref sc) = it.script {
            if let Some((_, target)) = self.p.packaged_command(sc) {
                it.script = Some(target);
            }
        }
        if let Some(first) = it.quit.first() {
            if let Some((cmd, _)) = self.p.packaged_command(first) {
                it.quit[0] = cmd;
            }
        }
    }

    pub fn entry_text(&self, it: &CatalogItem) -> Option<String> {
        if let Some(ref f) = it.file {
            if let Ok(t) = fs::read_to_string(f) {
                return Some(t);
            }
        }
        if let Some(ref sf) = it.sys_file {
            if let Ok(t) = fs::read_to_string(sf) {
                return Some(t);
            }
        }
        None
    }

    pub fn item(&self, iid: &str) -> Result<&CatalogItem, String> {
        for v in catalog::name_variants(iid, &self.p.renames) {
            if let Some(it) = self.items.iter().find(|it| it.id == v) {
                return Ok(it);
            }
        }
        if let Some(it) = self.gone.iter().find(|it| it.id == iid) {
            return Err(format!(
                "{} is not installed (its program was removed); nothing to switch",
                it.name
            ));
        }
        Err(format!("unknown item id '{iid}'"))
    }

    pub fn name_of(&self, iid: &str) -> String {
        self.items
            .iter()
            .chain(self.gone.iter())
            .find(|it| it.id == iid)
            .map(|it| it.name.clone())
            .unwrap_or_else(|| iid.to_string())
    }

    pub fn exec_argv(&self, it: &CatalogItem) -> Vec<String> {
        if !matches!(it.kind, ItemKind::Xdg | ItemKind::XdgGen) {
            return Vec::new();
        }
        let text = self.entry_text(it).or_else(|| {
            if it.kind == ItemKind::XdgGen {
                fs::read_to_string(self.stash_path(it))
                    .ok()
                    .or_else(|| it.template.as_deref().map(|t| self.p.expand(t)))
            } else {
                None
            }
        });
        text.as_deref().map(inifile::parse_exec).unwrap_or_default()
    }

    pub fn runs_here(&self, it: &CatalogItem) -> (bool, Option<String>) {
        if self.p.desktops.is_empty()
            || !matches!(it.kind, ItemKind::Xdg | ItemKind::XdgGen | ItemKind::KeptOff)
        {
            return (true, None);
        }
        let text = if it.kind == ItemKind::KeptOff {
            fs::read_to_string(self.system_entry(it))
                .ok()
                .or_else(|| it.file.as_deref().and_then(|f| fs::read_to_string(f).ok()))
                .or_else(|| fs::read_to_string(self.stash_path(it)).ok())
        } else {
            self.entry_text(it).or_else(|| {
                if it.kind == ItemKind::XdgGen {
                    fs::read_to_string(self.stash_path(it))
                        .ok()
                        .or_else(|| it.template.clone())
                } else {
                    None
                }
            })
        };
        inifile::show_in(text.as_deref().unwrap_or(""), &self.p.desktops)
    }

    pub fn installed(&mut self, it: &CatalogItem) -> bool {
        match it.kind {
            ItemKind::Xdg => {
                it.file.as_deref().map(|f| Path::new(f).exists()).unwrap_or(false)
                    || it.sys_file.as_deref().map(|f| Path::new(f).exists()).unwrap_or(false)
            }
            ItemKind::XdgGen => {
                it.script.as_deref().map(|s| Path::new(s).exists()).unwrap_or(false)
                    || it.file.as_deref().map(|f| Path::new(f).exists()).unwrap_or(false)
            }
            ItemKind::KeptOff => {
                it.file.as_deref().map(|f| Path::new(f).exists()).unwrap_or(false)
                    || self.stash_path(it).exists()
                    || self.system_entry(it).exists()
            }
            ItemKind::DropIn => {
                it.file
                    .as_deref()
                    .map(|f| Path::new(f).exists() || Path::new(&format!("{f}.disabled")).exists())
                    .unwrap_or(false)
            }
            ItemKind::UserUnit | ItemKind::SystemUnit => {
                let props = self.unit_props(it, false);
                !matches!(props.get("LoadState").map(String::as_str), None | Some("not-found"))
            }
        }
    }

    pub fn enabled_on_disk(&mut self, it: &CatalogItem) -> bool {
        match it.kind {
            ItemKind::Xdg | ItemKind::XdgGen => self
                .entry_text(it)
                .map(|t| !inifile::is_hidden(&t))
                .unwrap_or(false),
            ItemKind::KeptOff => it
                .file
                .as_deref()
                .map(|f| !Path::new(f).exists())
                .unwrap_or(true),
            ItemKind::DropIn => it
                .file
                .as_deref()
                .map(|f| Path::new(f).exists())
                .unwrap_or(false),
            ItemKind::UserUnit | ItemKind::SystemUnit => {
                let props = self.unit_props(it, false);
                matches!(
                    props.get("UnitFileState").map(String::as_str),
                    Some("enabled" | "enabled-runtime" | "static" | "linked")
                )
            }
        }
    }

    // ---- systemd queries

    pub fn clear_units_cache(&mut self) {
        self.units.clear();
    }

    pub fn refresh_units(&mut self) {
        let mut user: Vec<String> = Vec::new();
        let mut system: Vec<String> = Vec::new();
        for it in &self.items {
            match it.kind {
                ItemKind::UserUnit => {
                    if !it.unit_names.is_empty() {
                        user.extend(it.unit_names.iter().cloned());
                    } else if let Some(ref u) = it.unit {
                        user.push(u.clone());
                    }
                }
                ItemKind::SystemUnit => {
                    if let Some(ref u) = it.unit {
                        system.push(u.clone());
                    }
                }
                _ => {}
            }
            if let Some(ref ua) = it.unit_auto {
                user.push(ua.clone());
            }
            if let Some(ref pu) = it.proof_unit {
                user.push(pu.clone());
            }
            for su in &it.stop_units {
                if !user.contains(su) {
                    user.push(su.clone());
                }
            }
        }

        self.units.clear();
        let scopes = [("--user", user), ("--system", system)];
        for (scope, list) in scopes {
            if list.is_empty() {
                continue;
            }
            let mut argv = vec![
                "systemctl".to_string(),
                scope.to_string(),
                "show".to_string(),
                "-p".to_string(),
                PROPS.to_string(),
                "--".to_string(),
            ];
            argv.extend(list.iter().cloned());
            let (rc, out, _) = self.run.run(&argv);
            if rc != 0 && out.is_empty() {
                continue;
            }
            for block in out.split("\n\n") {
                let mut kv = HashMap::new();
                for line in block.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        kv.insert(k.to_string(), v.to_string());
                    }
                }
                if let Some(id) = kv.get("Id").cloned() {
                    self.units.insert((scope.to_string(), id), kv);
                }
            }
            for u in list {
                self.units.entry((scope.to_string(), u)).or_default();
            }
        }

        // Resolve renamed user unit to whichever name systemd has loaded
        for it in &mut self.items {
            if !it.unit_names.is_empty() {
                if let Some(hit) = it.unit_names.iter().find(|n| {
                    self.units
                        .get(&("--user".to_string(), (*n).clone()))
                        .and_then(|m| m.get("LoadState"))
                        .map(|s| s == "loaded")
                        .unwrap_or(false)
                }) {
                    it.unit = Some(hit.clone());
                }
            }
        }
    }

    pub fn unit_props(&mut self, it: &CatalogItem, auto: bool) -> HashMap<String, String> {
        if self.units.is_empty() {
            self.refresh_units();
        }
        if auto {
            return it
                .unit_auto
                .as_ref()
                .and_then(|u| self.units.get(&("--user".to_string(), u.clone())))
                .cloned()
                .unwrap_or_default();
        }
        let scope = if it.kind == ItemKind::SystemUnit {
            "--system"
        } else {
            "--user"
        };
        it.unit
            .as_ref()
            .and_then(|u| self.units.get(&(scope.to_string(), u.clone())))
            .cloned()
            .unwrap_or_default()
    }

    // ---- status & process matching

    pub fn match_argv(&self, it: &CatalogItem) -> Vec<String> {
        if !it.match_prefix.is_empty() {
            return it.match_prefix.clone();
        }
        if !it.match_exact.is_empty() {
            return it.match_exact.clone();
        }
        if let (Some(ref sc), Some(ref args)) = (&it.script, &it.match_args) {
            let mut v = vec![sc.clone()];
            v.extend(args.iter().cloned());
            return v;
        }
        self.exec_argv(it)
    }

    pub fn matching_pids(&self, it: &CatalogItem, procs: &[(u32, Vec<String>)], loose: bool) -> Vec<u32> {
        let prefix = !it.match_prefix.is_empty();
        let ex = norm_argv(&self.match_argv(it));
        let mut exs: Vec<Vec<String>> = Vec::new();
        if !ex.is_empty() {
            for v in self.p.argv0_variants(&ex[0]) {
                let mut row = vec![v];
                row.extend(ex[1..].iter().cloned());
                exs.push(row);
            }
        }
        for alt in &it.match_alt {
            let alt_n = norm_argv(alt);
            if !alt_n.is_empty() {
                for v in self.p.argv0_variants(&alt_n[0]) {
                    let mut row = vec![v];
                    row.extend(alt_n[1..].iter().cloned());
                    exs.push(row);
                }
            }
        }
        let scripts = it
            .script
            .as_deref()
            .map(|sc| self.p.argv0_variants(sc))
            .unwrap_or_default();

        let mut pids = Vec::new();
        for (pid, argv) in procs {
            if exs.iter().any(|e| same_cmd(e, argv, prefix)) {
                pids.push(*pid);
            } else if loose && !scripts.is_empty() && it.match_args.is_none() {
                let n = norm_argv(argv);
                if !n.is_empty() && !n.iter().any(|a| a == "--quit") {
                    let n0 = &n[0];
                    let n0_real = canonical_or_raw(Path::new(n0));
                    if scripts
                        .iter()
                        .any(|sc| sc == n0 || canonical_or_raw(Path::new(sc)) == n0_real)
                    {
                        pids.push(*pid);
                    }
                }
            }
        }
        pids
    }

    pub fn status(&mut self) -> BTreeMap<String, ItemStatus> {
        let procs = list_processes();
        let (cost_time, costs) = self.load_costs();
        if self.units.is_empty() {
            self.refresh_units();
        }
        let items_clone = self.items.clone();
        let mut out = BTreeMap::new();
        for it in &items_clone {
            let installed = self.installed(it);
            let on_disk = self.enabled_on_disk(it);
            let (here, only) = self.runs_here(it);
            let mut pids: Vec<ProcInfo> = self
                .matching_pids(it, &procs, true)
                .into_iter()
                .map(proc_info)
                .collect();

            let unit = if let Some(ref pu) = it.proof_unit {
                self.units
                    .get(&("--user".to_string(), pu.clone()))
                    .cloned()
                    .unwrap_or_default()
            } else if it.unit_auto.is_some() {
                self.unit_props(it, true)
            } else {
                self.unit_props(it, false)
            };

            let mut u_loaded = !matches!(
                unit.get("LoadState").map(String::as_str),
                None | Some("") | Some("not-found")
            );
            let mut active = unit.get("ActiveState").cloned();
            let mut sub = unit.get("SubState").cloned();
            let result = unit.get("Result").cloned();
            let exit = unit.get("ExecMainStatus").cloned();
            let next = if it.scheduled {
                unit.get("NextElapseUSecRealtime")
                    .filter(|s| !s.is_empty())
                    .cloned()
            } else {
                None
            };
            let last = if it.scheduled {
                unit.get("LastTriggerUSec").filter(|s| !s.is_empty()).cloned()
            } else {
                None
            };
            let run_ms = match (
                unit.get("ExecMainStartTimestampMonotonic")
                    .and_then(|s| s.parse::<u64>().ok()),
                unit.get("ExecMainExitTimestampMonotonic")
                    .and_then(|s| s.parse::<u64>().ok()),
            ) {
                (Some(a), Some(b)) if a > 0 && b >= a => Some((b - a) as f64 / 1000.0),
                _ => None,
            };

            if pids.is_empty() && it.kind == ItemKind::UserUnit {
                if let Some(mp) = unit
                    .get("MainPID")
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&p| p > 0)
                {
                    pids.push(proc_info(mp));
                }
            }

            if pids.is_empty() && !it.stop_units.is_empty() {
                for su in &it.stop_units {
                    if let Some(su_props) = self.units.get(&("--user".to_string(), su.clone())) {
                        let is_active = su_props.get("ActiveState").map(|s| s == "active").unwrap_or(false);
                        let mpid = su_props
                            .get("MainPID")
                            .and_then(|s| s.parse::<u32>().ok())
                            .unwrap_or(0);
                        if is_active && mpid > 0 {
                            pids.push(proc_info(mpid));
                            if !u_loaded {
                                u_loaded = !matches!(
                                    su_props.get("LoadState").map(String::as_str),
                                    None | Some("") | Some("not-found")
                                );
                                active = su_props.get("ActiveState").cloned();
                                sub = su_props.get("SubState").cloned();
                            }
                            break;
                        }
                    }
                }
            }

            let cost = costs.get(&it.id).cloned();
            let c_time = if cost.is_some() {
                cost_time.clone()
            } else {
                None
            };

            out.insert(
                it.id.clone(),
                ItemStatus {
                    installed,
                    on_disk,
                    pids,
                    desktop: self.p.desktop.clone(),
                    only: if here { None } else { only },
                    unit_loaded: u_loaded,
                    active,
                    sub,
                    result,
                    exit,
                    next,
                    last,
                    run_ms,
                    cost,
                    cost_time: c_time,
                },
            );
        }
        out
    }

    // ---- config & locking

    fn load_config(&mut self, init_ro: bool) {
        let mut cfg = match fs::read_to_string(&self.p.config_file)
            .ok()
            .and_then(|txt| serde_json::from_str::<Value>(&txt).ok())
            .filter(|v| v.is_object())
        {
            Some(v) => v,
            None => {
                if self.p.config_file.exists() && !init_ro {
                    let damaged = PathBuf::from(format!(
                        "{}.damaged-{}",
                        self.p.config_file.display(),
                        now_stamp()
                    ));
                    let _ = fs::rename(&self.p.config_file, damaged);
                }
                json!({})
            }
        };

        let obj = cfg.as_object_mut().unwrap();
        obj.entry("version").or_insert_with(|| json!(1));
        if !obj.get("choices").map(|v| v.is_object()).unwrap_or(false) {
            obj.insert("choices".into(), json!({}));
        }
        if !obj.get("defaults").map(|v| v.is_object()).unwrap_or(false) {
            obj.insert("defaults".into(), json!({}));
        }
        if !obj.get("events").map(|v| v.is_array()).unwrap_or(false) {
            obj.insert("events".into(), json!([]));
        }

        let mut changed = false;
        let items_clone = self.items.clone();
        for it in &items_clone {
            for old in catalog::name_variants(&it.id, &self.p.renames) {
                if old == it.id {
                    continue;
                }
                for key in ["choices", "defaults"] {
                    if let Some(map) = cfg.get_mut(key).and_then(|v| v.as_object_mut()) {
                        if let Some(val) = map.remove(&old) {
                            map.entry(it.id.clone()).or_insert(val);
                            changed = true;
                        }
                    }
                }
            }
        }

        for it in &items_clone {
            let has_def = cfg
                .get("defaults")
                .and_then(|v| v.as_object())
                .map(|m| m.contains_key(&it.id))
                .unwrap_or(false);
            if !has_def && self.installed(it) {
                let on = self.enabled_on_disk(it);
                if let Some(m) = cfg.get_mut("defaults").and_then(|v| v.as_object_mut()) {
                    m.insert(it.id.clone(), json!(on));
                    changed = true;
                }
            }
        }

        self.cfg = cfg;
        if changed && !init_ro {
            let _ = self.save_config();
        }
    }

    pub fn save_config(&self) -> Result<(), String> {
        if let Some(why) = self.agent_readonly_guard() {
            return Err(why);
        }
        if self.readonly {
            return Err("read-only engine".into());
        }
        fs::create_dir_all(&self.p.app_config).map_err(|e| e.to_string())?;
        let obj = self
            .cfg
            .as_object()
            .ok_or_else(|| "config root is not an object".to_string())?;
        libconfig::atomic_write_json(&self.p.config_file, obj).map_err(|e| e.to_string())
    }

    pub fn note(&mut self, text: &str) {
        let ev = json!({ "time": now_iso(), "text": text });
        if let Some(arr) = self.cfg.get_mut("events").and_then(|v| v.as_array_mut()) {
            arr.push(ev);
            if arr.len() > 80 {
                let drop_n = arr.len() - 80;
                arr.drain(0..drop_n);
            }
        }
    }

    pub fn with_lock<T, F: FnOnce(&mut Self) -> Result<T, String>>(&mut self, f: F) -> Result<T, String> {
        fs::create_dir_all(&self.p.app_config).map_err(|e| e.to_string())?;
        let lock_path = self.p.app_config.join(".lock");
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| e.to_string())?;
        // SAFETY: `flock` on valid open file descriptor.
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        }
        if let Ok(txt) = fs::read_to_string(&self.p.config_file) {
            if let Ok(fresh) = serde_json::from_str::<Value>(&txt) {
                if let Some(fobj) = fresh.as_object() {
                    if let Some(cobj) = self.cfg.as_object_mut() {
                        for k in [
                            "choices",
                            "events",
                            "last_check",
                            "seen_check",
                            "profile",
                            "profile_backups",
                            "profile_target",
                        ] {
                            if let Some(v) = fobj.get(k) {
                                cobj.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                }
            }
        }
        let res = f(self);
        // SAFETY: `flock` unlock before close.
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        res
    }

    // ---- file mutations & backups

    fn backup(&mut self, path: &Path) {
        if path.symlink_metadata().is_err() {
            return;
        }
        if self.stamp.is_none() {
            self.stamp = Some(now_stamp());
        }
        let stamp = self.stamp.clone().unwrap();
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir().unwrap_or_default().join(path)
        };
        let rel = abs.to_string_lossy().trim_start_matches('/').to_string();
        let roots = [(self.p.backups.join(&stamp), false), (self.p.originals.clone(), true)];
        for (root, _once) in roots {
            let dst = root.join(&rel);
            if dst.symlink_metadata().is_ok() {
                continue;
            }
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(path, &dst);
        }
    }

    fn atomic_write_text(&mut self, path: &Path, text: &str, do_backup: bool) -> Result<(), String> {
        if do_backup {
            self.backup(path);
        }
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mode = fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o7777);
        let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
        let tmp = dir.join(format!(".{base}.art-{}", std::process::id()));
        {
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        if let Some(m) = mode {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(m));
        }
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    fn move_file(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        self.backup(src);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if dst.symlink_metadata().is_ok() {
            self.backup(dst);
            let replaced = PathBuf::from(format!("{}.replaced-{}", dst.display(), now_stamp()));
            fs::rename(dst, replaced).map_err(|e| e.to_string())?;
        }
        if fs::rename(src, dst).is_err() {
            fs::copy(src, dst).map_err(|e| e.to_string())?;
            fs::remove_file(src).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn user_item_file_allowed(&self, it: &CatalogItem) -> bool {
        if !it.user {
            return true;
        }
        let Some(ref f) = it.file else {
            return matches!(it.kind, ItemKind::UserUnit | ItemKind::SystemUnit);
        };
        let p = Path::new(f);
        if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return false;
        }
        match it.kind {
            ItemKind::Xdg | ItemKind::XdgGen | ItemKind::KeptOff => {
                let Some(parent) = p.parent() else {
                    return false;
                };
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    return false;
                };
                fname.ends_with(".desktop")
                    && resolve_no_follow_missing(parent) == resolve_no_follow_missing(&self.p.autostart)
            }
            ItemKind::DropIn => {
                let Some(parent) = p.parent() else {
                    return false;
                };
                let Some(grand) = parent.parent() else {
                    return false;
                };
                let Some(dname) = parent.file_name().and_then(|s| s.to_str()) else {
                    return false;
                };
                let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                    return false;
                };
                let user_sd = self.p.config.join("systemd").join("user");
                !fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink())
                    && dname.ends_with(".d")
                    && fname.ends_with(".conf")
                    && resolve_no_follow_missing(grand) == resolve_no_follow_missing(&user_sd)
            }
            ItemKind::UserUnit | ItemKind::SystemUnit => false,
        }
    }

    pub fn set_disk(&mut self, it: &CatalogItem, on: bool) -> Result<bool, String> {
        if let Some(why) = self.agent_readonly_guard() {
            return Err(why);
        }
        if self.readonly {
            return Err("read-only engine".into());
        }
        if !self.user_item_file_allowed(it) {
            return Err("refused: user catalog item path escapes allowed directory".into());
        }
        if self.enabled_on_disk(it) == on {
            return Ok(false);
        }
        match it.kind {
            ItemKind::Xdg => {
                let f = it.file.as_deref().ok_or("missing file")?;
                let mut text = self
                    .entry_text(it)
                    .ok_or_else(|| format!("{} is missing", Path::new(f).file_name().and_then(|s| s.to_str()).unwrap_or(f)))?;
                if on {
                    text = inifile::set_key(&text, DE, "Hidden", None);
                    if inifile::get(&text, DE, "X-GNOME-Autostart-enabled")
                        .map(|v| v.trim().eq_ignore_ascii_case("false"))
                        .unwrap_or(false)
                    {
                        text = inifile::set_key(&text, DE, "X-GNOME-Autostart-enabled", Some("true"));
                    }
                } else {
                    text = inifile::set_key(&text, DE, "Hidden", Some("true"));
                }
                let base = it
                    .sys_file
                    .as_deref()
                    .and_then(|sf| fs::read_to_string(sf).ok());
                let fp = Path::new(f);
                if let Some(ref b) = base {
                    let no_exec = inifile::get(&text, DE, "Exec")
                        .map(|s| s.trim().is_empty())
                        .unwrap_or(true);
                    if on && (text == inifile::with_newline(b) || no_exec) {
                        if fp.symlink_metadata().is_ok() {
                            self.backup(fp);
                            fs::remove_file(fp).map_err(|e| e.to_string())?;
                        }
                        return Ok(true);
                    }
                }
                self.atomic_write_text(fp, &text, true)?;
            }
            ItemKind::XdgGen => {
                let f = PathBuf::from(it.file.as_deref().ok_or("missing file")?);
                let st = self.stash_path(it);
                if on {
                    if st.exists() {
                        self.move_file(&st, &f)?;
                        let text = fs::read_to_string(&f).unwrap_or_default();
                        if inifile::is_hidden(&text) {
                            let clean = inifile::set_key(&text, DE, "Hidden", None);
                            self.atomic_write_text(&f, &clean, true)?;
                        }
                    } else if let Some(ref tpl) = it.template {
                        self.atomic_write_text(&f, tpl, true)?;
                    }
                } else {
                    self.move_file(&f, &st)?;
                }
            }
            ItemKind::KeptOff => {
                let f = PathBuf::from(it.file.as_deref().ok_or("missing file")?);
                let st = self.stash_path(it);
                if on {
                    self.move_file(&f, &st)?;
                } else if st.exists() {
                    self.move_file(&st, &f)?;
                } else {
                    let body = format!(
                        "[Desktop Entry]\nType=Application\nName={} (disabled)\nHidden=true\n",
                        it.name
                    );
                    self.atomic_write_text(&f, &body, true)?;
                }
            }
            ItemKind::DropIn => {
                let f = it.file.as_deref().ok_or("missing file")?;
                let dis = format!("{f}.disabled");
                if on {
                    self.move_file(Path::new(&dis), Path::new(f))?;
                } else {
                    self.move_file(Path::new(f), Path::new(&dis))?;
                }
                self.run.run(&[
                    "systemctl".into(),
                    "--user".into(),
                    "daemon-reload".into(),
                ]);
            }
            ItemKind::UserUnit => {
                self.unit_props(it, false);
                let unit = it.unit.clone().ok_or("missing unit")?;
                let verb = if on { "enable" } else { "disable" };
                let mut argv = vec!["systemctl".into(), "--user".into(), verb.into()];
                if it.scheduled {
                    argv.push("--now".into());
                }
                argv.push(unit.clone());
                let (rc, _, _) = self.run.run(&argv);
                if rc != 0 {
                    return Err(format!("systemctl --user {verb} {unit} failed"));
                }
                self.units.clear();
            }
            ItemKind::SystemUnit => {
                let unit = it.unit.as_deref().ok_or("missing unit")?;
                let res = if on {
                    sysunits::enable(unit, it.scheduled, self.interactive, Some(&self.p.projects))
                } else {
                    sysunits::disable(unit, it.scheduled, self.interactive, Some(&self.p.projects))
                };
                res.map_err(|e| e.to_string())?;
                self.units.clear();
            }
        }
        Ok(true)
    }

    // ---- live start / stop / restart

    fn wait_gone(pids: &[u32], timeout: Duration) -> Vec<u32> {
        let deadline = Instant::now() + timeout;
        let mut left = pids.to_vec();
        while !left.is_empty() && Instant::now() < deadline {
            left.retain(|p| Path::new(&format!("/proc/{p}")).exists());
            if !left.is_empty() {
                thread::sleep(Duration::from_millis(50));
            }
        }
        left
    }

    pub fn stop_now(&mut self, it: &CatalogItem, standalone: bool) -> String {
        if let Some(why) = self.agent_readonly_guard() {
            return why;
        }
        if it.kind == ItemKind::UserUnit {
            if let Some(ref u) = it.unit {
                self.run.run(&["systemctl".into(), "--user".into(), "stop".into(), u.clone()]);
            }
            self.units.clear();
            return "stopped".into();
        }
        if it.scheduled {
            if standalone && it.kind == ItemKind::SystemUnit {
                if let Some(ref u) = it.unit {
                    if let Err(e) = sysunits::stop(u, self.interactive, Some(&self.p.projects)) {
                        return format!("could not stop: {e}");
                    }
                    self.units.clear();
                }
            }
            return "timer stopped".into();
        }
        if matches!(it.kind, ItemKind::SystemUnit | ItemKind::KeptOff) || it.oneshot {
            return "takes effect at next login".into();
        }
        let loose = self.matching_pids(it, &list_processes(), true);
        if !it.quit.is_empty() && !loose.is_empty() {
            self.run.run(&it.quit);
            Self::wait_gone(&loose, Duration::from_secs(4));
        }
        let unit = self.unit_props(it, true);
        if matches!(
            unit.get("ActiveState").map(String::as_str),
            Some("active" | "activating" | "reloading")
        ) {
            if let Some(ref ua) = it.unit_auto {
                self.run.run(&["systemctl".into(), "--user".into(), "stop".into(), ua.clone()]);
            }
        }
        for su in &it.stop_units {
            self.run.run(&["systemctl".into(), "--user".into(), "stop".into(), su.clone()]);
        }
        let left = self.matching_pids(it, &list_processes(), false);
        for &pid in &left {
            // SAFETY: exact-argv matched own-UID PID.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        let left = Self::wait_gone(&left, Duration::from_secs(3));
        let target_argv = self.match_argv(it);
        let prefix = !it.match_prefix.is_empty();
        for pid in left {
            if let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) {
                let trimmed = raw
                    .iter()
                    .rposition(|&b| b != 0)
                    .map(|idx| &raw[..=idx])
                    .unwrap_or(&[]);
                let argv: Vec<String> = trimmed
                    .split(|&b| b == 0)
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();
                if same_cmd(&target_argv, &argv, prefix) {
                    // SAFETY: re-verified exact-argv matched PID.
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }
        self.units.clear();
        "stopped".into()
    }

    pub fn start_now(&mut self, it: &CatalogItem) -> String {
        if let Some(why) = self.agent_readonly_guard() {
            return why;
        }
        if it.kind == ItemKind::UserUnit {
            if let Some(ref u) = it.unit {
                self.run.run(&["systemctl".into(), "--user".into(), "start".into(), u.clone()]);
            }
            self.units.clear();
            return "started".into();
        }
        if it.kind == ItemKind::SystemUnit {
            if let Some(ref u) = it.unit {
                if let Err(e) = sysunits::start(u, self.interactive, Some(&self.p.projects)) {
                    return format!("could not start: {e}");
                }
            }
            self.units.clear();
            return "started".into();
        }
        if matches!(it.kind, ItemKind::KeptOff | ItemKind::DropIn) {
            return "takes effect at next login".into();
        }
        let (here, only) = self.runs_here(it);
        if !here {
            return format!("takes effect at the next {} login", only.unwrap_or_default());
        }
        let mut argv = self.exec_argv(it);
        if argv.is_empty() {
            return "no command".into();
        }
        if !it.oneshot && !self.matching_pids(it, &list_processes(), true).is_empty() {
            return "already running".into();
        }
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 100_000_000;
        let unit = format!("nfua-startup-{}-{ms}", systemd_escape(&it.id));
        let mut cmd = vec![
            "systemd-run".into(),
            "--user".into(),
            "--collect".into(),
            "--quiet".into(),
            format!("--unit={unit}"),
        ];
        for var in ["DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY"] {
            if let Ok(val) = env::var(var) {
                if !val.is_empty() {
                    cmd.push(format!("--setenv={var}={val}"));
                }
            }
        }
        if matches!(argv[0].as_str(), "python3" | "python") {
            argv[0] = "/usr/bin/python3".into();
        }
        cmd.push("--".into());
        cmd.extend(argv);
        let (rc, _, _) = self.run.run(&cmd);
        self.units.clear();
        if rc == 0 {
            "started".into()
        } else {
            "could not start".into()
        }
    }

    pub fn restart_now(&mut self, it: &CatalogItem) -> String {
        if let Some(why) = self.agent_readonly_guard() {
            return why;
        }
        let s1 = self.stop_now(it, true);
        if s1.starts_with("could not") || s1.starts_with("refused") || s1.starts_with("takes effect") {
            return s1;
        }
        let s2 = self.start_now(it);
        if s2 == "started" {
            "restarted".into()
        } else {
            format!("{s1}; {s2}")
        }
    }

    // ---- apply / restore defaults / check / costs

    pub fn apply(&mut self, changes: &[(String, bool)], live: bool) -> Vec<(String, String)> {
        if let Some(why) = self.agent_readonly_guard() {
            return changes
                .iter()
                .map(|(iid, _)| (iid.clone(), format!("failed: {why}")))
                .collect();
        }
        let ch = changes.to_vec();
        self.with_lock(|e| Ok(e.apply_unlocked(&ch, live)))
            .unwrap_or_else(|err| vec![("apply".into(), format!("failed: {err}"))])
    }

    pub fn apply_unlocked(&mut self, changes: &[(String, bool)], live: bool) -> Vec<(String, String)> {
        if let Some(why) = self.agent_readonly_guard() {
            return changes
                .iter()
                .map(|(iid, _)| (iid.clone(), format!("failed: {why}")))
                .collect();
        }
        let mut report = Vec::new();
        self.stamp = None;
        for (raw_id, on) in changes {
            let it = match self.item(raw_id) {
                Ok(i) => i.clone(),
                Err(e) => {
                    report.push((raw_id.clone(), format!("failed: {e}")));
                    continue;
                }
            };
            let iid = it.id.clone();
            match self.set_disk(&it, *on) {
                Ok(changed) => {
                    if let Some(m) = self.cfg.get_mut("choices").and_then(|v| v.as_object_mut()) {
                        m.insert(iid.clone(), json!(*on));
                    }
                    let mut msg = if changed {
                        if *on {
                            "will start at login".to_string()
                        } else {
                            "won't start at login".to_string()
                        }
                    } else {
                        "unchanged on disk".to_string()
                    };
                    if live {
                        let tail = if *on {
                            self.start_now(&it)
                        } else {
                            self.stop_now(&it, false)
                        };
                        msg.push_str("; ");
                        msg.push_str(&tail);
                    }
                    self.note(&format!("{}: {} ({msg})", it.name, if *on { "on" } else { "off" }));
                    report.push((iid, msg));
                }
                Err(e) => {
                    report.push((iid, format!("failed: {e}")));
                    self.note(&format!(
                        "{}: failed to switch {}: {e}",
                        it.name,
                        if *on { "on" } else { "off" }
                    ));
                }
            }
        }
        let _ = self.save_config();
        self.units.clear();
        report
    }

    pub fn restore_defaults_changes(&mut self) -> Vec<(String, bool)> {
        let items_clone = self.items.clone();
        let defs: Map<String, Value> = self
            .cfg
            .get("defaults")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for it in &items_clone {
            if let Some(d) = defs.get(&it.id).and_then(|v| v.as_bool()) {
                if self.installed(it) && self.enabled_on_disk(it) != d {
                    out.push((it.id.clone(), d));
                }
            }
        }
        out
    }

    pub fn restore_defaults(&mut self, live: bool) -> Vec<(String, String)> {
        if let Some(why) = self.agent_readonly_guard() {
            return vec![("restore_defaults".into(), format!("failed: {why}"))];
        }
        self.with_lock(|e| {
            let ch = e.restore_defaults_changes();
            let rep = e.apply_unlocked(&ch, live);
            if let Some(obj) = e.cfg.as_object_mut() {
                obj.insert("choices".into(), json!({}));
            }
            e.note("Restored defaults");
            let _ = e.save_config();
            Ok(rep)
        })
        .unwrap_or_else(|err| vec![("restore_defaults".into(), format!("failed: {err}"))])
    }

    pub fn check(&mut self, live: bool) -> Vec<String> {
        if self.agent_readonly_guard().is_some() {
            return Vec::new();
        }
        self.with_lock(|e| {
            let mut fixed = crate::profiles::reconcile(e, live);
            let choices: Vec<(String, bool)> = e
                .cfg
                .get("choices")
                .and_then(|v| v.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                        .collect()
                })
                .unwrap_or_default();
            for (iid, want) in choices {
                let Ok(it) = e.item(&iid).cloned() else {
                    continue;
                };
                if !e.installed(&it) {
                    continue;
                }
                if e.enabled_on_disk(&it) != want {
                    match e.set_disk(&it, want) {
                        Ok(_) => {
                            if live {
                                if want {
                                    e.start_now(&it);
                                } else {
                                    e.stop_now(&it, false);
                                }
                            }
                            if !fixed.contains(&iid) {
                                fixed.push(iid.clone());
                            }
                            e.note(&format!(
                                "Login check: {} was switched {} outside NFUA Startup (a project reinstall?); saved choice re-applied",
                                it.name,
                                if want { "off" } else { "on" }
                            ));
                        }
                        Err(err) => {
                            e.note(&format!("Login check: could not re-apply {}: {err}", it.name));
                        }
                    }
                }
            }
            if let Some(obj) = e.cfg.as_object_mut() {
                obj.insert(
                    "last_check".into(),
                    json!({ "time": now_iso(), "fixed": fixed }),
                );
            }
            let _ = e.save_config();
            Ok(fixed)
        })
        .unwrap_or_default()
    }

    pub fn load_costs(&self) -> (Option<String>, HashMap<String, CostEntry>) {
        let mut map = HashMap::new();
        let Ok(txt) = fs::read_to_string(&self.p.costs_file) else {
            return (None, map);
        };
        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
            return (None, map);
        };
        let time_str = val.get("time").and_then(|v| v.as_str()).map(String::from);
        if let Some(items) = val.get("items").and_then(|v| v.as_object()) {
            for (k, v) in items {
                map.insert(
                    k.clone(),
                    CostEntry {
                        cpu_ms: v.get("cpu_ms").and_then(|x| x.as_u64()),
                        mem: v.get("mem").and_then(|x| x.as_u64()),
                        run_ms: v.get("run_ms").and_then(|x| x.as_u64()),
                    },
                );
            }
        }
        (time_str, map)
    }

    pub fn snapshot_costs(&mut self) -> Value {
        if self.agent_readonly_guard().is_some() || self.readonly {
            return json!({});
        }
        self.refresh_units();
        let items_clone = self.items.clone();
        let mut map = Map::new();
        for it in &items_clone {
            let u = if it.unit_auto.is_some() {
                self.unit_props(it, true)
            } else {
                self.unit_props(it, false)
            };
            if u.is_empty()
                || matches!(u.get("LoadState").map(String::as_str), None | Some("not-found"))
            {
                continue;
            }
            let mut c = Map::new();
            if let Some(cpu) = u.get("CPUUsageNSec").and_then(|s| s.parse::<u64>().ok()) {
                if cpu > 0 && cpu < (i64::MAX as u64) {
                    c.insert("cpu_ms".into(), json!((cpu as f64 / 1e6).round() as u64));
                }
            }
            if let Some(mem) = u.get("MemoryCurrent").and_then(|s| s.parse::<u64>().ok()) {
                if mem > 0 && mem < (i64::MAX as u64) {
                    c.insert("mem".into(), json!(mem));
                }
            }
            if let (Some(a), Some(b)) = (
                u.get("ExecMainStartTimestampMonotonic").and_then(|s| s.parse::<u64>().ok()),
                u.get("ExecMainExitTimestampMonotonic").and_then(|s| s.parse::<u64>().ok()),
            ) {
                if a > 0 && b >= a {
                    c.insert("run_ms".into(), json!(((b - a) as f64 / 1000.0).round() as u64));
                }
            }
            if !c.is_empty() {
                map.insert(it.id.clone(), Value::Object(c));
            }
        }
        let data = json!({ "time": now_iso(), "items": map });
        if let Some(parent) = self.p.costs_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Some(obj) = data.as_object() {
            let _ = libconfig::atomic_write_json(&self.p.costs_file, obj);
        }
        data
    }
}

#[cfg(test)]
mod run_timeout_tests {
    use super::*;

    fn sh(script: &str) -> std::process::Child {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: same `setsid` as `Runner::run`, so the timeout kills the whole group.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn().unwrap()
    }

    #[test]
    fn output_and_exit_code_are_collected() {
        let (rc, out, err) = wait_with_timeout(sh("echo hi; echo oops >&2; exit 3"), Duration::from_secs(5));
        assert_eq!((rc, out.as_str(), err.as_str()), (3, "hi\n", "oops\n"));
    }

    #[test]
    fn hung_command_is_killed_and_reaped() {
        let t0 = Instant::now();
        let (rc, _, err) = wait_with_timeout(sh("sleep 30"), Duration::from_millis(200));
        assert_eq!((rc, err.as_str()), (-1, "timed out"));
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn forked_daemon_holding_the_pipe_does_not_block() {
        let t0 = Instant::now();
        // The background `sleep` keeps stdout open after the shell itself exits.
        let (rc, _, _) = wait_with_timeout(sh("sleep 3 & exit 0"), Duration::from_secs(10));
        assert_eq!(rc, 0);
        assert!(t0.elapsed() < Duration::from_millis(2500), "{:?}", t0.elapsed());
    }

    #[test]
    fn sandbox_rejects_paths_resolving_inside_real_home_or_system_bin() {
        let real_h = real_home_dir().unwrap();
        let tmp = std::env::temp_dir().join(format!("nfua-startup-sbx-check-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let fake_bin = tmp.join("fake_bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let iso_home = tmp.join("iso-home");
        fs::create_dir_all(&iso_home).unwrap();

        let mut p = Paths::from_env();
        p.home = iso_home.clone();
        p.config = iso_home.join(".config");
        p.data = iso_home.join(".local/share");
        p.cache = iso_home.join(".cache");
        p.autostart = p.config.join("autostart");
        p.app_config = p.config.join("nfua/startup");
        p.config_file = p.app_config.join("config.json");
        p.app_data = p.data.join("nfua/startup");
        p.stash = p.app_data.join("stash");
        p.backups = p.app_data.join("backups");
        p.originals = p.app_data.join("originals");
        p.costs_file = p.cache.join("nfua/startup/costs.json");
        p.fake_bin = Some(fake_bin.clone());

        assert!(Engine::sandbox_paths_isolated(&p));
        assert!(!is_forbidden_fake_bin(&fake_bin));
        assert!(is_forbidden_fake_bin(Path::new("/usr/bin")));

        // Pointing autostart back into real_home (even via symlink!) must fail isolation check.
        let sym_auto = p.config.join("autostart_link");
        fs::create_dir_all(&p.config).unwrap();
        std::os::unix::fs::symlink(real_h.join(".config/autostart"), &sym_auto).unwrap();
        let mut p_sym = p.clone();
        p_sym.autostart = sym_auto;
        assert!(!Engine::sandbox_paths_isolated(&p_sym));

        let mut p_real = p.clone();
        p_real.home = real_h;
        assert!(!Engine::sandbox_paths_isolated(&p_real));

        let _ = fs::remove_dir_all(&tmp);
    }
}
