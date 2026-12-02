//! D-Bus client for the NFUA Sharing root helper (`io.github.nfuaos.Sharing1`)
//! and the NFUA Firewall hook (`io.github.nfuaos.Firewall1`).
//!
//! - Uses ONLY the clean `io.github.nfuaos.*` bus names (legacy names retired).
//! - Never connects to the real system bus inside a test sandbox or when
//!   `NFUA_SHARING_NO_SYSTEM_BUS=1` is set unless `NFUA_SHARING_BUS_ADDRESS`
//!   explicitly points at a private test bus.
//! - Passes `ALLOW_INTERACTIVE_AUTHORIZATION` so polkit prompts the user cleanly
//!   for `SetFileSharing`, `SetDiscovery`, `SetPasswordProtected`, and `SetPassword`.
//! - Async calls execute on a dedicated worker thread and report completion via
//!   an `mpsc::Receiver` so the X11 event loop stays completely non-blocking.

use crate::shares;
use serde_json::Value;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection;

pub const BUS_NAME: &str = "io.github.nfuaos.Sharing1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Sharing1";
pub const IFACE: &str = "io.github.nfuaos.Sharing1";

pub const FW_NAME: &str = "io.github.nfuaos.Firewall1";
pub const FW_OBJ: &str = "/io/github/nfuaos/Firewall1";
pub const FW_IFACE: &str = "io.github.nfuaos.Firewall1";

pub const NOT_INSTALLED: &str = "not-installed";

/// Result of querying the NFUA Firewall state (`GetFileSharing`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallState {
    Allowed,
    Blocked,
    NotInstalled,
    Unknown(String),
}

impl FirewallState {
    pub fn as_status_str(&self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Blocked => "blocked",
            Self::NotInstalled => NOT_INSTALLED,
            Self::Unknown(_) => "unknown",
        }
    }

    pub fn allowed_opt(&self) -> Option<bool> {
        match self {
            Self::Allowed => Some(true),
            Self::Blocked => Some(false),
            Self::NotInstalled | Self::Unknown(_) => None,
        }
    }
}

/// Service state snapshot from `GetState()`.
#[derive(Debug, Clone, Default)]
pub struct ServiceState {
    pub has_password: Option<bool>,
}

/// Connect to the configured bus (private `$NFUA_SHARING_BUS_ADDRESS` or system bus).
/// Refuses to touch the real system bus inside a sandbox or when `NO_SYSTEM_BUS=1`.
pub fn connect_bus() -> Result<Connection, String> {
    if let Some(addr) = shares::env_opt("BUS_ADDRESS") {
        return BusBuilder::address(addr.as_str())
            .map_err(|e| format!("bad bus address: {e}"))?
            .build()
            .map_err(|e| e.to_string());
    }
    if shares::is_sandboxed() || shares::env_opt("NO_SYSTEM_BUS").as_deref() == Some("1") {
        return Err("not on the system bus (test sandbox)".to_string());
    }
    Connection::system().map_err(|e| e.to_string())
}

fn friendly_sharing_error(raw: &str) -> String {
    if raw.contains("Error.Dismissed") {
        return "The request was cancelled.".to_string();
    }
    if raw.contains("Error.NotAuthorized") {
        return "You weren't allowed to make this change.".to_string();
    }
    if raw.contains("Error.AutomationSession") {
        return "Changes can't be made from an automation session. Open this window from the desktop."
            .to_string();
    }
    if raw.contains("ServiceUnknown") || raw.contains("was not provided by any .service files") {
        return "The sharing service isn't installed. Install the system service once.".to_string();
    }
    for marker in ["Error.Failed: ", "Error.Invalid: "] {
        if let Some((_, rest)) = raw.split_once(marker) {
            let trimmed = rest.trim();
            return if trimmed.ends_with('.') {
                trimmed.to_string()
            } else {
                format!("{trimmed}.")
            };
        }
    }
    raw.to_string()
}

