//! System power management via `org.freedesktop.login1.Manager` (systemd-logind D-Bus)
//! plus a safe mock backend for `--test-mode` and unit tests.
//!
//! The daemon never opens a D-Bus connection itself (a zbus connection would leave executor
//! threads and periodic wakeups in the root daemon for its whole lifetime). Instead
//! [`HelperPower`] runs a short-lived `nfua-dm --power-caps` / `--power-action <a>` child with a
//! hard timeout; only that child talks to logind.
//!
//! The helper runs as root, and logind lets root straight past both of its safety checks
//! (other users' sessions, block inhibitors). So the helper applies them itself: it refuses
//! while another user is signed in, and it always calls the `*WithFlags` methods with
//! `SD_LOGIND_ROOT_CHECK_INHIBITORS` so a block inhibitor stops it like any other caller.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const LOGIND_DEST: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_IFACE: &str = "org.freedesktop.login1.Manager";
const LOGIND_SESSION_IFACE: &str = "org.freedesktop.login1.Session";
/// `SD_LOGIND_ROOT_CHECK_INHIBITORS`: honour block inhibitors even for root callers.
pub const SD_LOGIND_ROOT_CHECK_INHIBITORS: u64 = 1 << 0;

/// One logind session as the power check sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub uid: u32,
    /// `user`, `greeter`, `manager`, `background`, … (empty if unknown).
    pub class: String,
    /// `online`, `active`, `closing` (empty if unknown).
    pub state: String,
}

/// logind method and flags for `action`: always the inhibitor-checking `*WithFlags` call.
pub fn logind_method(action: PowerAction) -> (&'static str, u64) {
    let m = match action {
        PowerAction::Suspend => "SuspendWithFlags",
        PowerAction::Shutdown => "PowerOffWithFlags",
        PowerAction::Restart => "RebootWithFlags",
    };
    (m, SD_LOGIND_ROOT_CHECK_INHIBITORS)
}

/// logind's "multiple sessions" rule, applied for the root helper: refuse while any user-class
/// session is signed in (at the login screen every such session belongs to someone else:
/// SSH, another VT). Greeter, lock-screen, manager and background sessions do not count, nor
/// sessions already closing after a logout. A session whose class could not be read counts.
pub fn sessions_block_power(sessions: &[SessionInfo]) -> Result<(), PowerError> {
    let signed_in = sessions
        .iter()
        .filter(|s| s.state != "closing")
        .filter(|s| s.class.is_empty() || s.class.starts_with("user"))
        .count();
    if signed_in == 0 {
        Ok(())
    } else {
        Err(PowerError {
            message: "Someone else is signed in to this PC.".into(),
            auth_refused: true,
        })
    }
}

