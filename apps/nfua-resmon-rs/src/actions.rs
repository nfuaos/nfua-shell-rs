//! Safe process actions (End, End Process Tree, Suspend, Resume) matching
//! `nfua_resmon/actions.py`: PID + start-time verification, automation gate,
//! test stand-in fence, hard blocks, and protected-process warnings.

use std::collections::HashMap;
use std::env;
use std::path::Path;

use nfua_common_rs::protected::{self, Protection};
use serde_json::{json, Value};

use crate::details;
use crate::procfs;
use crate::sampler::Proc;

pub const AUTOMATION_GATE: &str =
    "Started from an automation session (agent-session variables): Resource Monitor only shows \
     here. To end, suspend or resume a process, open Resource Monitor yourself.";
const STANDIN_MARK: &[u8] = b"NFUA_RESMON_STANDIN=";
const COMM_LEN: usize = 15;

const SUSPEND_BLOCKED_NAMES: &[&str] = &[
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "nfua-taskbar",
    "nfua-desktop",
    "nfua-lockscreen",
    "nfua-polkit-agent",
    "nfua-actioncenter",
    "nfua-alttab",
    "nfua-cad",
    "nfua-clipboard",
    "nfua-edge-grab",
    "nfua-filedialog",
    "nfua-greeter",
    "nfua-keys",
    "nfua-keys-watch",
    "nfua-osd",
    "nfua-power",
    "nfua-scroll",
    "nfua-scroll-watch",
    "nfua-search",
    "nfua-startmenu",
    "nfua-tray",
    "nfua-window-memory",
    "nfua-overlay",
    "nfua-dictate",
    "nfua-voice",
    "nfua-session",
    "nfua-shell",
    "xfwm4",
    "xfce4-session",
    "xfsettingsd",
    "xfdesktop",
    "xfce4-panel",
    "mate-polkit",
    "polkitd",
    "gnome-keyring-daemon",
    "xdg-desktop-portal",
    "at-spi-bus-launcher",
];

pub fn in_harness() -> bool {
    ["NFUA_HIDDEN_DISPLAY", "NFUA_COMMON_RESTART_TEST", "NFUA_RESMON_TEST"]
        .iter()
        .any(|k| env::var_os(k).map(|v| !v.is_empty()).unwrap_or(false))
}

pub fn gate() -> Option<String> {
    if env::vars_os().any(|(k, v)| {
        (!v.is_empty() && nfua_common_rs::agent_gate::is_secret_env_key(k.as_encoded_bytes()))
            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_encoded_bytes(), v.as_encoded_bytes())
    }) {
        return Some(AUTOMATION_GATE.to_string());
    }
    if env::var_os("NFUA_RESMON_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_RESMON_READONLY): nothing is changed.".to_string());
    }
    None
}

#[derive(Debug, Clone)]
pub struct ProcIdentity {
    pub start: u64,
    pub comm: String,
    pub argv: Vec<String>,
    pub flags: u64,
}

pub fn identity(pid: u32, root: &Path) -> Option<ProcIdentity> {
    let base = root.join(pid.to_string());
    let st = procfs::read_small(&base.join("stat"), 4096).and_then(|b| procfs::parse_stat(&b))?;
    let argv = procfs::read_small(&base.join("cmdline"), 32768)
        .map(|b| procfs::parse_cmdline(&b))
        .unwrap_or_default();
    Some(ProcIdentity {
        start: st.start,
        comm: st.comm,
        argv,
        flags: st.flags,
    })
}

pub fn is_standin(pid: u32, root: &Path) -> bool {
    let Some(b) = procfs::read_all(&root.join(pid.to_string()).join("environ")) else {
        return false;
    };
    b.split(|&c| c == 0).any(|e| e.starts_with(STANDIN_MARK))
}

