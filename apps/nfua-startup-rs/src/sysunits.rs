//! System units (`kind = system-unit`) switched through systemd's own D-Bus interface
//! (`org.freedesktop.systemd1.Manager`) via native `zbus::blocking` — never `sudo`.
//!
//! - `interactive = true` sets `ALLOW_INTERACTIVE_AUTHORIZATION` so polkit can prompt.
//! - `interactive = false` (login check) never prompts; returns `SysUnitError::Refused`.
//! - Automation/agent session detection walks `/proc/<pid>/environ` + `PPid` up to PID 1
//!   (fail-closed on unreadable same-UID ancestors or cycles).
//! - Test stand-in bus (`NFUA_STARTUP_SYSTEM_BUS`) is honoured ONLY inside `NFUA_STARTUP_SANDBOX`.

use std::collections::HashSet;
use std::env;
use std::fmt;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use zbus::blocking::connection::Builder as ConnBuilder;
use zbus::blocking::Connection;
use zbus::message::Flags;
use zbus::Message;

pub const BUS_ENV: &str = "NFUA_STARTUP_SYSTEM_BUS";
const NAME: &str = "org.freedesktop.systemd1";
const PATH: &str = "/org/freedesktop/systemd1";
const IFACE: &str = "org.freedesktop.systemd1.Manager";

const DENIED: &[&str] = &[
    "org.freedesktop.DBus.Error.AccessDenied",
    "org.freedesktop.PolicyKit1.Error.NotAuthorized",
    "org.freedesktop.PolicyKit1.Error.Cancelled",
    "org.freedesktop.DBus.Error.AuthFailed",
];
const NEEDS_PROMPT: &str = "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";

#[derive(Debug, Clone)]
pub enum SysUnitError {
    Refused(String),
    Unavailable(String),
    Other(String),
}

impl fmt::Display for SysUnitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(s) | Self::Unavailable(s) | Self::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for SysUnitError {}

pub struct AutomationConfig {
    pub prefixes: Vec<String>,
    pub label: String,
}

/// Built-in plain automation marker prefixes that can never be removed or replaced. The
/// agent-session, vendor-credential and tool-family prefixes are built in too, matched by hash
/// (see [`is_builtin_marker`]).
const BUILTIN_AUTOMATION_PREFIXES: &[&str] = &["NFUA_AUTOMATION"];

/// Built-in hashed marker prefixes (`agent_gate`), by name alone.
fn is_builtin_marker(key: &str) -> bool {
    nfua_common_rs::agent_gate::is_secret_env_key(key.as_bytes())
        || nfua_common_rs::agent_gate::is_family_env_key(key.as_bytes())
}

/// Load automation marker prefixes & label from built-in defaults, `/usr/share/nfua/automation.txt`,
/// `<projects>/nfua-common/nfua_common/data/automation.txt`, and optional `$NFUA_AUTOMATION_FILE`
/// (`$NFUA_AUTOMATION_FILE` may only *extend* markers, never replace built-in/system prefixes).
pub fn load_automation_config(projects_dir: Option<&Path>) -> AutomationConfig {
    let mut prefixes: Vec<String> = BUILTIN_AUTOMATION_PREFIXES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut label = String::new();

    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("/usr/share/nfua/automation.txt")];
    if let Some(p) = projects_dir {
        candidates.push(
            p.join("nfua-common")
                .join("nfua_common")
                .join("data")
                .join("automation.txt"),
        );
    }
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
    }

    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() && !prefixes.iter().any(|x| x == p) {
                        prefixes.push(p.to_string());
                    }
                } else if label.is_empty() {
                    if let Some(rest) = body.strip_prefix("label ") {
                        let l = rest.trim();
                        if !l.is_empty() {
                            label = l.to_string();
                        }
                    }
                }
            }
        }
    }
    if label.is_empty() {
        label = "automation session".into();
    }
    AutomationConfig { prefixes, label }
}

pub fn is_marker_key(key: &str, cfg: &AutomationConfig) -> bool {
    if key == "NFUA_AUTOMATION" || key == nfua_common_rs::agent_gate::READONLY_VAR || is_builtin_marker(key) {
        return true;
    }
    cfg.prefixes.iter().any(|p| key.starts_with(p.as_str()))
}

