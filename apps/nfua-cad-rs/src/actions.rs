//! Detached command table and safe test-mode / automation-gate runner matching `nfua_cad/actions.py`.

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::session::{self, Leave};
use serde_json::{json, Value};

use crate::procs;

pub fn defaults() -> HashMap<String, Vec<String>> {
    let entries: &[(&str, &[&str])] = &[
        ("lock", &["loginctl", "lock-session"]),
        ("switch", &["dm-tool", "switch-to-greeter"]),
        ("password", &["nfua-accounts", "--dialog", "password"]),
        ("taskmgr", &["nfua-taskmgr", "--show"]),
        ("power:shutdown", &["shutdown-countdown"]),
        ("power:dialog", &["nfua-taskbar", "--shutdown-dialog"]),
        ("ts:taskbar", &["nfua-shell", "--restart", "taskbar"]),
        ("ts:desktop", &["nfua-shell", "--restart", "desktop"]),
        ("ts:explorer", &["nfua-shell", "--restart", "explorer"]),
        ("ts:wm", &["nfua-wm", "--replace"]),
        ("ts:display", &["display-fix"]),
        ("status:shell", &["nfua-shell", "--status"]),
    ];
    let mut map = HashMap::new();
    for (k, v) in entries {
        map.insert(
            (*k).to_string(),
            v.iter().map(|s| (*s).to_string()).collect(),
        );
    }
    // Ending the session is up to whoever runs it.
    map.insert("signout".into(), session::leave_argv(Leave::Logout));
    map.insert("power:restart".into(), session::leave_argv(Leave::Reboot));
    map
}

pub fn done_text(act: &str) -> &'static str {
    match act {
        "ts:taskbar" => "Restarting the taskbar\u{2026}",
        "ts:desktop" => "Restarting the desktop\u{2026}",
        "ts:explorer" => "Restarting File Explorer\u{2026}",
        "ts:wm" => "Restarting the window manager\u{2026}",
        "ts:display" => "Fixing the display\u{2026}",
        _ => "",
    }
}

fn split_shell_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    for ch in s.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn taskbar_power() -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    let Ok(dir) = paths::app_dir(XdgKind::Config, "taskbar") else {
        return out;
    };
    let Ok(txt) = fs::read_to_string(dir.join("config.json")) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&txt) else {
        return out;
    };
    if let Some(p) = val.get("power").and_then(|v| v.as_object()) {
        for key in ["shutdown", "restart"] {
            if let Some(s) = p.get(key).and_then(|v| v.as_str()) {
                let words = split_shell_words(s.trim());
                if !words.is_empty() {
                    out.insert(format!("power:{key}"), words);
                }
            }
        }
    }
    out
}

