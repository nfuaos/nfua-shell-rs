//! Detached command table and safe test-mode / automation-gate runner matching `nfua_cad/actions.py`.
//!
//! Sign out, Shut down and Restart go to `nfua-sessiond` and nobody else. The only outside
//! input is the `power` section of `taskbar/config.json` (shared with the taskbar), and that
//! file may come from an imported profile, so an entry there is used only when it is a known
//! power command of the right kind ([`power_override`]); anything else is ignored and the
//! built-in command runs.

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

use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::procs;

pub fn defaults() -> HashMap<String, Vec<String>> {
    let entries: &[(&str, &[&str])] = &[
        ("lock", &["loginctl", "lock-session"]),
        ("switch", &["nfua-lockscreen", "--switch-user"]),
        ("password", &["nfua-accounts", "--dialog", "password"]),
        ("taskmgr", &["nfua-taskmgr", "--show"]),
        ("signout", &SIGNOUT),
        ("power:shutdown", &["nfua-sessiond", "--poweroff"]),
        ("power:restart", &["nfua-sessiond", "--reboot"]),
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
    map
}

/// Sign out is always `nfua-sessiond --logout`: never another session manager, never
/// `loginctl terminate-*`, and no config file can change it.
pub const SIGNOUT: [&str; 2] = ["nfua-sessiond", "--logout"];

pub fn done_text(act: &str) -> &'static str {
    match act {
        "ts:taskbar" => i18n::tr("Restarting the taskbar\u{2026}"),
        "ts:desktop" => i18n::tr("Restarting the desktop\u{2026}"),
        "ts:explorer" => i18n::tr("Restarting File Explorer\u{2026}"),
        "ts:wm" => i18n::tr("Restarting the window manager\u{2026}"),
        "ts:display" => i18n::tr("Fixing the display\u{2026}"),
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

/// One `shutdown` argument list: only "power off" or "restart" forms, never cancel or wall text.
fn shutdown_args_ok(args: &[&str], reboot: bool) -> bool {
    let when_ok = |a: &str| {
        a == "now"
            || a.strip_prefix('+')
                .is_some_and(|m| !m.is_empty() && m.len() <= 4 && m.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut has_reboot = false;
    for &a in args {
        match a {
            "-r" | "--reboot" => has_reboot = true,
            "-h" | "-P" | "--poweroff" if !reboot => {}
            _ if when_ok(a) => {}
            _ => return false,
        }
    }
    has_reboot == reboot
}

/// Check one `taskbar/config.json` power entry (`key` = `shutdown` | `restart`, already split
/// into words; never run through a shell). Only commands that turn the machine off (or restart
/// it) pass, in their plain forms, plus the user's own countdown and restart-into helpers.
pub fn power_override_ok(key: &str, words: &[String]) -> Result<(), String> {
    let Some(prog) = words.first() else {
        return Err("empty command".into());
    };
    if prog.contains('/') && (!prog.starts_with('/') || prog.split('/').any(|c| c == ".." || c == ".")) {
        return Err(format!("{prog}: not a plain absolute path"));
    }
    let base = prog.rsplit('/').next().unwrap_or(prog);
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let target_ok = |t: &str| {
        !t.is_empty() && t.len() <= 32 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let ok = match (key, base, args.as_slice()) {
        ("shutdown", "nfua-sessiond", ["--poweroff"]) | ("restart", "nfua-sessiond", ["--reboot"]) => true,
        ("shutdown", "systemctl" | "loginctl", ["poweroff"]) | ("restart", "systemctl" | "loginctl", ["reboot"]) => true,
        ("shutdown", "poweroff" | "halt" | "shutdown-countdown", []) | ("restart", "reboot", []) => true,
        ("shutdown", "shutdown", a) => shutdown_args_ok(a, false),
        ("restart", "shutdown", a) => shutdown_args_ok(a, true),
        ("restart", "reboot-to", [t]) => target_ok(t),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("{}: not a {key} command", words.join(" ")))
    }
}

/// Folders a power command may start from: the system's and the user's own `~/.local/bin`.
fn trusted_bin_dir(dir: &Path) -> bool {
    let home_bin = paths::home_dir().join(".local").join("bin");
    let system = ["/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/local/bin", "/usr/local/sbin"];
    if system.iter().any(|d| dir == Path::new(d)) || dir == home_bin {
        return true;
    }
    // Stand-in folders count in test mode only (that is where tests put their fake commands).
    env::var("NFUA_CAD_TEST").as_deref() == Ok("1")
        && env::var("NFUA_CAD_STANDINS")
            .unwrap_or_default()
            .split(':')
            .any(|d| !d.is_empty() && Path::new(d) == dir)
}

/// Validate one taskbar power entry and pin it to the executable that passed the check.
pub fn power_override(key: &str, raw: &str) -> Result<Vec<String>, String> {
    let mut words = split_shell_words(raw.trim());
    power_override_ok(key, &words)?;
    let path = resolve(&words[0]).ok_or_else(|| format!("{} is not installed", words[0]))?;
    if !path.parent().is_some_and(trusted_bin_dir) {
        return Err(format!("{}: not in a system or ~/.local/bin folder", path.display()));
    }
    words[0] = path.to_string_lossy().into_owned();
    Ok(words)
}

/// The taskbar's power entries that passed [`power_override`], plus why the others were ignored.
fn taskbar_power() -> (HashMap<String, Vec<String>>, Vec<String>) {
    let mut out = HashMap::new();
    let mut ignored = Vec::new();
    let Ok(dir) = paths::app_dir(XdgKind::Config, "taskbar") else {
        return (out, ignored);
    };
    let Ok(txt) = fs::read_to_string(dir.join("config.json")) else {
        return (out, ignored);
    };
    let Ok(val) = serde_json::from_str::<Value>(&txt) else {
        return (out, ignored);
    };
    if let Some(p) = val.get("power").and_then(|v| v.as_object()) {
        for key in ["shutdown", "restart"] {
            let Some(s) = p.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            match power_override(key, s) {
                Ok(words) => {
                    out.insert(format!("power:{key}"), words);
                }
                Err(why) => ignored.push(format!("taskbar power.{key} ignored: {why}")),
            }
        }
    }
    (out, ignored)
}

/// Command table plus notes about overrides that were ignored.
pub fn table_with_notes(
    overrides: Option<&serde_json::Map<String, Value>>,
) -> (HashMap<String, Vec<String>>, Vec<String>) {
    let mut t = defaults();
    let (power, notes) = taskbar_power();
    for (k, v) in power {
        t.insert(k, v);
    }
    // `commands` in nfua-cad's own config.json is local only (never part of an imported
    // profile) and may change anything but Sign out.
    if let Some(ov) = overrides {
        for (k, v) in ov {
            if k == "signout" {
                continue;
            }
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
    (t, notes)
}

pub fn table(overrides: Option<&serde_json::Map<String, Value>>) -> HashMap<String, Vec<String>> {
    table_with_notes(overrides).0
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
        // Absolute folders only: a relative PATH entry would depend on the current directory.
        for dir in path_env.split(':').filter(|d| d.starts_with('/')) {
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
/// agent-session (see `agent_gate`) / `NFUA_AUTOMATION` dry-run gate (never fires real host power/logout commands
/// when run by an automation session unless explicitly routed to a test stand-in!).
///
/// `(false, why)` means nothing was started (missing command, refusal, spawn error); the
/// caller reports it and `on_exit` is never called. After `(true, _)`, `on_exit` gets the exit
/// code, or `None` when the command is still running at `timeout_s`.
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
        return (false, format!("{prog} is not installed"));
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
        return (false, format!("refused in {}", procs::automation_label()));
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
            let dl = Instant::now() + procs::secs_dur(secs);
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
        assert_eq!(t["signout"], ["nfua-sessiond", "--logout"]);
        assert!(t.contains_key("taskmgr"));
        let d = defaults();
        assert_eq!(d["power:shutdown"], ["nfua-sessiond", "--poweroff"]);
        assert_eq!(d["power:restart"], ["nfua-sessiond", "--reboot"]);
    }

    #[test]
    fn signout_is_always_sessiond_logout() {
        let mut ov = serde_json::Map::new();
        ov.insert("signout".into(), json!("loginctl terminate-user someone"));
        let t = table(Some(&ov));
        assert_eq!(t["signout"], ["nfua-sessiond", "--logout"]);
        assert!(!t.values().flatten().any(|w| w.starts_with("terminate-")));
        assert!(!t.values().any(|argv| argv.first().is_some_and(|p| p.starts_with("xfce4"))));
    }

    fn words(s: &str) -> Vec<String> {
        split_shell_words(s)
    }

    #[test]
    fn power_overrides_accept_only_power_commands() {
        for ok in [
            "shutdown-countdown",
            "nfua-sessiond --poweroff",
            "systemctl poweroff",
            "loginctl poweroff",
            "poweroff",
            "/usr/sbin/shutdown -h now",
            "shutdown -P +1",
        ] {
            assert!(power_override_ok("shutdown", &words(ok)).is_ok(), "{ok}");
        }
        for ok in [
            "nfua-sessiond --reboot",
            "systemctl reboot",
            "reboot",
            "shutdown -r now",
            "reboot-to windows",
            "/home/x/.local/bin/reboot-to bios",
        ] {
            assert!(power_override_ok("restart", &words(ok)).is_ok(), "{ok}");
        }
        for bad in [
            "sh -c 'rm -rf ~'",
            "bash",
            "rm -rf /home/x",
            "loginctl terminate-user x",
            "loginctl terminate-session 1",
            "systemctl reboot",
            "shutdown -r now",
            "shutdown -c",
            "shutdown -h now 'wall text'",
            "./shutdown-countdown",
            "../bin/poweroff",
            "/usr/bin/../bin/sh -c x",
            "shutdown-countdown --then-run x",
            "xfce4-session-logout --halt",
            "",
        ] {
            assert!(power_override_ok("shutdown", &words(bad)).is_err(), "{bad:?}");
        }
        for bad in ["poweroff", "systemctl poweroff", "reboot-to", "reboot-to a/b", "reboot-to x y", "shutdown -h now"] {
            assert!(power_override_ok("restart", &words(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn power_override_must_resolve_to_a_trusted_folder() {
        // Relative or missing programs never pass; a real one in /usr/bin or /bin does.
        assert!(power_override("shutdown", "/nonexistent/nfua-test/poweroff").is_err());
        assert!(power_override("shutdown", "./poweroff").is_err());
        let dir = std::env::temp_dir().join(format!("nfua-cad-power-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("poweroff");
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let err = power_override("shutdown", p.to_str().unwrap()).unwrap_err();
        assert!(err.contains("not in a system"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_reports_missing_command_without_calling_back() {
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let c2 = called.clone();
        let (ok, why) = start(
            "lock",
            &["/nonexistent/nfua-test/loginctl".to_string()],
            Some(1.0),
            Some(move |_c: Option<i32>, _d: String| c2.store(true, std::sync::atomic::Ordering::SeqCst)),
        );
        assert!(!ok);
        assert!(why.contains("is not installed"), "{why}");
        thread::sleep(Duration::from_millis(50));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst), "caller reports sync failures itself");
        let (ok2, why2) = start::<fn(Option<i32>, String)>("lock", &[], None, None);
        assert!(!ok2);
        assert_eq!(why2, "empty command");
    }
}
