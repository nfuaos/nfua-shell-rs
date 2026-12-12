//! Protection rules, hard blocks, red warnings, and automation-session read-only gate.
//!
//! Matches `nfua-services/protect.py` and the "full control with warnings" rule:
//! - Hard blocks ONLY for actions that instantly break the running desktop session
//!   (stopping/restarting/pausing display manager, D-Bus, logind, polkit, user manager,
//!   or stopping the power-button inhibitor without xfce4-power-manager running).
//! - Red warnings for important services (NetworkManager, GPU driver, journald, udev,
//!   PipeWire, keyring, portals, shell resident apps).
//! - Typed service-name confirmation for critical services when setting Startup Type to Disabled.
//! - Fail-closed read-only gate whenever agent-session (see `agent_gate`) or other automation markers
//!   appear in this process or any ancestor in `/proc/<pid>/environ`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub const POWER_UNITS: &[&str] = &["nfua-power.service", "nfua-powerd.service"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    System,
    User,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::System => "system",
            Scope::User => "user",
        }
    }
}

/// Simple glob matching equivalent to Python `fnmatch.fnmatchcase` (`*` and `?`).
pub fn glob_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn hit(name: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| glob_match(name, p))
}

fn env_bool_trusted_for_test() -> bool {
    cfg!(test) || in_harness()
}

pub fn effective_uid() -> u32 {
    if env_bool_trusted_for_test() {
        if let Ok(v) = env::var("NFUA_SERVICES_UID") {
            if let Ok(uid) = v.trim().parse::<u32>() {
                return uid;
            }
        }
    }
    // SAFETY: `getuid()` has no preconditions and always succeeds.
    unsafe { libc::getuid() }
}

/// True when `xfce4-power-manager` is running for the current user (so stopping the
/// Power Options inhibitor does not leave the power button unguarded).
/// Honors `$NFUA_SERVICES_XFPM=running|absent` for deterministic tests.
pub fn xfpm_running() -> bool {
    if env_bool_trusted_for_test() {
        if let Ok(v) = env::var("NFUA_SERVICES_XFPM") {
            if !v.is_empty() {
                return v == "running";
            }
        }
    }
    // SAFETY: `getuid()` always succeeds.
    let uid = unsafe { libc::getuid() };
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = ent.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.uid() != uid {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(path.join("comm")) {
            if comm.trim().starts_with("xfce4-power-man") {
                return true;
            }
        }
    }
    false
}

const CRITICAL_SYSTEM: &[&str] = &[
    "dbus.service",
    "dbus-broker.service",
    "systemd-logind.service",
    "display-manager.service",
    "nfua-dm.service",
    "lightdm.service",
    "gdm*.service",
    "sddm.service",
    "polkit.service",
    "polkitd.service",
    "user@*.service",
    "user-runtime-dir@*.service",
];

const CRITICAL_USER: &[&str] = &["dbus.service", "dbus-broker.service"];

const WARNINGS_SYSTEM: &[(&[&str], &str)] = &[
    (
        &[
            "display-manager.service",
            "nfua-dm.service",
            "lightdm.service",
            "gdm*.service",
            "sddm.service",
        ],
        "the display manager runs the login screen and this desktop session",
    ),
    (
        &["systemd-logind.service"],
        "logind manages the log-on sessions, the power button and the seats",
    ),
    (
        &["dbus.service", "dbus-broker.service"],
        "the system message bus: every other service talks over it",
    ),
    (
        &["NetworkManager*.service"],
        "the network connection: stopping it drops the network (internet, network shares, other computers on the network)",
    ),
    (
        &["nvidia-*.service", "nvidia*.service"],
        "the GPU driver's own services (display, power, persistence): the screen or games may stop working properly",
    ),
    (
        &["systemd-journald*.service"],
        "the system log (journald): log lines are lost while it is stopped",
    ),
    (
        &["systemd-udevd*.service"],
        "the device manager (udev): newly plugged keyboards, mice and drives are not set up while it is stopped",
    ),
    (
        &["polkit.service", "polkitd.service"],
        "polkit decides who may change the system (also for this window)",
    ),
    (
        &["user@*.service", "user-runtime-dir@*.service"],
        "the user manager of a logged-on user (that user's session and services end with it)",
    ),
    (
        &["systemd-resolved.service"],
        "name resolution: web addresses stop working while it is stopped",
    ),
];

