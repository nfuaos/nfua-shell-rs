//! Shared Folders (`fsmgmt.msc`), read-only: Shares, Sessions, Open Files.
//!
//! Reads `testparm -s`, `net usershare info`, and queries `io.github.nfuaos.Sharing1`
//! `GetSessions` over the system D-Bus (via `zbus::blocking`). Always run on a worker thread.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::snapins;

pub const SHARE_TYPE: &str = "SMB";

const SHARING_BUS_NAME: &str = "io.github.nfuaos.Sharing1";
const SHARING_OBJ_PATH: &str = "/io/github/nfuaos/Sharing1";
const SHARING_IFACE: &str = "io.github.nfuaos.Sharing1";

#[derive(Debug, Clone)]
pub struct Share {
    pub name: String,
    pub path: String,
    pub comment: String,
    pub is_printer: bool,
    pub user_share: bool,
    pub connections: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub user: String,
    pub computer: String,
    #[allow(dead_code)]
    pub kind: String,
    pub open_files: usize,
    pub connected: String,
    pub guest: String,
}

#[derive(Debug, Clone)]
pub struct OpenFileRow {
    pub path: String,
    pub by: String,
    #[allow(dead_code)]
    pub kind: String,
    pub locks: usize,
    pub mode: String,
}

#[derive(Debug, Clone)]
pub struct SharesSnapshot {
    #[cfg_attr(not(test), allow(dead_code))]
    pub installed: bool,
    pub running: bool,
    pub usershares_note: String,
    pub shares: Vec<Share>,
    pub sessions: Vec<SessionRow>,
    pub open_files: Vec<OpenFileRow>,
    pub why: String,
}