pub fn in_current_environ(cfg: &AutomationConfig) -> bool {
    env::vars().any(|(k, v)| {
        if k == "NFUA_AUTOMATION" || k == nfua_common_rs::agent_gate::READONLY_VAR {
            !v.is_empty() && v != "0"
        } else {
            is_builtin_marker(&k) || cfg.prefixes.iter().any(|p| k.starts_with(p.as_str()))
        }
    })
}

fn raw_environ_has_marker(raw: &[u8], cfg: &AutomationConfig) -> bool {
    for entry in raw.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = String::from_utf8_lossy(&entry[..eq]);
        let val = &entry[eq + 1..];
        if key == "NFUA_AUTOMATION" || key == nfua_common_rs::agent_gate::READONLY_VAR {
            if !val.is_empty() && val != b"0" {
                return true;
            }
        } else if is_builtin_marker(&key) || cfg.prefixes.iter().any(|p| key.starts_with(p.as_str())) {
            return true;
        }
    }
    false
}

/// True when this process or one of its ancestors carries an agent-session marker,
/// or when the chain cannot be verified (fail-closed).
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

pub fn agent_in_tree(pid_opt: Option<u32>, proc_root: &Path, cfg: &AutomationConfig) -> bool {
    if pid_opt.is_none() && in_current_environ(cfg) {
        return true;
    }
    let mut pid = match pid_opt {
        Some(0) => return true,
        Some(p) => p,
        None => {
            // SAFETY: `getppid` is always safe.
            let ppid = unsafe { libc::getppid() };
            if ppid <= 0 {
                return true;
            }
            ppid as u32
        }
    };
    // SAFETY: `geteuid` is always safe.
    let euid = unsafe { libc::geteuid() };
    let mut seen: HashSet<u32> = HashSet::new();

    while pid > 1 {
        if !seen.insert(pid) || seen.len() >= 128 {
            return true;
        }
        let base = proc_root.join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(raw) => {
                if raw_environ_has_marker(&raw, cfg) {
                    return true;
                }
            }
            Err(_) => {
                if euid == 0 {
                    return true;
                }
                if is_user_systemd(&base) {
                    return false;
                }
                match fs::metadata(&base) {
                    Ok(meta) => {
                        if meta.uid() == euid {
                            return true;
                        }
                    }
                    Err(_) => return true,
                }
            }
        }
        let Ok(status_txt) = fs::read_to_string(base.join("status")) else {
            return true;
        };
        let ppid = status_txt
            .lines()
            .find_map(|l| l.strip_prefix("PPid:"))
            .and_then(|rest| rest.trim().parse::<u32>().ok());
        match ppid {
            Some(p) if p > 0 => pid = p,
            _ => return true,
        }
    }
    false
}

fn validate_standin_bus_addr(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty() || trimmed.contains([';', '\0', '\n', '\r']) {
        return false;
    }
    let Some(rest) = trimmed.strip_prefix("unix:") else {
        return false;
    };
    let Some(sock_str) = rest
        .split(',')
        .find_map(|kv| kv.strip_prefix("path="))
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let sock = Path::new(sock_str);
    if !sock.is_absolute()
        || sock.starts_with("/run/dbus/")
        || sock.starts_with("/var/run/dbus/")
        || (sock.starts_with("/run/user/") && sock.file_name().is_some_and(|n| n == "bus"))
    {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(sock) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return false;
    }
    // SAFETY: `geteuid()` has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } {
        return false;
    }
    let Ok(canon) = fs::canonicalize(sock) else {
        return false;
    };
    !(canon.starts_with("/run/dbus/")
        || canon.starts_with("/var/run/dbus/")
        || (canon.starts_with("/run/user/") && canon.file_name().is_some_and(|n| n == "bus")))
}

pub fn standin_address() -> Option<String> {
    let sandbox = env::var("NFUA_STARTUP_SANDBOX").ok().filter(|s| !s.is_empty())?;
    let _ = sandbox;
    let addr = env::var(BUS_ENV).ok().filter(|s| !s.is_empty())?;
    if !validate_standin_bus_addr(&addr) {
        return None;
    }
    Some(addr)
}

pub fn gate(projects_dir: Option<&Path>) -> Option<String> {
    if standin_address().is_some() {
        return None;
    }
    let cfg = load_automation_config(projects_dir);
    if agent_in_tree(None, Path::new("/proc"), &cfg) {
        return Some(format!(
            "started from an {}: system units are only read here; the user switches them \
             in their own session (the administrator password is asked then)",
            cfg.label
        ));
    }
    None
}