const WARNINGS_USER: &[(&[&str], &str)] = &[
    (
        &["dbus.service", "dbus-broker.service"],
        "the session message bus: every desktop program talks over it",
    ),
    (
        &["gnome-keyring-daemon.service"],
        "the keyring: browsers and other programs cannot read their saved passwords until it runs again",
    ),
    (
        &["pipewire*.service", "wireplumber.service"],
        "the sound server (PipeWire / WirePlumber): all sound stops",
    ),
    (
        &["ssh-agent.service"],
        "the SSH agent: open SSH sessions lose their keys",
    ),
    (
        &["xfconfd.service"],
        "Xfce's settings store (window manager, keyboard, display settings)",
    ),
    (
        &[
            "xdg-desktop-portal*.service",
            "xdg-document-portal.service",
            "xdg-permission-store.service",
        ],
        "the desktop portal: open / save dialogs of browsers and sandboxed programs stop working",
    ),
    (
        POWER_UNITS,
        "the Power Options power-button handler: while it is stopped, xfce4-power-manager or logind decides what the power button does",
    ),
];

/// Return the warning description across any of the unit's names/aliases, or `None`.
pub fn warning_reason_for(scope: Scope, names: &[&str], resident_app: Option<&str>) -> Option<String> {
    let rules = match scope {
        Scope::System => WARNINGS_SYSTEM,
        Scope::User => WARNINGS_USER,
    };
    for (patterns, why) in rules {
        if names.iter().any(|n| hit(n, patterns)) {
            return Some((*why).to_string());
        }
    }
    if scope == Scope::User {
        if let Some(app_id) = resident_app {
            return Some(format!(
                "this shell's own app \"{app_id}\": it disappears until it is started again; `nfua-shell --restart {app_id}` starts it with its session environment"
            ));
        }
    }
    None
}

/// Return the warning description for a unit, or `None` if no warning applies.
#[cfg_attr(not(test), allow(dead_code))]
pub fn warning_reason(scope: Scope, name: &str, resident_app: Option<&str>) -> Option<String> {
    warning_reason_for(scope, &[name], resident_app)
}

/// Hard-blocked actions (`stop`, `restart`, `pause`, `disabled`) across all unit `Names`.
pub fn hard_blocks_for(scope: Scope, names: &[&str]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    match scope {
        Scope::System => {
            let me = effective_uid();
            let user_svc = format!("user@{me}.service");
            let user_rt = format!("user-runtime-dir@{me}.service");
            let user_rt_why = format!(
                "it removes /run/user/{me} (the session bus and every socket of this session) under the running session"
            );
            let rules: Vec<(Vec<&str>, &[&str], &str)> = vec![
                (
                    vec!["dbus.service", "dbus-broker.service"],
                    &["stop", "restart", "pause"],
                    "the system message bus: logind, polkit, NetworkManager and this desktop lose it at once (the session freezes or ends)",
                ),
                (
                    vec!["systemd-logind.service", "dbus-org.freedesktop.login1.service"],
                    &["stop", "restart", "pause"],
                    "logind holds this session's seat: X loses the keyboard, mouse and display devices, and the Power Options power-button lock goes with it",
                ),
                (
                    vec![
                        "display-manager.service",
                        "nfua-dm.service",
                        "lightdm.service",
                        "gdm*.service",
                        "sddm.service",
                    ],
                    &["stop", "restart", "pause"],
                    "the display manager runs X: this session and every open program end at once (unsaved work is lost)",
                ),
                (
                    vec!["polkit.service", "polkitd.service"],
                    &["stop", "restart", "pause"],
                    "polkit is the password prompt itself: its authentication agent in this session would be cut off, and no later change (the undo included) could ask for the password until you sign out",
                ),
                (
                    vec![user_svc.as_str()],
                    &["stop", "restart", "pause"],
                    "your user manager: every service of this session (sound, keyring, portals, this shell's apps) ends with it",
                ),
                (vec![user_rt.as_str()], &["stop", "restart"], user_rt_why.as_str()),
                (
                    vec!["systemd-journald.service"],
                    &["pause"],
                    "a paused journal blocks every program that writes to the log: the whole system hangs",
                ),
            ];
            for (patterns, actions, why) in rules {
                if names.iter().any(|n| hit(n, &patterns)) {
                    for &a in actions {
                        out.entry(a.to_string()).or_insert_with(|| why.to_string());
                    }
                }
            }
        }
        Scope::User => {
            if names
                .iter()
                .any(|n| hit(n, &["dbus.service", "dbus-broker.service"]))
            {
                let why = "the session message bus: every desktop program (taskbar, settings, this window) loses it at once";
                for a in ["stop", "restart", "pause"] {
                    out.entry(a.to_string()).or_insert_with(|| why.to_string());
                }
            }
            if !xfpm_running() && names.iter().any(|n| hit(n, POWER_UNITS)) {
                let why = "the Power Options power-button handler holds logind's power-key lock and xfce4-power-manager is not running: without it the next press of the power button powers the PC off at once";
                for a in ["stop", "disabled"] {
                    out.entry(a.to_string()).or_insert_with(|| why.to_string());
                }
            }
        }
    }
    out
}

