//! More Options > System Restore integration via `nfua-restore` CLI.
//!
//! Direct 1:1 port of `nfua_cleanup/restore.py`: Disk Cleanup never touches
//! `/var/lib/nfua-restore` directly; everything goes through `nfua-restore`.

use std::env;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const COMMAND: &str = "nfua-restore";
const READ_TIMEOUT_SECS: u64 = 20;
const DELETE_TIMEOUT_SECS: u64 = 3 * 3600;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RestorePoint {
    pub id: String,
    pub description: String,
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RestoreState {
    pub installed: bool,
    pub enabled: bool,
    pub points: Vec<RestorePoint>,
    pub newest: Option<RestorePoint>,
    pub delete: Vec<String>,
    pub pinned: Vec<RestorePoint>,
    pub used_bytes: Option<u64>,
    pub available: bool,
    pub reason: String,
}

pub fn which_cmd(name: &str) -> Option<String> {
    if name.contains('/') {
        let p = Path::new(name);
        if p.is_file() {
            return Some(name.to_string());
        }
        return None;
    }
    let path_var = env::var("PATH").ok()?;
    for dir in path_var.split(':') {
        let cand = Path::new(dir).join(name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn command() -> Option<String> {
    let wanted = env::var("NFUA_CLEANUP_RESTORE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| COMMAND.to_string());
    which_cmd(&wanted)
}

fn why_from_stderr(stderr: &str) -> String {
    let last = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .unwrap_or("");
    let prefix = format!("{COMMAND}: ");
    last.strip_prefix(&prefix).unwrap_or(last).to_string()
}

fn run_with_timeout(cmd: &str, args: &[&str], timeout_secs: u64) -> Result<(i32, String, String), String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child.wait_with_output().map_err(|e| e.to_string())?;
                return Ok((
                    out.status.code().unwrap_or(1),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {timeout_secs} s"));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn run_json(cmd: &str, args: &[&str]) -> Result<Value, String> {
    let (rc, stdout, stderr) = run_with_timeout(cmd, args, READ_TIMEOUT_SECS)?;
    if rc != 0 {
        let w = why_from_stderr(&stderr);
        if !w.is_empty() {
            return Err(w);
        }
        return Err(format!("{COMMAND} {} failed ({rc})", args.join(" ")));
    }
    serde_json::from_str(&stdout).map_err(|e| e.to_string())
}

fn last_json(stdout: &str) -> Option<Value> {
    let lines: Vec<&str> = stdout.lines().collect();
    for i in (0..lines.len()).rev() {
        if lines[i].starts_with('{') {
            let candidate = lines[i..].join("\n");
            if let Ok(v) = serde_json::from_str::<Value>(&candidate) {
                return Some(v);
            }
        }
    }
    None
}

pub fn state() -> RestoreState {
    let mut st = RestoreState::default();
    let Some(cmd) = command() else {
        st.reason = "Restore points is not installed.".to_string();
        return st;
    };
    st.installed = true;
    let status_val = match run_json(&cmd, &["--status", "--json"]) {
        Ok(v) => v,
        Err(e) => {
            st.reason = format!("Restore points did not answer: {e}");
            return st;
        }
    };
    let list_val = match run_json(&cmd, &["--list", "--json"]) {
        Ok(v) => v,
        Err(e) => {
            st.reason = format!("Restore points did not answer: {e}");
            return st;
        }
    };

    st.enabled = status_val
        .get("enabled")
        .or_else(|| status_val.get("protection"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    st.used_bytes = status_val.get("used_bytes").and_then(Value::as_u64);

    if let Some(arr) = list_val.get("points").and_then(Value::as_array) {
        for p in arr {
            let Some(obj) = p.as_object() else { continue };
            let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let pinned = obj.get("pinned").and_then(Value::as_bool).unwrap_or(false);
            st.points.push(RestorePoint {
                id: id.to_string(),
                description,
                pinned,
            });
        }
    }

    if let Some((first, rest)) = st.points.split_first() {
        st.newest = Some(first.clone());
        st.delete = rest.iter().map(|p| p.id.clone()).collect();
        st.pinned = rest.iter().filter(|p| p.pinned).cloned().collect();
    }

    if !st.enabled {
        st.reason = "System protection is turned off.".to_string();
    } else if st.delete.is_empty() {
        st.reason = "There is no older restore point to delete.".to_string();
    } else {
        st.available = true;
    }
    st
}

pub fn delete_all_but_newest(ids: &[String]) -> (bool, String) {
    let Some(cmd) = command() else {
        return (false, "Restore points is not installed.".to_string());
    };
    if ids.is_empty() {
        return (true, "There was no older restore point to delete.".to_string());
    }
    let mut args: Vec<&str> = Vec::with_capacity(ids.len() + 2);
    args.push("--delete");
    for id in ids {
        args.push(id.as_str());
    }
    args.push("--yes");

    let (rc, stdout, stderr) = match run_with_timeout(&cmd, &args, DELETE_TIMEOUT_SECS) {
        Ok(res) => res,
        Err(e) => return (false, format!("Restore points did not finish: {e}")),
    };
    let res = last_json(&stdout);
    if rc != 0 || res.is_none() {
        let mut why = why_from_stderr(&stderr);
        if why.is_empty() {
            why = format!("Restore points stopped ({rc}).");
        }
        if let Some(ref v) = res {
            if let Some(missing) = v.get("missing").and_then(Value::as_array) {
                if !missing.is_empty() {
                    why = format!("{} restore point(s) were already gone.", missing.len());
                }
            }
        }
        return (false, why);
    }
    let deleted_count = res
        .as_ref()
        .and_then(|v| v.get("deleted"))
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let plural = if deleted_count == 1 { "" } else { "s" };
    (
        true,
        format!("{deleted_count} older restore point{plural} deleted."),
    )
}