fn session_prop(bus: &Connection, path: &OwnedObjectPath, name: &str) -> String {
    bus.call_method(
        Some(LOGIND_DEST),
        path.as_str(),
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(LOGIND_SESSION_IFACE, name),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
    .and_then(|v| String::try_from(v).ok())
    .unwrap_or_default()
}

/// `ListSessions` plus each session's `Class` / `State`.
fn list_sessions(bus: &Connection) -> Result<Vec<SessionInfo>, PowerError> {
    let reply = bus
        .call_method(Some(LOGIND_DEST), LOGIND_PATH, Some(LOGIND_IFACE), "ListSessions", &())
        .map_err(|e| PowerError {
            message: format!("cannot list sessions: {e}"),
            auth_refused: true,
        })?;
    let raw: Vec<(String, u32, String, String, OwnedObjectPath)> =
        reply.body().deserialize().map_err(|e| PowerError {
            message: format!("cannot list sessions: {e}"),
            auth_refused: true,
        })?;
    Ok(raw
        .into_iter()
        .map(|(_, uid, _, _, path)| SessionInfo {
            uid,
            class: session_prop(bus, &path, "Class"),
            state: session_prop(bus, &path, "State"),
        })
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PowerAction {
    Suspend,
    Shutdown,
    Restart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PowerCaps {
    pub suspend: bool,
    pub shutdown: bool,
    pub restart: bool,
}

#[derive(Debug, Clone)]
pub struct PowerError {
    pub message: String,
    pub auth_refused: bool,
}

pub trait PowerBackend: Send + Sync {
    fn caps(&self) -> PowerCaps;
    fn execute(&self, action: PowerAction) -> Result<(), PowerError>;
}

/// Real systemd-logind D-Bus power backend (used only inside the helper subprocess).
pub struct LogindPower;

impl LogindPower {
    fn can_call(bus: &Connection, method: &str) -> bool {
        let Ok(reply) = bus.call_method(
            Some(LOGIND_DEST),
            LOGIND_PATH,
            Some(LOGIND_IFACE),
            method,
            &(),
        ) else {
            return false;
        };
        let Ok(ans) = reply.body().deserialize::<String>() else {
            return false;
        };
        matches!(ans.as_str(), "yes" | "challenge")
    }
}

impl PowerBackend for LogindPower {
    fn caps(&self) -> PowerCaps {
        let Ok(bus) = Connection::system() else {
            return PowerCaps {
                suspend: false,
                shutdown: false,
                restart: false,
            };
        };
        PowerCaps {
            suspend: Self::can_call(&bus, "CanSuspend"),
            shutdown: Self::can_call(&bus, "CanPowerOff"),
            restart: Self::can_call(&bus, "CanReboot"),
        }
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerError> {
        let bus = Connection::system().map_err(|e| PowerError {
            message: format!("system D-Bus unavailable: {e}"),
            auth_refused: false,
        })?;
        sessions_block_power(&list_sessions(&bus)?)?;
        let (method, flags) = logind_method(action);
        // Never falls back to the flag-less call: an old logind without `*WithFlags` fails
        // closed instead of ignoring inhibitors.
        bus.call_method(
            Some(LOGIND_DEST),
            LOGIND_PATH,
            Some(LOGIND_IFACE),
            method,
            &(flags,),
        )
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("BlockedByInhibitorLock") {
                return PowerError {
                    message: "An app is preventing this right now.".into(),
                    auth_refused: true,
                };
            }
            let auth_refused = msg.contains("InteractiveAuthorizationRequired")
                || msg.contains("AccessDenied")
                || msg.contains("Authorization");
            PowerError {
                message: msg,
                auth_refused,
            }
        })?;
        Ok(())
    }
}

impl PowerAction {
    fn as_arg(self) -> &'static str {
        match self {
            PowerAction::Suspend => "suspend",
            PowerAction::Shutdown => "shutdown",
            PowerAction::Restart => "restart",
        }
    }

    fn from_arg(s: &str) -> Option<Self> {
        match s {
            "suspend" => Some(PowerAction::Suspend),
            "shutdown" => Some(PowerAction::Shutdown),
            "restart" => Some(PowerAction::Restart),
            _ => None,
        }
    }
}

/// Production backend: logind calls happen in a short-lived `nfua-dm --power-*` child.
pub struct HelperPower {
    pub exe: PathBuf,
    pub timeout: Duration,
}

impl Default for HelperPower {
    fn default() -> Self {
        Self {
            exe: PathBuf::from("/proc/self/exe"),
            timeout: Duration::from_secs(10),
        }
    }
}

impl HelperPower {
    fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(&self.exe);
        cmd.args(args)
            .env_clear()
            .env("PATH", crate::session::DEFAULT_USER_PATH)
            .stderr(std::process::Stdio::inherit());
        match crate::supervise::run_helper(&mut cmd, self.timeout) {
            Ok((st, out)) if st.success() => Ok(out),
            Ok((_, out)) => Err(String::from_utf8_lossy(&out).trim().to_string()),
            Err(e) => Err(format!("power helper: {e}")),
        }
    }
}

impl PowerBackend for HelperPower {
    fn caps(&self) -> PowerCaps {
        self.run(&["--power-caps"])
            .ok()
            .and_then(|out| serde_json::from_slice(&out).ok())
            .unwrap_or_default()
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerError> {
        self.run(&["--power-action", action.as_arg()])
            .map(|_| ())
            .map_err(|out| {
                let err: Option<PowerHelperError> = serde_json::from_str(&out).ok();
                match err {
                    Some(e) => PowerError {
                        message: e.message,
                        auth_refused: e.auth_refused,
                    },
                    None => PowerError {
                        message: if out.is_empty() { "power action failed".into() } else { out },
                        auth_refused: false,
                    },
                }
            })
    }
}

#[derive(Serialize, Deserialize)]
struct PowerHelperError {
    message: String,
    auth_refused: bool,
}

/// `nfua-dm --power-caps`: print logind power capabilities as JSON.
pub fn power_caps_main() -> ExitCode {
    let caps = LogindPower.caps();
    println!("{}", serde_json::to_string(&caps).unwrap_or_default());
    ExitCode::SUCCESS
}

/// The boot guard's "this start is good" job (`nfua-snapshot-good.service` runs the same).
const BOOT_GOOD_TOOL: &str = "/usr/libexec/nfua/nfua-snapshot";
/// Well inside the 10 s the daemon gives the whole power helper.
const BOOT_GOOD_TIMEOUT: Duration = Duration::from_secs(6);

/// Shutting down or restarting from the login screen ends a start that did reach the login
/// screen: it must count as good, never as a failed start (two of those make the next start
/// fall back to an older snapshot). Suspend ends nothing.
pub fn blesses_boot(action: PowerAction) -> bool {
    matches!(action, PowerAction::Shutdown | PowerAction::Restart)
}

/// Run `<tool> boot-good` (bounded, clean environment) before the power action, so a shutdown
/// within the first seconds after the login screen appeared is not left unblessed. Best effort:
/// a missing tool (no snapshot boot guard installed) or a refusal never blocks the shutdown.
pub fn bless_boot_from_login_screen(tool: &Path, timeout: Duration) -> bool {
    if !tool.is_file() {
        return false;
    }
    let mut cmd = Command::new(tool);
    cmd.arg("boot-good")
        .env_clear()
        .env("PATH", crate::session::DEFAULT_USER_PATH)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match crate::supervise::run_helper(&mut cmd, timeout) {
        Ok((st, _)) if st.success() => true,
        Ok((st, out)) => {
            crate::log_msg(&format!(
                "boot guard did not mark this start good before {}: {} ({st})",
                "the power action",
                String::from_utf8_lossy(&out).trim()
            ));
            false
        }
        Err(e) => {
            crate::log_msg(&format!("boot guard check before the power action: {e}"));
            false
        }
    }
}

/// `nfua-dm --power-action <suspend|shutdown|restart>`.
pub fn power_action_main(arg: Option<&str>) -> ExitCode {
    let Some(action) = arg.and_then(PowerAction::from_arg) else {
        return ExitCode::from(2);
    };
    if blesses_boot(action) {
        bless_boot_from_login_screen(Path::new(BOOT_GOOD_TOOL), BOOT_GOOD_TIMEOUT);
    }
    match LogindPower.execute(action) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let out = PowerHelperError {
                message: e.message,
                auth_refused: e.auth_refused,
            };
            println!("{}", serde_json::to_string(&out).unwrap_or_default());
            ExitCode::from(1)
        }
    }
}