fn friendly_fw_error(raw: &str) -> Result<(), String> {
    if raw.contains("ServiceUnknown")
        || raw.contains("was not provided by any .service files")
        || raw.contains("NameHasNoOwner")
    {
        return Ok(()); // not installed = nothing to open
    }
    if raw.contains("Error.Dismissed") {
        return Err("The firewall change was cancelled.".to_string());
    }
    if raw.contains("Error.NotAuthorized") {
        return Err("You weren't allowed to change the firewall.".to_string());
    }
    if raw.contains("Error.AutomationSession") {
        return Err("The firewall can't be changed from an automation session.".to_string());
    }
    for marker in ["Error.Failed: ", "Error.Invalid: "] {
        if let Some((_, rest)) = raw.split_once(marker) {
            return Err(format!("The firewall said: {}", rest.trim()));
        }
    }
    Err(raw.to_string())
}

/// Query `io.github.nfuaos.Sharing1.GetState()`, returning `None` if unavailable.
pub fn get_service_state() -> Option<ServiceState> {
    let conn = connect_bus().ok()?;
    let reply = conn
        .call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE), "GetState", &())
        .ok()?;
    let json_str: String = reply.body().deserialize().ok()?;
    let val: Value = serde_json::from_str(&json_str).ok()?;
    let has_password = val.get("has_password").and_then(Value::as_bool);
    Some(ServiceState { has_password })
}

/// Query `io.github.nfuaos.Firewall1.GetFileSharing()`.
pub fn get_firewall_state() -> FirewallState {
    let conn = match connect_bus() {
        Ok(c) => c,
        Err(_) => return FirewallState::Unknown("no system bus here".to_string()),
    };
    match conn.call_method(
        Some(FW_NAME),
        FW_OBJ,
        Some(FW_IFACE),
        "GetFileSharing",
        &(),
    ) {
        Ok(reply) => match reply.body().deserialize::<bool>() {
            Ok(true) => FirewallState::Allowed,
            Ok(false) => FirewallState::Blocked,
            Err(e) => FirewallState::Unknown(e.to_string()),
        },
        Err(e) => {
            let text = e.to_string();
            if text.contains("ServiceUnknown")
                || text.contains("was not provided by any .service files")
                || text.contains("NameHasNoOwner")
            {
                FirewallState::NotInstalled
            } else {
                FirewallState::Unknown(text)
            }
        }
    }
}

/// Synchronously invoke a polkit-gated boolean method on `Sharing1` with
/// `ALLOW_INTERACTIVE_AUTHORIZATION`.
pub fn call_sharing_bool(method: &str, val: bool) -> Result<(), String> {
    let conn = connect_bus().map_err(|e| format!("The sharing service isn't reachable ({e})."))?;
    let proxy = zbus::blocking::Proxy::new(&conn, BUS_NAME, OBJ_PATH, IFACE)
        .map_err(|e| friendly_sharing_error(&e.to_string()))?;
    proxy
        .call_with_flags::<_, _, ()>(
            method,
            zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
            &(val,),
        )
        .map(|_| ())
        .map_err(|e| friendly_sharing_error(&e.to_string()))
}