pub fn table(overrides: Option<&serde_json::Map<String, Value>>) -> HashMap<String, Vec<String>> {
    let mut t = defaults();
    for (k, v) in taskbar_power() {
        t.insert(k, v);
    }
    if let Some(ov) = overrides {
        for (k, v) in ov {
            if let Some(s) = v.as_str() {
                let words = split_shell_words(s);
                if !words.is_empty() {
                    t.insert(k.clone(), words);
                }
            } else if let Some(arr) = v.as_array() {
                let words: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect();
                if !words.is_empty() {
                    t.insert(k.clone(), words);
                }
            }
        }
    }
    t
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

pub fn resolve(prog: &str) -> Option<PathBuf> {
    if prog.is_empty() {
        return None;
    }
    if prog.contains('/') {
        let p = PathBuf::from(prog);
        return if is_executable(&p) { Some(p) } else { None };
    }
    if let Ok(path_env) = env::var("PATH") {
        for dir in path_env.split(':').filter(|d| !d.is_empty()) {
            let cand = Path::new(dir).join(prog);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    if env::var("NFUA_CAD_TEST").as_deref() == Ok("1") {
        return None;
    }
    let home_bin = paths::home_dir().join(".local").join("bin");
    for dir in [
        home_bin.as_path(),
        Path::new("/usr/local/bin"),
        Path::new("/usr/bin"),
        Path::new("/usr/sbin"),
    ] {
        let cand = dir.join(prog);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn allowed(path: &Path) -> bool {
    if env::var("NFUA_CAD_TEST").as_deref() != Ok("1") {
        return true;
    }
    let standins = env::var("NFUA_CAD_STANDINS").unwrap_or_default();
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for d in standins.split(':').filter(|s| !s.is_empty()) {
        let rd = fs::canonicalize(d).unwrap_or_else(|_| PathBuf::from(d));
        if real.starts_with(&rd) {
            return true;
        }
    }
    false
}

fn record(mut entry: serde_json::Map<String, Value>) {
    let Ok(log_path) = env::var("NFUA_CAD_ACTION_LOG") else {
        return;
    };
    if log_path.is_empty() {
        return;
    }
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs_f64() * 1000.0).round() / 1000.0)
        .unwrap_or(0.0);
    entry.insert("t".into(), json!(t));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
        if let Ok(line) = serde_json::to_string(&Value::Object(entry)) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Start `argv` detached. Honors `NFUA_CAD_TEST=1` stand-in restrictions AND the
/// `CLAUDE*` / `NFUA_AUTOMATION` dry-run gate (never fires real host power/logout commands
/// when run by an automation session unless explicitly routed to a test stand-in!).
pub fn start<F>(
    name: &str,
    argv: &[String],
    timeout_s: Option<f64>,
    on_exit: Option<F>,
) -> (bool, String)
where
    F: FnOnce(Option<i32>, String) + Send + 'static,
{
    let Some(prog) = argv.first() else {
        return (false, "empty command".to_string());
    };
    let in_test = env::var("NFUA_CAD_TEST").as_deref() == Ok("1");
    let Some(path) = resolve(prog) else {
        let mut rec = serde_json::Map::new();
        rec.insert("action".into(), json!(name));
        rec.insert("argv".into(), json!(argv));
        rec.insert("result".into(), json!("not found"));
        record(rec);
        let msg = format!("{prog} is not installed");
        if let Some(cb) = on_exit {
            let m2 = msg.clone();
            thread::spawn(move || cb(None, m2));
        }
        return (false, msg);
    };
    if !allowed(&path) {
        let mut rec = serde_json::Map::new();
        rec.insert("action".into(), json!(name));
        rec.insert("argv".into(), json!(argv));
        rec.insert("result".into(), json!("refused (test mode, not a stand-in)"));
        rec.insert("path".into(), json!(path.to_string_lossy()));
        record(rec);
        return (false, format!("refused in test mode: {}", path.display()));
    }
    // Dry-run gate: in automation sessions outside stand-in test mode, refuse real destructive commands!
    if !in_test && procs::automation_blocked() {
        let mut rec = serde_json::Map::new();
        rec.insert("action".into(), json!(name));
        rec.insert("argv".into(), json!(argv));
        rec.insert("result".into(), json!("dry-run (automation session)"));
        record(rec);
        let msg = format!("refused in {}", procs::automation_label());
        if let Some(cb) = on_exit {
            let m2 = msg.clone();
            thread::spawn(move || cb(Some(1), m2));
        }
        return (false, msg);
    }

    let mut cmd = Command::new(&path);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(paths::home_dir());
    if !in_test {
        for (k, _) in env::vars() {
            if k.starts_with("NFUA_CAD_") {
                cmd.env_remove(&k);
            }
        }
    }
    // SAFETY: `setsid()` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut rec = serde_json::Map::new();
            rec.insert("action".into(), json!(name));
            rec.insert("argv".into(), json!(argv));
            rec.insert("result".into(), json!("failed"));
            rec.insert("detail".into(), json!(e.to_string()));
            record(rec);
            return (false, e.to_string());
        }
    };
    let pid = child.id();
    let mut rec = serde_json::Map::new();
    rec.insert("action".into(), json!(name));
    rec.insert("argv".into(), json!(argv));
    rec.insert("result".into(), json!("started"));
    rec.insert("pid".into(), json!(pid));
    record(rec);

    thread::spawn(move || {
        let code = if let Some(secs) = timeout_s {
            let dl = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Some(st.code().unwrap_or(1)),
                    Ok(None) => {
                        if Instant::now() >= dl {
                            thread::spawn(move || {
                                let _ = child.wait();
                            });
                            break None;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break Some(1),
                }
            }
        } else {
            child.wait().ok().and_then(|s| s.code())
        };
        if let Some(cb) = on_exit {
            cb(code, String::new());
        }
    });

    (true, format!("pid {pid}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_table_defaults_and_overrides() {
        let mut ov = serde_json::Map::new();
        ov.insert("lock".into(), json!("/bin/true --fast"));
        let t = table(Some(&ov));
        assert_eq!(t.get("lock").map(|v| v.as_slice()), Some(&["/bin/true".to_string(), "--fast".to_string()][..]));
        assert!(t.contains_key("ts:taskbar"));
        assert!(t.contains_key("power:dialog"));
        assert!(t.contains_key("signout"));
        assert_eq!(t["ts:wm"], ["nfua-wm", "--replace"]);
        assert_eq!(t["signout"], session::leave_argv(Leave::Logout));
        assert_eq!(t["power:restart"], session::leave_argv(Leave::Reboot));
        assert!(t.contains_key("taskmgr"));
    }
}
