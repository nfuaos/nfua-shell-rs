//! Read-only firewall status reader for Listening Ports (`nfua-firewall --list --json`).

use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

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

pub fn read() -> Value {
    let Some(cmd) = find_firewall_command() else {
        return json!({"error": "the firewall program is not installed"});
    };
    let out = Command::new(&cmd)
        .args(["--list", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) => serde_json::from_slice::<Value>(&o.stdout)
            .unwrap_or_else(|_| json!({"error": "the firewall did not answer (JSON)"})),
        Err(_) => json!({"error": "the firewall did not answer (OSError)"}),
    }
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
}