/// Synchronously invoke `SetPassword(password)` on `Sharing1` with
/// `ALLOW_INTERACTIVE_AUTHORIZATION`, zeroizing the caller's copy afterward.
pub fn call_set_password(mut password: String) -> Result<(), String> {
    let res = (|| -> Result<(), String> {
        let conn =
            connect_bus().map_err(|e| format!("The sharing service isn't reachable ({e})."))?;
        let proxy = zbus::blocking::Proxy::new(&conn, BUS_NAME, OBJ_PATH, IFACE)
            .map_err(|e| friendly_sharing_error(&e.to_string()))?;
        proxy
            .call_with_flags::<_, _, ()>(
                "SetPassword",
                zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                &(password.as_str(),),
            )
            .map(|_| ())
            .map_err(|e| friendly_sharing_error(&e.to_string()))
    })();
    // Zeroize password memory before dropping.
    unsafe {
        let bytes = password.as_bytes_mut();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    password.clear();
    res
}

/// Synchronously invoke `io.github.nfuaos.Firewall1.SetFileSharing(on)` with
/// `ALLOW_INTERACTIVE_AUTHORIZATION`. Returns `Ok(())` on success OR if firewall
/// is not installed; `Err(msg)` on denial/failure.
pub fn call_firewall_set(on: bool) -> Result<(), String> {
    let conn = match connect_bus() {
        Ok(c) => c,
        Err(_) => {
            return Err("The firewall couldn't be reached (no system bus here).".to_string());
        }
    };
    let proxy = zbus::blocking::Proxy::new(&conn, FW_NAME, FW_OBJ, FW_IFACE)
        .map_err(|e| e.to_string())?;
    match proxy.call_with_flags::<_, _, ()>(
        "SetFileSharing",
        zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
        &(on,),
    ) {
        Ok(_) => Ok(()),
        Err(e) => friendly_fw_error(&e.to_string()),
    }
}

/// A single save step in the Control Panel `Advanced sharing settings` pipeline.
#[derive(Debug, Clone)]
pub enum SaveStep {
    UserGuests(bool),
    UserPublic(bool),
    RootBool(&'static str, bool),
    Firewall(bool),
}

/// Completion result from the background save worker.
#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub errors: Vec<String>,
    pub fw_errors: Vec<String>,
}

/// Execute `steps` in exact Python order on a background thread without blocking X11.
pub fn spawn_save_steps(steps: Vec<SaveStep>) -> Receiver<SaveOutcome> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut errors = Vec::new();
        let mut fw_errors = Vec::new();
        for step in steps {
            match step {
                SaveStep::UserGuests(guest_ok) => {
                    let conf = shares::Conf::load(None);
                    if let Err(e) = shares::set_guest_flags(guest_ok, &conf) {
                        errors.push(e);
                        break;
                    }
                }
                SaveStep::UserPublic(turn_on) => {
                    let conf = shares::Conf::load(None);
                    let pub_dir = shares::public_dir();
                    let res = if turn_on {
                        let existing = shares::read_shares(&conf);
                        let name = if shares::name_problem(shares::PUBLIC_NAME, &conf, &existing, &[])
                            .is_none()
                        {
                            shares::PUBLIC_NAME.to_string()
                        } else {
                            shares::unique_name(&pub_dir, &conf, &existing)
                        };
                        let guest = !conf.password_protected();
                        let acl = vec![
                            (shares::sid_of_me(), 'F'),
                            (shares::EVERYONE.to_string(), 'F'),
                        ];
                        shares::add_share(
                            &name,
                            &pub_dir,
                            &acl,
                            "Public folder",
                            guest,
                            false,
                            &conf,
                            false,
                        )
                    } else {
                        shares::stop_sharing(&pub_dir, &conf).map(|_| ())
                    };
                    if let Err(e) = res {
                        errors.push(e);
                        break;
                    }
                }
                SaveStep::RootBool(method, val) => {
                    if let Err(e) = call_sharing_bool(method, val) {
                        errors.push(e);
                        break;
                    }
                }
                SaveStep::Firewall(want) => {
                    if let Err(e) = call_firewall_set(want) {
                        fw_errors.push(e);
                    }
                }
            }
        }
        let _ = tx.send(SaveOutcome { errors, fw_errors });
    });
    rx
}

/// Run `SetFileSharing(true)` then `Firewall.SetFileSharing(true)` on a background thread
/// (used by the "Turn on file sharing" button on Network access page 2).
pub fn spawn_turn_on_sharing() -> Receiver<(Option<String>, Option<String>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Err(e) = call_sharing_bool("SetFileSharing", true) {
            let _ = tx.send((Some(e), None));
            return;
        }
        let fw_err = call_firewall_set(true).err();
        let _ = tx.send((None, fw_err));
    });
    rx
}

/// Run `SetPassword(pw)` on a background thread without blocking X11.
pub fn spawn_set_password(password: String) -> Receiver<Result<(), String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = call_set_password(password);
        let _ = tx.send(res);
    });
    rx
}