fn connect_bus() -> Result<Connection, SysUnitError> {
    let addr = standin_address();
    let in_sandbox = env::var("NFUA_STARTUP_SANDBOX")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if addr.is_none() && in_sandbox {
        return Err(SysUnitError::Unavailable(
            "test sandbox without a stand-in system bus: the real one is never used".into(),
        ));
    }
    let res = if let Some(a) = addr {
        ConnBuilder::address(a.as_str())
            .and_then(|b| b.build())
    } else {
        Connection::system()
    };
    res.map_err(|e| SysUnitError::Unavailable(format!("the system bus cannot be reached ({e})")))
}

fn map_dbus_error(e: zbus::Error) -> SysUnitError {
    if let zbus::Error::MethodError(ref name, ref msg, _) = e {
        let remote = name.as_str();
        if DENIED.contains(&remote) {
            return SysUnitError::Refused(
                "not changed: the administrator password was not given (the prompt was closed \
                 or polkit said no)"
                    .into(),
            );
        }
        if remote == NEEDS_PROMPT {
            return SysUnitError::Refused(
                "not changed: this needs the administrator password; switch it in the NFUA Startup \
                 window, which asks for it"
                    .into(),
            );
        }
        if matches!(
            remote,
            "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ) {
            return SysUnitError::Unavailable("systemd is not on the system bus".into());
        }
        let text = msg.as_deref().unwrap_or(remote);
        return SysUnitError::Other(format!("systemd: {text}"));
    }
    SysUnitError::Other(format!("systemd: {e}"))
}

fn call_manager<B: serde::Serialize + zbus::zvariant::DynamicType>(
    method: &str,
    body: &B,
    interactive: bool,
    projects_dir: Option<&Path>,
) -> Result<(), SysUnitError> {
    if let Some(why) = gate(projects_dir) {
        return Err(SysUnitError::Refused(why));
    }
    let conn = connect_bus()?;
    let mut builder = Message::method_call(PATH, method)
        .map_err(|e| SysUnitError::Other(format!("systemd: {e}")))?
        .destination(NAME)
        .map_err(|e| SysUnitError::Other(format!("systemd: {e}")))?
        .interface(IFACE)
        .map_err(|e| SysUnitError::Other(format!("systemd: {e}")))?;
    if interactive {
        builder = builder.with_flags(Flags::AllowInteractiveAuth)
            .map_err(|e| SysUnitError::Other(format!("systemd: {e}")))?;
    }
    let msg = builder
        .build(body)
        .map_err(|e| SysUnitError::Other(format!("systemd: {e}")))?;
    conn.call_method_raw(msg).map(|_| ()).map_err(map_dbus_error)
}

fn call_manager_empty(
    method: &str,
    interactive: bool,
    projects_dir: Option<&Path>,
) -> Result<(), SysUnitError> {
    call_manager(method, &(), interactive, projects_dir)
}

pub fn enable(unit: &str, now: bool, interactive: bool, projects_dir: Option<&Path>) -> Result<(), SysUnitError> {
    call_manager("EnableUnitFiles", &(vec![unit], false, false), interactive, projects_dir)?;
    call_manager_empty("Reload", interactive, projects_dir)?;
    if now {
        call_manager("StartUnit", &(unit, "replace"), interactive, projects_dir)?;
    }
    Ok(())
}

pub fn disable(unit: &str, now: bool, interactive: bool, projects_dir: Option<&Path>) -> Result<(), SysUnitError> {
    call_manager("DisableUnitFiles", &(vec![unit], false), interactive, projects_dir)?;
    call_manager_empty("Reload", interactive, projects_dir)?;
    if now {
        call_manager("StopUnit", &(unit, "replace"), interactive, projects_dir)?;
    }
    Ok(())
}

pub fn start(unit: &str, interactive: bool, projects_dir: Option<&Path>) -> Result<(), SysUnitError> {
    call_manager("StartUnit", &(unit, "replace"), interactive, projects_dir)
}

pub fn stop(unit: &str, interactive: bool, projects_dir: Option<&Path>) -> Result<(), SysUnitError> {
    call_manager("StopUnit", &(unit, "replace"), interactive, projects_dir)
}

trait CallMethodRaw {
    fn call_method_raw(&self, msg: Message) -> zbus::Result<Message>;
}