/// Safe mock power backend for tests and `--test-mode` (never touches host power!).
pub struct MockPower {
    pub caps: PowerCaps,
    pub allow_execute: bool,
    pub auth_refused: bool,
}

impl Default for MockPower {
    fn default() -> Self {
        Self {
            caps: PowerCaps {
                suspend: true,
                shutdown: true,
                restart: true,
            },
            allow_execute: true,
            auth_refused: false,
        }
    }
}

impl PowerBackend for MockPower {
    fn caps(&self) -> PowerCaps {
        self.caps
    }

    fn execute(&self, action: PowerAction) -> Result<(), PowerError> {
        if self.allow_execute {
            Ok(())
        } else {
            Err(PowerError {
                message: format!("mock power action {:?} refused", action),
                auth_refused: self.auth_refused,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_power_methods_always_check_inhibitors() {
        assert_eq!(logind_method(PowerAction::Shutdown), ("PowerOffWithFlags", 1));
        assert_eq!(logind_method(PowerAction::Restart), ("RebootWithFlags", 1));
        assert_eq!(logind_method(PowerAction::Suspend), ("SuspendWithFlags", 1));
        assert_eq!(SD_LOGIND_ROOT_CHECK_INHIBITORS, 1);
    }

    #[test]
    fn test_other_signed_in_sessions_refuse_power() {
        let s = |uid, class: &str, state: &str| SessionInfo {
            uid,
            class: class.into(),
            state: state.into(),
        };
        // Only the greeter (and per-user managers / background sessions): allowed.
        assert!(sessions_block_power(&[s(115, "greeter", "active"), s(1000, "manager", "online")]).is_ok());
        assert!(sessions_block_power(&[s(1000, "background", "online")]).is_ok());
        assert!(sessions_block_power(&[]).is_ok());
        // Somebody over SSH or on another VT: refused as an authorization refusal.
        let e = sessions_block_power(&[s(115, "greeter", "active"), s(1001, "user", "online")]).unwrap_err();
        assert!(e.auth_refused);
        assert!(sessions_block_power(&[s(0, "user", "active")]).is_err());
        assert!(sessions_block_power(&[s(1000, "user-early", "online")]).is_err());
        // Unknown class fails closed; a session already closing after logout does not count.
        assert!(sessions_block_power(&[s(1000, "", "online")]).is_err());
        assert!(sessions_block_power(&[s(1000, "user", "closing")]).is_ok());
    }

    #[test]
    fn test_helper_power_parses_caps_and_errors_with_timeout() {
        let dir = std::env::temp_dir().join(format!("nfua-dm-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-power");
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$1\" in\n--power-caps) echo '{\"suspend\":true,\"shutdown\":false,\"restart\":true}';;\n--power-action) echo '{\"message\":\"denied\",\"auth_refused\":true}'; exit 1;;\nesac\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = HelperPower {
            exe: script.clone(),
            timeout: Duration::from_secs(5),
        };
        assert_eq!(
            p.caps(),
            PowerCaps {
                suspend: true,
                shutdown: false,
                restart: true
            }
        );
        let e = p.execute(PowerAction::Shutdown).unwrap_err();
        assert!(e.auth_refused);
        assert_eq!(e.message, "denied");

        // A hung helper never wedges the daemon.
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let slow = HelperPower {
            exe: script,
            timeout: Duration::from_millis(200),
        };
        let t0 = std::time::Instant::now();
        assert_eq!(slow.caps(), PowerCaps::default());
        assert!(t0.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_power_from_login_screen_blesses_the_boot_first() {
        use std::os::unix::fs::PermissionsExt;
        assert!(blesses_boot(PowerAction::Shutdown) && blesses_boot(PowerAction::Restart));
        assert!(!blesses_boot(PowerAction::Suspend));

        let dir = std::env::temp_dir().join(format!("nfua-dm-bless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seen = dir.join("args");
        let tool = dir.join("nfua-snapshot");
        std::fs::write(&tool, format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 0\n", seen.display())).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(bless_boot_from_login_screen(&tool, Duration::from_secs(5)));
        assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "boot-good");

        // A refusal or a hang never blocks the power action for long.
        std::fs::write(&tool, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(!bless_boot_from_login_screen(&tool, Duration::from_secs(5)));
        std::fs::write(&tool, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let t = std::time::Instant::now();
        assert!(!bless_boot_from_login_screen(&tool, Duration::from_millis(300)));
        assert!(t.elapsed() < Duration::from_secs(5));
        // No boot guard installed: nothing to do.
        assert!(!bless_boot_from_login_screen(&dir.join("missing"), Duration::from_secs(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