/// Hard-blocked actions (`stop`, `restart`, `pause`, `disabled`) -> reason.
pub fn hard_blocks(scope: Scope, name: &str) -> BTreeMap<String, String> {
    hard_blocks_for(scope, &[name])
}

pub fn is_critical_for(scope: Scope, names: &[&str]) -> bool {
    let patterns = match scope {
        Scope::System => CRITICAL_SYSTEM,
        Scope::User => CRITICAL_USER,
    };
    names.iter().any(|n| hit(n, patterns))
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn is_critical(scope: Scope, name: &str) -> bool {
    is_critical_for(scope, &[name])
}

pub fn blocked_text(why: &str) -> String {
    let mut chars = why.chars();
    let cap = match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    };
    format!("Why: {cap}.\n\nServices does not do this: it would break the running session at once.")
}

/// Agent-session, vendor-credential or tool-family key (hashed prefixes, see `agent_gate`).
fn is_automation_key(key: &str) -> bool {
    nfua_common_rs::agent_gate::is_secret_env_key(key.as_bytes())
        || nfua_common_rs::agent_gate::is_family_env_key(key.as_bytes())
}

fn env_blob_has_agent(data: &[u8]) -> bool {
    for entry in data.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(entry);
        let (key, value) = s.split_once('=').unwrap_or((s.as_ref(), ""));
        if is_automation_key(key)
            || nfua_common_rs::agent_gate::is_agent_env_pair(key.as_bytes(), value.as_bytes())
        {
            return true;
        }
    }
    false
}

/// True iff `base` (`/proc/<pid>`) is the user's own `systemd --user` manager
/// (`ppid == 1`, `comm == systemd`, `cmdline == [/usr]/lib/systemd/systemd --user`).
/// PAM spawns `systemd --user` as root then drops UID (`PR_SET_DUMPABLE=0`), so its
/// `/proc/<pid>/environ` is `EACCES` for non-root children; stopping the walk cleanly
/// here prevents false-positive read-only lockouts for desktop-launched apps.
fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read_to_string(base.join("stat")) else {
        return false;
    };
    let Some((comm_part, after)) = stat.rsplit_once(')') else {
        return false;
    };
    let comm = comm_part
        .split_once('(')
        .map(|(_, c)| c)
        .unwrap_or("");
    let ppid = after
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<i32>().ok())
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

/// Fail-closed automation session detector walking `/proc/<pid>/environ` up to PID 1.
pub fn agent_in_chain() -> Option<String> {
    if env::vars().any(|(k, _)| is_automation_key(&k)) || nfua_common_rs::agent_gate::current_env_is_agent() {
        return Some(format!("{} (this process)", std::process::id()));
    }
    // SAFETY: `getppid()` and `geteuid()` have no preconditions.
    let mut pid = unsafe { libc::getppid() };
    let uid = unsafe { libc::geteuid() };
    if pid <= 0 {
        return Some(format!("{pid} (unverified)"));
    }
    let mut seen = std::collections::HashSet::new();
    while pid > 1 {
        if !seen.insert(pid) || seen.len() >= 128 {
            return Some(format!("{pid} (unverified)"));
        }
        let base = Path::new("/proc").join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(data) => {
                if env_blob_has_agent(&data) {
                    let cname = fs::read_to_string(base.join("comm"))
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|_| "?".into());
                    return Some(format!("{pid} ({cname})"));
                }
            }
            Err(_) => {
                if uid == 0 {
                    return Some(format!("{pid} (unreadable)"));
                }
                if is_user_systemd(&base) {
                    return None;
                }
                match fs::metadata(&base) {
                    Ok(meta) if meta.uid() == uid => {
                        return Some(format!("{pid} (unreadable)"));
                    }
                    Err(_) => return Some(format!("{pid} (unreadable)")),
                    _ => {}
                }
            }
        }
        let Ok(stat) = fs::read_to_string(base.join("stat")) else {
            return Some(format!("{pid} (unverified)"));
        };
        let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) else {
            return Some(format!("{pid} (unverified)"));
        };
        let Some(ppid_str) = after.split_whitespace().nth(1) else {
            return Some(format!("{pid} (unverified)"));
        };
        let Ok(ppid) = ppid_str.parse::<i32>() else {
            return Some(format!("{pid} (unverified)"));
        };
        if ppid <= 0 {
            return Some(format!("{pid} (unverified)"));
        }
        pid = ppid;
    }
    None
}

