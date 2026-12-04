//! Read-only firewall status reader for Listening Ports (`nfua-firewall --list --json`).

use std::env;
use std::path::Path;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn find_firewall_command() -> Option<String> {
    if let Ok(over) = env::var("NFUA_RESMON_FIREWALL") {
        if !over.is_empty() {
            let p = Path::new(&over);
            if p.is_absolute() {
                return if p.exists() { Some(over) } else { None };
            }
            return which(&over);
        }
    }
    which("nfua-firewall")
}

fn which(cmd: &str) -> Option<String> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// Longest the firewall program may take before it is stopped (a hung helper must never
/// leave a stuck reader thread and a child process behind).
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest answer accepted from the firewall program.
const READ_MAX_BYTES: u64 = 4 * 1024 * 1024;

pub fn read() -> Value {
    let Some(cmd) = find_firewall_command() else {
        return json!({"error": "the firewall program is not installed"});
    };
    read_with(&cmd, READ_TIMEOUT)
}

/// Run `cmd --list --json` with a deadline. The child is always reaped: on timeout it is
/// killed (by its own pid through `Child::kill`) and waited for, so no zombie is left.
fn read_with(cmd: &str, timeout: Duration) -> Value {
    let child = Command::new(cmd)
        .args(["--list", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(_) => return json!({"error": "the firewall did not answer (OSError)"}),
    };
    // Read stdout on a helper thread so a large answer cannot fill the pipe and stall the
    // child while we wait for it.
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(READ_MAX_BYTES).read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    } else {
        drop(tx);
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return json!({"error": "the firewall did not answer (timeout)"});
            }
        }
    }
    let stdout = rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
    serde_json::from_slice::<Value>(&stdout)
        .unwrap_or_else(|_| json!({"error": "the firewall did not answer (JSON)"}))
}

fn port_in(spec: &str, port: u16) -> bool {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("any") {
        return true;
    }
    let clean: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    for part in clean.split(',') {
        let norm = part.replace(':', "-");
        if let Some((a, b)) = norm.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.parse::<u16>(), b.parse::<u16>()) {
                if lo <= port && port <= hi {
                    return true;
                }
            }
        } else if let Ok(p) = part.parse::<u16>() {
            if p == port {
                return true;
            }
        }
    }
    false
}

fn proto_in(spec: &str, proto: &str) -> bool {
    let s = spec.trim().to_ascii_uppercase();
    if s.is_empty() || s == "ANY" {
        return true;
    }
    let target = proto.to_ascii_uppercase();
    s.replace('+', " ")
        .split_whitespace()
        .any(|tok| tok == target)
}

pub fn status_of(fw: Option<&Value>, port: u16, proto: &str) -> &'static str {
    let Some(Value::Object(obj)) = fw else {
        return "Unknown";
    };
    if obj.get("error").map(|v| !v.is_null()).unwrap_or(false) {
        return "Unknown";
    }
    if !obj.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        return "Firewall off";
    }
    let mut allowed = false;
    let mut blocked = false;
    if let Some(Value::Array(rules)) = obj.get("inbound") {
        for r in rules {
            let en = r
                .get("enabled")
                .map(|v| match v {
                    Value::Bool(b) => *b,
                    Value::String(s) => matches!(s.to_ascii_lowercase().as_str(), "yes" | "true" | "1"),
                    Value::Number(n) => n.as_i64() == Some(1),
                    _ => true,
                })
                .unwrap_or(true);
            if !en {
                continue;
            }
            let r_proto = r.get("protocol").and_then(Value::as_str).unwrap_or("any");
            let r_port = match r.get("local_port") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if !proto_in(r_proto, proto) || !port_in(&r_port, port) {
                continue;
            }
            let act = r
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if act.starts_with("block") || act.starts_with("deny") {
                blocked = true;
            } else if act.starts_with("allow") {
                allowed = true;
            }
        }
    }
    if blocked {
        return "Blocked";
    }
    if allowed {
        return "Allowed, not restricted";
    }
    let def = obj
        .get("defaults")
        .and_then(|d| d.get("incoming"))
        .and_then(Value::as_str)
        .unwrap_or("drop")
        .to_ascii_lowercase();
    if def == "allow" || def == "accept" {
        "Allowed, not restricted"
    } else {
        "Not allowed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_firewall_rules() {
        let off = json!({"enabled": false});
        assert_eq!(status_of(Some(&off), 80, "TCP"), "Firewall off");
        let on = json!({
            "enabled": true,
            "defaults": {"incoming": "deny"},
            "inbound": [
                {"enabled": "Yes", "protocol": "TCP", "local_port": "80,443", "action": "allow"},
                {"enabled": "Yes", "protocol": "TCP", "local_port": "443", "action": "deny"}
            ]
        });
        assert_eq!(status_of(Some(&on), 80, "TCP"), "Allowed, not restricted");
        assert_eq!(status_of(Some(&on), 443, "TCP"), "Blocked");
        assert_eq!(status_of(Some(&on), 22, "TCP"), "Not allowed");
        assert_eq!(status_of(None, 22, "TCP"), "Unknown");
    }

    fn script(name: &str, body: &str) -> (std::path::PathBuf, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nfua-resmon-fw-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("fw");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, path.to_string_lossy().into_owned())
    }

    #[test]
    fn test_read_with_good_bad_missing_and_hung_helper() {
        let (d1, ok) = script("ok", r#"echo '{"enabled": true, "inbound": []}'"#);
        assert_eq!(read_with(&ok, Duration::from_secs(5))["enabled"], json!(true));

        let (d2, junk) = script("junk", "echo 'not json'; exit 3");
        assert!(read_with(&junk, Duration::from_secs(5))["error"].as_str().unwrap().contains("JSON"));

        let missing = read_with("/nonexistent/nfua-firewall-standin", Duration::from_secs(1));
        assert!(missing["error"].as_str().unwrap().contains("OSError"));

        // A hung helper is stopped at the deadline instead of blocking forever.
        let (d3, hung) = script("hung", "exec sleep 30");
        let t0 = Instant::now();
        let v = read_with(&hung, Duration::from_millis(300));
        assert!(v["error"].as_str().unwrap().contains("timeout"));
        assert!(t0.elapsed() < Duration::from_secs(5));

        // Malformed rule shapes never panic and read as "Unknown" / default.
        assert_eq!(status_of(Some(&json!([])), 80, "TCP"), "Unknown");
        assert_eq!(status_of(Some(&json!({"error": "x"})), 80, "TCP"), "Unknown");
        let odd = json!({"enabled": true, "inbound": [1, null, {"local_port": 99999}], "defaults": 5});
        assert_eq!(status_of(Some(&odd), 80, "UDP"), "Not allowed");
        assert!(port_in("70-90", 80) && !port_in("90-70", 80) && !port_in("a-b,", 80));

        for d in [d1, d2, d3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