fn find_samba_exe(name: &str) -> Option<PathBuf> {
    if let Some(dir) = snapins::env_var("SAMBA_BIN") {
        let p = PathBuf::from(dir).join(name);
        return p.exists().then_some(p);
    }
    for base in ["/usr/bin", "/usr/sbin", "/bin", "/sbin"] {
        let p = Path::new(base).join(name);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn run_samba_cmd(exe: &Path, args: &[&str]) -> Option<(String, String)> {
    let out = Command::new(exe)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    Some((
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn smbd_running() -> bool {
    if let Some(v) = snapins::env_var("SMBD_RUNNING") {
        return v == "1";
    }
    let Ok(rd) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            if comm.trim() == "smbd" {
                return true;
            }
        }
    }
    false
}

fn parse_ini(text: &str) -> Vec<(String, HashMap<String, String>)> {
    let mut out: Vec<(String, HashMap<String, String>)> = Vec::new();
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
            continue;
        }
        if s.starts_with('[') && s.ends_with(']') && s.len() >= 2 {
            out.push((s[1..s.len() - 1].to_string(), HashMap::new()));
        } else if let Some((_, kv)) = out.last_mut() {
            if let Some((k, v)) = s.split_once('=') {
                kv.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
    }
    out
}

fn ask_sharing_service_dbus() -> Option<Value> {
    let conn = zbus::blocking::Connection::system().ok()?;
    let reply = conn
        .call_method(
            Some(SHARING_BUS_NAME),
            SHARING_OBJ_PATH,
            Some(SHARING_IFACE),
            "GetSessions",
            &(),
        )
        .ok()?;
    let json_text: String = reply.body().deserialize().ok()?;
    serde_json::from_str(&json_text).ok()
}

impl SharesSnapshot {
    pub fn load() -> Self {
        let testparm = find_samba_exe("testparm");
        let net = find_samba_exe("net");
        let installed = testparm.is_some() && net.is_some();
        let running = smbd_running();
        let mut usershares_note = String::new();
        let mut shares = Vec::new();

        if installed {
            if let Some(ref tp) = testparm {
                if let Some((stdout, _)) = run_samba_cmd(tp, &["-s"]) {
                    for (name, kv) in parse_ini(&stdout) {
                        if name.eq_ignore_ascii_case("global") {
                            continue;
                        }
                        let printable = kv
                            .get("printable")
                            .map(|v| {
                                matches!(v.to_ascii_lowercase().as_str(), "yes" | "true" | "1")
                            })
                            .unwrap_or(false);
                        shares.push(Share {
                            name,
                            path: kv.get("path").cloned().unwrap_or_default(),
                            comment: kv.get("comment").cloned().unwrap_or_default(),
                            is_printer: printable,
                            user_share: false,
                            connections: None,
                        });
                    }
                }
            }
            if let Some(ref net_exe) = net {
                if let Some((stdout, stderr)) = run_samba_cmd(net_exe, &["usershare", "info"]) {
                    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
                    if combined.contains("disabled") {
                        usershares_note =
                            "Folder sharing for users is off (usershare max shares = 0)."
                                .to_string();
                    }
                    for (name, kv) in parse_ini(&stdout) {
                        shares.push(Share {
                            name,
                            path: kv.get("path").cloned().unwrap_or_default(),
                            comment: kv.get("comment").cloned().unwrap_or_default(),
                            is_printer: false,
                            user_share: true,
                            connections: None,
                        });
                    }
                }
            }
        }

        let (raw, sessions, open_files, why) = load_status(installed, running);
        if let Some(ref data) = raw {
            let mut tcons: HashMap<String, usize> = HashMap::new();
            if let Some(map) = data.get("tcons").and_then(|v| v.as_object()) {
                for entry in map.values() {
                    if let Some(svc) = entry.get("service").and_then(|v| v.as_str()) {
                        *tcons.entry(svc.to_string()).or_insert(0) += 1;
                    }
                }
            }
            for sh in &mut shares {
                sh.connections = Some(tcons.get(&sh.name).copied().unwrap_or(0));
            }
        }

        shares.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));

        Self {
            installed,
            running,
            usershares_note,
            shares,
            sessions,
            open_files,
            why,
        }
    }

    pub fn share(&self, name: &str) -> Option<&Share> {
        self.shares.iter().find(|s| s.name == name)
    }
}

fn load_status(
    installed: bool,
    running: bool,
) -> (Option<Value>, Vec<SessionRow>, Vec<OpenFileRow>, String) {
    if !installed {
        return (
            None,
            Vec::new(),
            Vec::new(),
            "Samba (the file sharing server) isn't installed.".to_string(),
        );
    }
    if !running {
        return (
            None,
            Vec::new(),
            Vec::new(),
            "The Server service (smbd) isn't running.".to_string(),
        );
    }
    let data = if let Some(fx) = snapins::env_var("SESSIONS_FIXTURE") {
        if fx == "none" {
            None
        } else {
            fs::read_to_string(&fx)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        }
    } else {
        ask_sharing_service_dbus()
    };

    let Some(data) = data else {
        return (
            None,
            Vec::new(),
            Vec::new(),
            "Only an administrator can see who is connected (smbstatus needs root), and the sharing service doesn't offer it yet."
                .to_string(),
        );
    };

    let mut sessions = Vec::new();
    if let Some(map) = data.get("sessions").and_then(|v| v.as_object()) {
        for s in map.values() {
            let user = s
                .get("username")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let computer = s
                .get("remote_machine")
                .and_then(|v| v.as_str())
                .filter(|x| !x.is_empty())
                .or_else(|| s.get("hostname").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            let connected = s
                .get("session_dialect")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let guest = if s
                .get("auth_session_info")
                .and_then(|a| a.get("guest"))
                .and_then(|g| g.as_bool())
                .unwrap_or(false)
            {
                "Yes"
            } else {
                "No"
            };
            let id = s
                .get("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            sessions.push(SessionRow {
                id,
                user,
                computer,
                kind: SHARE_TYPE.to_string(),
                open_files: 0,
                connected,
                guest: guest.to_string(),
            });
        }
    }

    let mut open_files = Vec::new();
    if let Some(map) = data.get("open_files").and_then(|v| v.as_object()) {
        for (key_path, f) in map {
            let opens = f.get("opens").and_then(|v| v.as_object());
            let mut who = BTreeSet::new();
            let mut all_read_only = true;
            if let Some(omap) = opens {
                if omap.is_empty() {
                    all_read_only = false;
                }
                for o in omap.values() {
                    if let Some(uid_val) = o.get("uid") {
                        let s = match uid_val {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => String::new(),
                        };
                        if !s.is_empty() {
                            who.insert(s);
                        }
                    }
                    let am = o.get("access_mask").and_then(|v| v.as_object());
                    let has_read = am
                        .and_then(|m| m.get("READ_DATA"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let has_write = am
                        .and_then(|m| m.get("WRITE_DATA"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !has_read || has_write {
                        all_read_only = false;
                    }
                }
            } else {
                all_read_only = false;
            }

            let full_path = if let Some(fname) = f.get("filename").and_then(|v| v.as_str()) {
                let svc_path = f.get("service_path").and_then(|v| v.as_str()).unwrap_or("");
                if svc_path.is_empty() {
                    fname.to_string()
                } else {
                    Path::new(svc_path)
                        .join(fname)
                        .to_string_lossy()
                        .into_owned()
                }
            } else {
                key_path.clone()
            };

            let locks = f
                .get("locks")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            open_files.push(OpenFileRow {
                path: full_path,
                by: who.into_iter().collect::<Vec<_>>().join(", "),
                kind: SHARE_TYPE.to_string(),
                locks,
                mode: if all_read_only {
                    "Read".to_string()
                } else {
                    "Write + Read".to_string()
                },
            });
        }
    }

    for s in &mut sessions {
        if !s.user.is_empty() {
            s.open_files = open_files
                .iter()
                .filter(|f| f.by.contains(&s.user))
                .count();
        }
    }

    (Some(data), sessions, open_files, String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ini_survives_garbage() {
        assert!(parse_ini("").is_empty());
        assert!(parse_ini("key=value before any section\n[\n]\n").is_empty());
        let s = parse_ini("[]\n[a]\n=\nNoEquals\n Path = /x = y \n[ü]\nk=\u{fffd}\n");
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].0, "");
        assert_eq!(s[1].1.get("path").map(String::as_str), Some("/x = y"));
        assert_eq!(s[1].1.get("").map(String::as_str), Some(""));
        assert_eq!(s[2].0, "ü");
    }
}