pub fn in_harness() -> bool {
    env::var("NFUA_COMMON_RESTART_TEST")
        .ok()
        .is_some_and(|v| !v.is_empty())
        || env::var("NFUA_NO_BUS").ok().is_some_and(|v| !v.is_empty())
        || env::var("NFUA_HIDDEN_DISPLAY")
            .ok()
            .is_some_and(|v| !v.is_empty())
}

/// Gate deciding whether mutations may be sent to a manager (`None` = allowed).
pub fn change_gate(is_fake: bool) -> Option<String> {
    if env::var("NFUA_SERVICES_READONLY")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return Some("read-only mode ($NFUA_SERVICES_READONLY): nothing is changed".into());
    }
    if is_fake {
        return None;
    }
    if in_harness() {
        return Some("inside a test harness only the stand-in manager may be changed".into());
    }
    if let Some(who) = agent_in_chain() {
        return Some(format!(
            "started from an automated session (marker variable in process {who}): the Services window only shows services there; start it from the desktop (Start menu, or the Run box command services) to change one"
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_match() {
        assert!(glob_match("NetworkManager.service", "NetworkManager*.service"));
        assert!(glob_match("NetworkManager-wait-online.service", "NetworkManager*.service"));
        assert!(glob_match("gdm3.service", "gdm*.service"));
        assert!(!glob_match("cups.service", "gdm*.service"));
        assert!(glob_match("user@1000.service", "user@*.service"));
    }

    #[test]
    fn test_hard_blocks_and_critical() {
        let b = hard_blocks(Scope::System, "lightdm.service");
        assert!(b.contains_key("stop"));
        assert!(b.contains_key("restart"));
        assert!(b.contains_key("pause"));
        assert!(!b.contains_key("disabled"));
        assert!(is_critical(Scope::System, "lightdm.service"));

        let bdm = hard_blocks(Scope::System, "nfua-dm.service");
        assert!(bdm.contains_key("stop"));
        assert!(bdm.contains_key("restart"));
        assert!(bdm.contains_key("pause"));
        assert!(!bdm.contains_key("disabled"));
        assert!(is_critical(Scope::System, "nfua-dm.service"));
        assert!(warning_reason(Scope::System, "nfua-dm.service", None).is_some());

        let bj = hard_blocks(Scope::System, "systemd-journald.service");
        assert!(bj.contains_key("pause"));
        assert!(!bj.contains_key("stop"));

        let bu = hard_blocks(Scope::User, "dbus.service");
        assert!(bu.contains_key("stop"));
        assert!(is_critical(Scope::User, "dbus.service"));

        assert!(hard_blocks(Scope::System, "cups.service").is_empty());
        assert!(!is_critical(Scope::System, "cups.service"));
    }

    #[test]
    fn test_warnings() {
        assert!(warning_reason(Scope::System, "NetworkManager.service", None).is_some());
        assert!(warning_reason(Scope::System, "cups.service", None).is_none());
        let w = warning_reason(Scope::User, "nfua-search.service", Some("search")).unwrap();
        assert!(w.contains("nfua-shell --restart search"));
    }

    #[test]
    fn test_fake_bypasses_gate() {
        assert!(change_gate(true).is_none());
        let alias_blocks = hard_blocks_for(
            Scope::System,
            &["dbus-org.freedesktop.foo.service", "systemd-logind.service"],
        );
        assert!(alias_blocks.contains_key("stop"));
        assert!(alias_blocks.contains_key("restart"));
        assert!(is_critical_for(
            Scope::System,
            &["dbus-org.freedesktop.foo.service", "systemd-logind.service"],
        ));
    }
}