fn matches_name_set(comm: &str, argv: &[String], names: &[&str]) -> bool {
    if names
        .iter()
        .any(|&n| comm == n || (n.len() > COMM_LEN && &n[..COMM_LEN] == comm))
    {
        return true;
    }
    if let Some(a0) = argv.first() {
        let base0 = Path::new(a0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if names.contains(&base0) {
            return true;
        }
        if base0.starts_with("python") && argv.len() > 1 {
            if argv[1] == "-m" && argv.len() > 2 {
                let mod_name = argv[2]
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .replace('_', "-");
                if names.iter().any(|&n| n == mod_name) {
                    return true;
                }
            } else if !argv[1].starts_with('-') {
                let p = Path::new(&argv[1]);
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let folder = p
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if names.contains(&stem) || names.contains(&folder) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn protected_reason(pid: u32, comm: &str, argv: &[String]) -> Option<String> {
    if protected::classify_by_names(pid, comm, argv) != Protection::None {
        return Some(format!(
            "{comm} is a part of the running session or the system. Ending it can close your \
             programs, sign you out or leave the desktop unusable."
        ));
    }
    if pid == std::process::id() {
        return Some("This is Resource Monitor itself.".to_string());
    }
    None
}

pub fn suspend_block_reason(pid: u32, comm: &str, argv: &[String]) -> Option<String> {
    if pid == std::process::id() {
        return Some(
            "Resource Monitor cannot suspend itself (it would freeze and could not be resumed)."
                .to_string(),
        );
    }
    let label = if comm.is_empty() { "Process" } else { comm };
    if protected::classify_by_names(pid, comm, argv) != Protection::None {
        return Some(format!("{label} is a session-critical process and cannot be suspended."));
    }
    if matches_name_set(comm, argv, SUSPEND_BLOCKED_NAMES) {
        return Some(format!(
            "{label} is a desktop shell or audio daemon and cannot be suspended."
        ));
    }
    None
}

pub fn hard_block(
    pid: u32,
    flags: u64,
    action: Option<&str>,
    comm: &str,
    argv: &[String],
) -> Option<String> {
    if pid == 1 {
        return Some("Process 1 starts and keeps the whole system: it cannot be ended.".into());
    }
    if (flags & procfs::PF_KTHREAD) != 0 {
        return Some("Kernel threads are part of the kernel: they cannot be ended.".into());
    }
    if action == Some("suspend") {
        return suspend_block_reason(pid, comm, argv);
    }
    None
}

pub fn check(
    pid: u32,
    start: Option<u64>,
    root: &Path,
    action: Option<&str>,
) -> Result<(String, Vec<String>, Option<String>), String> {
    if let Some(why) = gate() {
        return Err(why);
    }
    let ident = identity(pid, root).ok_or_else(|| format!("Process {pid} has already ended."))?;
    if let Some(expected) = start {
        if ident.start != expected {
            return Err(format!(
                "Process {pid} has ended; its number now belongs to another program ({}).",
                ident.comm
            ));
        }
    }
    if let Some(hb) = hard_block(pid, ident.flags, action, &ident.comm, &ident.argv) {
        return Err(hb);
    }
    if in_harness() && !is_standin(pid, root) {
        return Err(format!(
            "Inside a test harness only the test's own stand-in processes may be signalled \
             (process {pid} is not one)."
        ));
    }
    let warn = protected_reason(pid, &ident.comm, &ident.argv);
    Ok((ident.comm, ident.argv, warn))
}

pub fn plan(action: &str, pid: u32, start: Option<u64>, procs: Option<&HashMap<u32, Proc>>) -> Value {
    let root = procfs::proc_root();
    let Some(ident) = identity(pid, &root) else {
        return json!({
            "action": action,
            "pid": pid,
            "ok": false,
            "why": "no such process"
        });
    };
    let mut targets = vec![pid];
    if action == "end-tree" {
        if let Some(map) = procs {
            let mut kids = details::children(map, pid);
            kids.push(pid);
            targets = kids;
        }
    }
    let hb = hard_block(pid, ident.flags, Some(action), &ident.comm, &ident.argv);
    let sig_desc = match action {
        "end" | "end-tree" => Some("SIGTERM, then SIGKILL after 2 s"),
        "suspend" => Some("SIGSTOP"),
        "resume" => Some("SIGCONT"),
        _ => None,
    };
    let mut ok = hb.is_none();
    let mut why: Option<&str> = None;
    if let Some(expected) = start {
        if ident.start != expected {
            ok = false;
            why = Some("the pid belongs to another program now");
        }
    }
    let mut obj = json!({
        "action": action,
        "pid": pid,
        "image": ident.comm,
        "targets": targets,
        "signal": sig_desc,
        "hard_block": hb,
        "warning": protected_reason(pid, &ident.comm, &ident.argv),
        "gate": gate(),
        "ok": ok,
    });
    if let Some(w) = why {
        obj["why"] = json!(w);
    }
    obj
}

pub fn send(pid: u32, sig: libc::c_int, start: Option<u64>, root: &Path) -> Result<String, String> {
    let action = if sig == libc::SIGSTOP {
        Some("suspend")
    } else {
        None
    };
    check(pid, start, root, action)?;
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc == 0 {
        return Ok(String::new());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(format!("Process {pid} has already ended.")),
        Some(libc::EPERM) => Ok(format!("Access denied: process {pid} belongs to another user.")),
        _ => Ok(format!("Signal failed for process {pid}: {err}")),
    }
}

pub fn end(pid: u32, start: Option<u64>, root: &Path) -> Result<String, String> {
    send(pid, libc::SIGTERM, start, root)
}

pub fn kill(pid: u32, start: Option<u64>, root: &Path) -> Result<String, String> {
    send(pid, libc::SIGKILL, start, root)
}

pub fn suspend(pid: u32, start: Option<u64>, root: &Path) -> Result<String, String> {
    send(pid, libc::SIGSTOP, start, root)
}

pub fn resume(pid: u32, start: Option<u64>, root: &Path) -> Result<String, String> {
    send(pid, libc::SIGCONT, start, root)
}

pub fn alive(pid: u32, start: u64, root: &Path) -> bool {
    let Some(ident) = identity(pid, root) else {
        return false;
    };
    if ident.start != start {
        return false;
    }
    procfs::read_small(&root.join(pid.to_string()).join("stat"), 4096)
        .and_then(|b| procfs::parse_stat(&b))
        .map(|s| !matches!(s.state, 'Z' | 'X'))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hard_blocks() {
        assert!(hard_block(1, 0, Some("end"), "systemd", &[]).is_some());
        assert!(hard_block(2, procfs::PF_KTHREAD, Some("end"), "kthreadd", &[]).is_some());
        assert!(hard_block(42, 0, Some("suspend"), "pipewire", &[]).is_some());
        assert!(hard_block(42, 0, Some("suspend"), "xfwm4", &[]).is_some());
        assert!(hard_block(std::process::id(), 0, Some("suspend"), "nfua-resmon", &[]).is_some());
        assert!(hard_block(99999, 0, Some("end"), "demo-worker", &[]).is_none());
    }
}
