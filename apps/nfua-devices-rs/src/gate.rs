//! Safety gate enforcing the NFUA full-control rule:
//! - User clicks in a desktop session may change Bluetooth, USB storage, CUPS, and printing units.
//! - Agent / automation sessions (marker env vars in this process or any ancestor) are read-only.
//! - Test harnesses may mutate stand-ins only, never real system services.
//! - `$NFUA_DEVICES_READONLY` forces read-only mode.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Agent-session, vendor-agent or tool-family key (hashed prefixes, see `agent_gate`).
fn is_automation_key(key: &[u8]) -> bool {
    use nfua_common_rs::agent_gate::{is_family_env_key, is_secret_env_key};
    is_secret_env_key(key) || is_family_env_key(key)
}
const HARNESS_VARS: &[&str] = &[
    "NFUA_HARNESS",
    "NFUA_COMMON_RESTART_TEST",
    "NFUA_HIDDEN_DISPLAY",
    "NFUA_TEST_NO_ROOT",
];

fn has_automation_key_in_env() -> bool {
    env::vars_os().any(|(k, v)| {
        if v.is_empty() {
            return false;
        }
        is_automation_key(k.as_encoded_bytes())
            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_encoded_bytes(), v.as_encoded_bytes())
    })
}

fn has_automation_key_in_raw(raw: &[u8]) -> bool {
    for entry in raw.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        if let Some(eq) = entry.iter().position(|&b| b == b'=') {
            if eq + 1 >= entry.len() {
                continue;
            }
            if is_automation_key(&entry[..eq])
                || nfua_common_rs::agent_gate::is_agent_env_pair(&entry[..eq], &entry[eq + 1..])
            {
                return true;
            }
        }
    }
    false
}

/// Returns `"pid (name)"` of the first process (self or ancestor) carrying an automation marker,
/// or `None` if clean. Fails closed on unreadable or malformed own-user `/proc` entries.
pub fn automation_in_chain(start_pid: Option<u32>, proc_root: &Path) -> Option<String> {
    let mut pid = match start_pid {
        None => {
            if has_automation_key_in_env() {
                return Some(format!("{} (this process)", std::process::id()));
            }
            // SAFETY: `getppid` is always safe and returns the parent PID.
            let ppid = unsafe { libc::getppid() };
            if ppid <= 0 {
                return Some(format!("{ppid} (invalid ppid)"));
            }
            ppid as u32
        }
        Some(0) => return Some("0 (invalid pid)".to_string()),
        Some(p) => p,
    };

    // SAFETY: `geteuid` is always safe.
    let uid = unsafe { libc::geteuid() };
    let mut seen: HashSet<u32> = HashSet::new();

    while pid > 1 {
        if seen.contains(&pid) || seen.len() >= 64 {
            return Some(format!("{pid} (unreadable process tree)"));
        }
        seen.insert(pid);

        let base = proc_root.join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(raw) => {
                if has_automation_key_in_raw(&raw) {
                    let comm = fs::read_to_string(base.join("comm"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "?".to_string());
                    return Some(format!("{pid} ({comm})"));
                }
            }
            Err(_) => {
                if uid != 0 && is_user_systemd(&base) {
                    return None;
                }
                match fs::metadata(&base) {
                    Ok(meta) => {
                        if uid == 0 || meta.uid() == uid {
                            return Some(format!("{pid} (unreadable environ)"));
                        }
                    }
                    Err(_) => return Some(format!("{pid} (unreadable environ)")),
                }
            }
        }

        let stat = match fs::read_to_string(base.join("stat")) {
            Ok(s) => s,
            Err(_) => return Some(format!("{pid} (unreadable stat)")),
        };
        let Some((_, after)) = stat.rsplit_once(')') else {
            return Some(format!("{pid} (unreadable stat)"));
        };
        let ppid = match after
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<i64>().ok())
        {
            Some(v) if v > 0 => v as u32,
            _ => return Some(format!("{pid} (invalid ppid)")),
        };
        pid = ppid;
    }

    None
}

fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read_to_string(base.join("stat")) else {
        return false;
    };
    let Some((comm_part, after)) = stat.rsplit_once(')') else {
        return false;
    };
    let comm = comm_part.split_once('(').map(|(_, c)| c).unwrap_or("");
    let ppid = after
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    if ppid != 1 || comm != "systemd" {
        return false;
    }
    let Ok(cmd) = fs::read(base.join("cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
    args.len() >= 2
        && (args[0] == b"/usr/lib/systemd/systemd" || args[0] == b"/lib/systemd/systemd")
        && args[1] == b"--user"
}

/// True when running inside a test harness environment.
pub fn in_harness() -> bool {
    HARNESS_VARS
        .iter()
        .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

/// Check whether this process is allowed to mutate the target (`fake == true` means stand-in).
/// Returns `None` when allowed, or a user-facing refusal sentence.
pub fn check(fake: bool) -> Option<String> {
    if env::var("NFUA_DEVICES_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("read-only mode ($NFUA_DEVICES_READONLY): nothing is changed".to_string());
    }
    if fake {
        if in_harness() {
            return None;
        }
        return Some("stand-ins may only be mutated inside a test harness".to_string());
    }
    if let Some(who) = automation_in_chain(None, Path::new("/proc")) {
        return Some(format!(
            "started from an agent session (agent-session variables in process {who}): this window \
             only shows devices there; open Devices and Printers from the desktop to change something"
        ));
    }
    if in_harness() {
        return Some("inside a test harness only stand-ins may be changed".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = env::temp_dir().join(format!("nfua-devices-gate-{tag}-{}-{ns}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_fake_requires_harness_and_respects_readonly() {
        static GATE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = GATE_ENV_LOCK.lock().unwrap();
        let prev_ro = env::var_os("NFUA_DEVICES_READONLY");
        let prev_h = env::var_os("NFUA_HARNESS");

        env::remove_var("NFUA_DEVICES_READONLY");
        env::remove_var("NFUA_HARNESS");
        assert!(check(true).is_some(), "stand-in outside harness must be rejected");

        env::set_var("NFUA_HARNESS", "1");
        assert_eq!(check(true), None);
        assert!(check(false).is_some());

        env::set_var("NFUA_DEVICES_READONLY", "1");
        assert!(check(true).is_some(), "readonly must block even fake stand-ins");

        if let Some(v) = prev_ro {
            env::set_var("NFUA_DEVICES_READONLY", v);
        } else {
            env::remove_var("NFUA_DEVICES_READONLY");
        }
        if let Some(v) = prev_h {
            env::set_var("NFUA_HARNESS", v);
        } else {
            env::remove_var("NFUA_HARNESS");
        }
    }

    #[test]
    fn test_automation_in_chain_detects_parent_env() {
        let proc = tmp_dir("chain");
        let p10 = proc.join("10");
        let p20 = proc.join("20");
        fs::create_dir_all(&p10).unwrap();
        fs::create_dir_all(&p20).unwrap();
        fs::write(p20.join("environ"), b"PATH=/usr/bin\0HOME=/tmp\0").unwrap();
        fs::write(p20.join("comm"), b"child\n").unwrap();
        fs::write(p20.join("stat"), b"20 (child) S 10 10 10\n").unwrap();

        fs::write(p10.join("environ"), b"CLAUDECODE=1\0PATH=/usr/bin\0").unwrap();
        fs::write(p10.join("comm"), b"agent\n").unwrap();
        fs::write(p10.join("stat"), b"10 (agent) S 1 1 1\n").unwrap();

        let hit = automation_in_chain(Some(20), &proc);
        assert_eq!(hit.as_deref(), Some("10 (agent)"));
        let _ = fs::remove_dir_all(&proc);
    }

    #[test]
    fn test_automation_in_chain_clean_tree() {
        let proc = tmp_dir("clean");
        let p20 = proc.join("20");
        fs::create_dir_all(&p20).unwrap();
        fs::write(p20.join("environ"), b"PATH=/usr/bin\0HOME=/tmp\0").unwrap();
        fs::write(p20.join("comm"), b"desktop\n").unwrap();
        fs::write(p20.join("stat"), b"20 (desktop) S 1 1 1\n").unwrap();

        assert_eq!(automation_in_chain(Some(20), &proc), None);
        let _ = fs::remove_dir_all(&proc);
    }

    #[test]
    fn test_automation_in_chain_fails_closed_on_missing_stat() {
        let proc = tmp_dir("failclosed");
        let p20 = proc.join("20");
        fs::create_dir_all(&p20).unwrap();
        fs::write(p20.join("environ"), b"PATH=/usr/bin\0").unwrap();
        assert!(automation_in_chain(Some(20), &proc).is_some());
        let _ = fs::remove_dir_all(&proc);
    }

    #[test]
    fn test_automation_in_chain_stops_cleanly_at_user_systemd() {
        use std::os::unix::fs::PermissionsExt;
        let proc = tmp_dir("user-systemd");
        let p20 = proc.join("20");
        let p10 = proc.join("10");
        fs::create_dir_all(&p20).unwrap();
        fs::create_dir_all(&p10).unwrap();
        fs::write(p20.join("environ"), b"PATH=/usr/bin\0").unwrap();
        fs::write(p20.join("stat"), b"20 (nfua-devices) S 10 10 10\n").unwrap();

        fs::write(p10.join("stat"), b"10 (systemd) S 1 10 10\n").unwrap();
        fs::write(p10.join("cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        let sd_env = p10.join("environ");
        fs::write(&sd_env, b"PATH=/usr/bin\0").unwrap();
        fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(automation_in_chain(Some(20), &proc), None);

        // Non-systemd unreadable ancestor still fails closed
        fs::write(p10.join("stat"), b"10 (sh) S 1 10 10\n").unwrap();
        fs::write(p10.join("cmdline"), b"/bin/sh\0").unwrap();
        assert!(automation_in_chain(Some(20), &proc).is_some());

        let _ = fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&proc);
    }
}