impl CallMethodRaw for Connection {
    fn call_method_raw(&self, msg: Message) -> zbus::Result<Message> {
        let serial = msg.primary_header().serial_num();
        self.send(&msg)?;
        // zbus::blocking::Connection::call_method doesn't expose Flags::AllowInteractiveAuth directly;
        // sending the built Message and awaiting its matching reply preserves the exact D-Bus flag!
        let iter = zbus::blocking::MessageIterator::from(self.clone());
        for next in iter {
            let m = next?;
            if m.header().reply_serial() == Some(serial) {
                if m.message_type() == zbus::message::Type::Error {
                    return Err(zbus::Error::from(m));
                }
                return Ok(m);
            }
        }
        Err(zbus::Error::Failure("D-Bus connection closed before reply".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_in_tree_fake_proc_detects_marker_and_fails_closed() {
        let tmp = PathBuf::from(format!("/tmp/nfua-rust-lab-fakeproc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("100")).unwrap();
        fs::create_dir_all(tmp.join("200")).unwrap();
        fs::write(tmp.join("100/environ"), b"PATH=/usr/bin\0").unwrap();
        fs::write(tmp.join("100/status"), "Name:\tinit\nPPid:\t1\n").unwrap();
        fs::write(tmp.join("200/environ"), b"HOME=/tmp\0").unwrap();
        fs::write(tmp.join("200/status"), "Name:\tchild\nPPid:\t100\n").unwrap();

        let cfg = AutomationConfig {
            prefixes: vec!["TEST_AGENT_".into()],
            label: "automation session".into(),
        };
        assert!(!agent_in_tree(Some(200), &tmp, &cfg));

        // Mark ancestor 100
        fs::write(tmp.join("100/environ"), b"PATH=/usr/bin\0TEST_AGENT_ID=1\0").unwrap();
        assert!(agent_in_tree(Some(200), &tmp, &cfg));

        // Cycle fails closed
        fs::write(tmp.join("100/environ"), b"PATH=/usr/bin\0").unwrap();
        fs::write(tmp.join("100/status"), "Name:\tloop\nPPid:\t200\n").unwrap();
        assert!(agent_in_tree(Some(200), &tmp, &cfg));

        // Verified systemd --user with unreadable environ stops cleanly
        use std::os::unix::fs::PermissionsExt;
        fs::write(tmp.join("100/stat"), "100 (systemd) S 1 100 100\n").unwrap();
        fs::write(tmp.join("100/status"), "Name:\tsystemd\nPPid:\t1\n").unwrap();
        fs::write(tmp.join("100/cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        let sd_env = tmp.join("100/environ");
        fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(!agent_in_tree(Some(200), &tmp, &cfg));

        // Non-systemd unreadable ancestor still fails closed
        fs::write(tmp.join("100/stat"), "100 (other) S 1 100 100\n").unwrap();
        fs::write(tmp.join("100/cmdline"), b"/usr/bin/other\0").unwrap();
        assert!(agent_in_tree(Some(200), &tmp, &cfg));

        let _ = fs::set_permissions(&sd_env, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn nfua_automation_file_extends_without_replacing_builtin_markers() {
        let tmp = std::env::temp_dir().join(format!("nfua-startup-autofile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("override.txt");
        fs::write(&f, "prefix CUSTOM_BOT_\n").unwrap();
        let prev = env::var_os("NFUA_AUTOMATION_FILE");
        // Test-only process-local check via serialized env check
        env::set_var("NFUA_AUTOMATION_FILE", &f);
        let cfg = load_automation_config(None);
        match prev {
            Some(v) => env::set_var("NFUA_AUTOMATION_FILE", v),
            None => env::remove_var("NFUA_AUTOMATION_FILE"),
        }
        // The built-in markers stay with an extending list (real prefixes, matched by hash).
        for key in ["CLAUDECODE", "ANTIGRAVITY", "ANTIGRAVITY_AGENT", "AGY_X", "CODEX_HOME", "ANTHROPIC_API_KEY", "GEMINI_CLI"] {
            assert!(is_marker_key(key, &cfg), "{key}");
        }
        assert!(is_marker_key("NFUA_AUTOMATION_FILE", &cfg));
        assert!(!is_marker_key("PATH", &cfg));
        assert!(cfg.prefixes.iter().any(|p| p == "CUSTOM_BOT_"));
        assert!(is_marker_key("CUSTOM_BOT_X", &cfg));
        assert!(!validate_standin_bus_addr("unix:path=/run/dbus/system_bus_socket"));
        assert!(!validate_standin_bus_addr("unix:path=/tmp/nonexistent-bus"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
