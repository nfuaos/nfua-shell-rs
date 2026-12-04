//! Read-only system and owning-app probes mirroring `nfua_security/probes.py`.
//!
//! All checks inspect the machine exclusively through `Probe`:
//! - Commands resolved from `PATH` (and `$HOME/.local/bin` for sibling NFUA apps)
//! - System files (`/proc`, `/sys`, `/var`, `/etc`) rooted under `$NFUA_SYSROOT` when set
//! - Strict timeout enforcement so hanging helpers never stall the UI or CLI

use serde_json::Value;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_TIMEOUT_SECS: f64 = 15.0;

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub rc: Option<i32>,
    pub out: String,
    pub err: String,
    pub why: String,
}

impl ProbeResult {
    pub fn ok(&self) -> bool {
        self.rc == Some(0)
    }

    /// Decode the first JSON value from `out` (ignoring any trailing text), else `None`.
    pub fn json(&self) -> Option<Value> {
        let t = self.out.trim_start();
        if t.is_empty() {
            return None;
        }
        let mut stream = serde_json::Deserializer::from_str(t).into_iter::<Value>();
        stream.next().and_then(Result::ok)
    }
}

#[derive(Debug, Clone)]
pub struct Probe {
    pub env: HashMap<String, String>,
    pub timeout: f64,
    pub cap: Option<f64>,
    pub now: f64,
}

impl Probe {
    pub fn new() -> Self {
        Self::from_env(env::vars().collect())
    }

    pub fn from_env(env: HashMap<String, String>) -> Self {
        let cap = env
            .get("NFUA_SECURITY_TIMEOUT")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v.is_finite() && v > 0.0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        Self {
            env,
            timeout: DEFAULT_TIMEOUT_SECS,
            cap,
            now,
        }
    }

    fn is_exec(p: &Path) -> bool {
        if !p.is_file() {
            return false;
        }
        fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }

    pub fn which(&self, name: &str) -> Option<PathBuf> {
        if name.contains('/') {
            let p = PathBuf::from(name);
            return if Self::is_exec(&p) { Some(p) } else { None };
        }
        let path_val = self
            .env
            .get("PATH")
            .map(String::as_str)
            .unwrap_or("/usr/local/bin:/usr/bin:/bin");
        for dir in path_val.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join(name);
            if Self::is_exec(&cand) {
                return Some(cand);
            }
        }
        None
    }

    /// Resolve a sibling NFUA app command (`PATH`, then `$HOME/.local/bin` of this probe's HOME).
    pub fn app_argv(&self, app_name: &str, args: &[&str]) -> Option<Vec<String>> {
        let mut found = self.which(app_name);
        if found.is_none() {
            if let Some(home) = self.env.get("HOME").filter(|s| !s.is_empty()) {
                let local = Path::new(home).join(".local").join("bin").join(app_name);
                if Self::is_exec(&local) {
                    found = Some(local);
                }
            }
        }
        let exe = found?;
        let mut out = Vec::with_capacity(1 + args.len());
        out.push(exe.to_string_lossy().into_owned());
        for &a in args {
            out.push(a.to_string());
        }
        Some(out)
    }

    /// Execute a read-only command with strict timeout enforcement. Never panics.
    pub fn run(&self, argv: &[String], timeout_secs: Option<f64>) -> ProbeResult {
        if argv.is_empty() {
            return ProbeResult {
                rc: None,
                out: String::new(),
                err: String::new(),
                why: "not installed".to_string(),
            };
        }
        let exe = if argv[0].contains('/') {
            let p = PathBuf::from(&argv[0]);
            if Self::is_exec(&p) { Some(p) } else { None }
        } else {
            self.which(&argv[0])
        };
        let mut limit = timeout_secs.unwrap_or(self.timeout);
        if let Some(cap) = self.cap {
            limit = limit.min(cap);
        }
        let Some(exe_path) = exe else {
            return ProbeResult {
                rc: None,
                out: String::new(),
                err: String::new(),
                why: format!("{} is not installed", argv[0]),
            };
        };
        let exe_base = exe_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&argv[0])
            .to_string();

        let mut cmd = Command::new(&exe_path);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(&self.env)
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return ProbeResult {
                    rc: None,
                    out: String::new(),
                    err: String::new(),
                    why: format!("{exe_base} could not start: {e}"),
                };
            }
        };
        let pgid = child.id() as libc::pid_t;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_rx = spawn_pipe_reader(stdout_pipe);
        let err_rx = spawn_pipe_reader(stderr_pipe);

        let deadline = Instant::now() + Duration::from_secs_f64(limit.max(0.05));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        unsafe {
                            libc::kill(-pgid, libc::SIGKILL);
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        // A helper may leave a daemonised grandchild (own session, so outside the killed
        // process group) holding stdout/stderr open: never wait for EOF forever.
        let read_end = Instant::now() + PIPE_GRACE;
        let out = collect_pipe(&out_rx, read_end);
        let err = collect_pipe(&err_rx, read_end);

        match status {
            Some(st) => ProbeResult {
                rc: Some(st.code().unwrap_or(-1)),
                out,
                err,
                why: String::new(),
            },
            None => ProbeResult {
                rc: None,
                out,
                err,
                why: format!("{exe_base} did not answer in {} s", format_timeout(limit)),
            },
        }
    }

    /// Run another app's read-only JSON command, returning `(Some(value), "")` or `(None, reason)`.
    pub fn app_json(
        &self,
        app_name: &str,
        args: &[&str],
        timeout_secs: Option<f64>,
    ) -> (Option<Value>, String) {
        let Some(argv) = self.app_argv(app_name, args) else {
            return (None, "not installed".to_string());
        };
        let r = self.run(&argv, timeout_secs);
        if r.rc.is_none() {
            return (None, r.why);
        }
        match r.json() {
            Some(v) => (Some(v), String::new()),
            None => {
                let src = if !r.err.trim().is_empty() {
                    r.err.trim()
                } else {
                    r.out.trim()
                };
                let first = src.lines().next().unwrap_or("");
                let why = if !first.is_empty() {
                    first.chars().take(200).collect()
                } else {
                    format!("no answer (exit {})", r.rc.unwrap_or(-1))
                };
                (None, why)
            }
        }
    }

    pub fn path(&self, p: &str) -> PathBuf {
        match self.env.get("NFUA_SYSROOT").filter(|s| !s.is_empty()) {
            Some(root) => Path::new(root).join(p.trim_start_matches('/')),
            None => PathBuf::from(p),
        }
    }

    pub fn read(&self, p: &str) -> Option<String> {
        fs::read_to_string(self.path(p)).ok()
    }

    pub fn read_bytes(&self, p: &str) -> Option<Vec<u8>> {
        fs::read(self.path(p)).ok()
    }

    pub fn exists(&self, p: &str) -> bool {
        self.path(p).exists()
    }

    pub fn entries(&self, p: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.path(p)) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    out.push(name.to_string());
                }
            }
        }
        out.sort();
        out
    }

    pub fn mtime(&self, p: &str) -> Option<f64> {
        fs::metadata(self.path(p))
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64())
    }

    pub fn systemd_active(&self, unit: &str, user: bool) -> String {
        let mut argv = vec!["systemctl".to_string()];
        if user {
            argv.push("--user".to_string());
        }
        argv.push("is-active".to_string());
        argv.push(unit.to_string());
        let r = self.run(&argv, Some(5.0));
        r.out
            .trim()
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    }
}

/// How long output collection may outlast the child (exited or killed at its deadline).
const PIPE_GRACE: Duration = Duration::from_millis(500);
/// Upper bound on captured output per stream (a runaway helper cannot exhaust memory).
const MAX_PIPE_BYTES: u64 = 8 * 1024 * 1024;

