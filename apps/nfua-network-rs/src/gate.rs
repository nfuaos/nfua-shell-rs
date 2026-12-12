//! Read-only & automation safety gate matching `nfua_network/gate.py`.
//!
//! - `gate()` returns `None` when this process may write to NetworkManager / proxy,
//!   or `Some(reason)` when changes are refused (read-only mode, test harness without
//!   a private stand-in bus, or automation session).
//! - `real_bus_refused()` refuses even reading the real system bus inside a test harness.

use std::collections::HashMap;
use std::env;
use std::fs;

pub const AUTOMATION_GATE: &str = "Started from an automation session: Network Settings only shows the network here. To change something, open Network Settings from the Start menu, the taskbar or the Run box.";
pub const HARNESS_GATE: &str =
    "inside a test harness only the stand-in NetworkManager may be changed";
pub const READONLY_GATE: &str = "read-only mode ($NFUA_NETWORK_READONLY): nothing is changed";

fn has_nonempty(map: &HashMap<String, String>, key: &str) -> bool {
    map.get(key).map(|v| !v.is_empty()).unwrap_or(false)
}

fn current_env_map() -> HashMap<String, String> {
    env::vars().collect()
}

pub fn in_harness_env(env_map: &HashMap<String, String>) -> bool {
    has_nonempty(env_map, "NFUA_HARNESS")
        || has_nonempty(env_map, "NFUA_HIDDEN_DISPLAY")
        || has_nonempty(env_map, "NFUA_COMMON_RESTART_TEST")
}

pub fn in_harness() -> bool {
    in_harness_env(&current_env_map())
}

/// True only when `$NFUA_NETWORK_TEST_BUS=1` AND `$DBUS_SYSTEM_BUS_ADDRESS` points
/// inside `$W/` (length > 4).
pub fn test_bus_env(env_map: &HashMap<String, String>) -> bool {
    let flag = env_map
        .get("NFUA_NETWORK_TEST_BUS")
        .map(|s| s == "1")
        .unwrap_or(false);
    let w = env_map.get("W").map(|s| s.as_str()).unwrap_or("");
    let addr = env_map
        .get("DBUS_SYSTEM_BUS_ADDRESS")
        .map(|s| s.as_str())
        .unwrap_or("");
    flag && w.len() > 4 && addr.contains(&format!("path={w}/"))
}

pub fn test_bus() -> bool {
    test_bus_env(&current_env_map())
}

/// Agent-session or vendor-agent key (hashed prefixes, see `agent_gate`) or `NFUA_AUTOMATION`.
fn is_automation_var(key: &str) -> bool {
    nfua_common_rs::agent_gate::is_secret_env_key(key.as_bytes()) || key == "NFUA_AUTOMATION"
}

fn is_automation_pair(key: &str, value: &str) -> bool {
    (!value.is_empty() && is_automation_var(key))
        || nfua_common_rs::agent_gate::is_agent_env_pair(key.as_bytes(), value.as_bytes())
}

pub fn automation_in_env(env_map: &HashMap<String, String>) -> bool {
    env_map.iter().any(|(k, v)| is_automation_pair(k, v))
}

fn read_proc_ppid(pid: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("PPid:") {
            return rest.trim().parse::<u32>().ok();
        }
    }
    None
}

fn proc_has_automation_env(pid: u32) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(entry) {
            if let Some((k, v)) = s.split_once('=') {
                if is_automation_pair(k, v) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn automation_in_tree() -> bool {
    let mut pid = std::process::id();
    for _ in 0..32 {
        if pid <= 1 {
            break;
        }
        if proc_has_automation_env(pid) {
            return true;
        }
        match read_proc_ppid(pid) {
            Some(ppid) if ppid != pid && ppid > 1 => pid = ppid,
            _ => break,
        }
    }
    false
}

pub fn gate_with_env(env_map: &HashMap<String, String>, check_parents: bool) -> Option<String> {
    if test_bus_env(env_map) {
        return None;
    }
    if has_nonempty(env_map, "NFUA_NETWORK_READONLY") {
        return Some(READONLY_GATE.to_string());
    }
    if in_harness_env(env_map) {
        return Some(HARNESS_GATE.to_string());
    }
    if automation_in_env(env_map) || (check_parents && automation_in_tree()) {
        return Some(AUTOMATION_GATE.to_string());
    }
    None
}

pub fn gate() -> Option<String> {
    gate_with_env(&current_env_map(), true)
}

pub fn real_bus_refused_env(env_map: &HashMap<String, String>) -> Option<String> {
    if in_harness_env(env_map) && !test_bus_env(env_map) {
        return Some(
            "inside a test harness the real NetworkManager is never asked (not even read)"
                .to_string(),
        );
    }
    None
}

pub fn real_bus_refused() -> Option<String> {
    real_bus_refused_env(&current_env_map())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gate_readonly_and_harness_and_test_bus() {
        let mut e = HashMap::new();
        assert_eq!(gate_with_env(&e, false), None);

        e.insert("NFUA_NETWORK_READONLY".into(), "1".into());
        assert_eq!(gate_with_env(&e, false).as_deref(), Some(READONLY_GATE));

        e.clear();
        e.insert("NFUA_HARNESS".into(), "1".into());
        assert_eq!(gate_with_env(&e, false).as_deref(), Some(HARNESS_GATE));
        assert!(real_bus_refused_env(&e).is_some());

        e.insert("NFUA_NETWORK_TEST_BUS".into(), "1".into());
        e.insert("W".into(), "/tmp/testdir".into());
        e.insert(
            "DBUS_SYSTEM_BUS_ADDRESS".into(),
            "unix:path=/tmp/testdir/bus".into(),
        );
        assert_eq!(gate_with_env(&e, false), None);
        assert_eq!(real_bus_refused_env(&e), None);
    }

    #[test]
    fn test_gate_automation_env() {
        let mut e = HashMap::new();
        e.insert("CLAUDECODE".into(), "1".into());
        assert_eq!(gate_with_env(&e, false).as_deref(), Some(AUTOMATION_GATE));
    }
}