/// Reads one child pipe on its own thread into a shared buffer (so partial output stays
/// available even if EOF never comes) and signals on the channel at EOF.
struct PipeReader {
    buf: Arc<Mutex<Vec<u8>>>,
    eof: mpsc::Receiver<()>,
}

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> PipeReader {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (tx, eof) = mpsc::channel();
    let sink = Arc::clone(&buf);
    std::thread::spawn(move || {
        if let Some(p) = pipe {
            let mut p = p.take(MAX_PIPE_BYTES);
            let mut chunk = [0u8; 8192];
            loop {
                match p.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut b) = sink.lock() {
                            b.extend_from_slice(&chunk[..n]);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        let _ = tx.send(());
    });
    PipeReader { buf, eof }
}

fn collect_pipe(r: &PipeReader, until: Instant) -> String {
    let wait = until.saturating_duration_since(Instant::now());
    let _ = r.eof.recv_timeout(wait);
    let bytes = r.buf.lock().map(|b| b.clone()).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn format_timeout(t: f64) -> String {
    if (t - t.round()).abs() < 1e-6 {
        format!("{}", t.round() as i64)
    } else {
        format!("{t:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> Probe {
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        Probe::from_env(env)
    }

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// Wave-2 regression: a helper that leaves a daemonised grandchild holding stdout
    /// open used to block the probe (and the whole check worker) until that grandchild
    /// exited, far past the probe timeout.
    #[test]
    fn test_run_does_not_wait_for_daemonised_grandchild() {
        let p = probe();
        let started = Instant::now();
        let r = p.run(
            &argv(&["sh", "-c", "setsid sleep 4 & echo hello"]),
            Some(10.0),
        );
        assert!(r.ok(), "{r:?}");
        assert_eq!(r.out.trim(), "hello");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn test_run_timeout_and_missing_and_empty() {
        let p = probe();
        let started = Instant::now();
        let r = p.run(&argv(&["sleep", "5"]), Some(0.2));
        assert!(r.rc.is_none());
        assert!(r.why.contains("did not answer"), "{}", r.why);
        assert!(started.elapsed() < Duration::from_secs(3));

        let r = p.run(&argv(&["nfua-no-such-helper-xyz"]), None);
        assert!(r.rc.is_none() && r.why.contains("not installed"));
        let r = p.run(&[], None);
        assert!(r.rc.is_none() && r.why == "not installed");
    }

    #[test]
    fn test_json_tolerates_garbage_and_trailing_text() {
        let mk = |out: &str| ProbeResult {
            rc: Some(0),
            out: out.to_string(),
            err: String::new(),
            why: String::new(),
        };
        assert!(mk("").json().is_none());
        assert!(mk("   \n").json().is_none());
        assert!(mk("{\"a\":").json().is_none());
        assert!(mk("not json").json().is_none());
        assert_eq!(mk(" {\"a\":1} trailing").json().unwrap()["a"], 1);
    }

    #[test]
    fn test_sysroot_rejects_nothing_but_stays_rooted() {
        let mut env = HashMap::new();
        env.insert("NFUA_SYSROOT".to_string(), "/tmp/fake-root".to_string());
        let p = Probe::from_env(env);
        assert_eq!(p.path("/proc/cmdline"), PathBuf::from("/tmp/fake-root/proc/cmdline"));
        assert!(p.read("/definitely/missing").is_none());
        assert!(p.entries("/definitely/missing").is_empty());
        assert!(p.mtime("/definitely/missing").is_none());
    }

    #[test]
    fn test_timeout_cap_parsing_ignores_bad_values() {
        for bad in ["", "abc", "-1", "0", "NaN", "inf"] {
            let mut env = HashMap::new();
            env.insert("NFUA_SECURITY_TIMEOUT".to_string(), bad.to_string());
            assert!(Probe::from_env(env).cap.is_none(), "{bad:?}");
        }
        let mut env = HashMap::new();
        env.insert("NFUA_SECURITY_TIMEOUT".to_string(), " 2.5 ".to_string());
        assert_eq!(Probe::from_env(env).cap, Some(2.5));
    }
}
