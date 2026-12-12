//! D-Bus client for the `io.github.nfuaos.Cleanup1` root helper using `zbus::blocking`.
//!
//! Direct 1:1 port of `nfua_cleanup/client.py`: supports `$NFUA_CLEANUP_BUS_ADDRESS`
//! for private test buses and maps every helper error kind to user-facing words.

use std::env;
use std::fmt;

use serde_json::Value;
use zbus::blocking::{Connection, Proxy};

pub const BUS_NAME: &str = "io.github.nfuaos.Cleanup1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Cleanup1";
pub const IFACE: &str = "io.github.nfuaos.Cleanup1";
const ERR_PREFIX: &str = "io.github.nfuaos.Cleanup1.Error.";

pub const MSG_NOT_AUTHORIZED: &str =
    "Disk Cleanup was not given permission to clean up system files.";
pub const MSG_DISMISSED: &str =
    "The password prompt was closed. No system files were deleted.";
pub const MSG_AUTOMATION: &str =
    "System files cannot be cleaned from an automation session.";
pub const MSG_BUSY: &str =
    "The clean-up helper is answering many requests at once. Try again in a moment.";

#[derive(Debug, Clone)]
pub struct ServiceError {
    pub kind: String,
    pub message: String,
}

impl ServiceError {
    pub fn words(&self) -> String {
        match self.kind.as_str() {
            "NotAuthorized" => MSG_NOT_AUTHORIZED.to_string(),
            "Dismissed" => MSG_DISMISSED.to_string(),
            "AutomationSession" => MSG_AUTOMATION.to_string(),
            "Busy" => MSG_BUSY.to_string(),
            "Invalid" => format!("The request was not accepted: {}", self.message),
            "Failed" => format!("The clean-up did not finish: {}", self.message),
            _ => self.message.clone(),
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.words())
    }
}

impl std::error::Error for ServiceError {}

fn open_connection(address: Option<&str>) -> Result<Connection, ServiceError> {
    let addr = address
        .map(ToString::to_string)
        .or_else(|| env::var("NFUA_CLEANUP_BUS_ADDRESS").ok().filter(|s| !s.is_empty()));
    let res = match addr {
        Some(a) => zbus::blocking::connection::Builder::address(a.as_str())
            .map_err(|e| ServiceError {
                kind: "Failed".into(),
                message: e.to_string(),
            })?
            .build(),
        None => Connection::system(),
    };
    res.map_err(|e| ServiceError {
        kind: "Failed".into(),
        message: e.to_string(),
    })
}

fn map_zbus_error(err: zbus::Error) -> ServiceError {
    if let zbus::Error::MethodError(name, msg, _) = err {
        let err_name = name.as_str();
        let clean_msg = msg.unwrap_or_default();
        if let Some(kind) = err_name.strip_prefix(ERR_PREFIX) {
            return ServiceError {
                kind: kind.to_string(),
                message: clean_msg,
            };
        }
        return ServiceError {
            kind: "Failed".to_string(),
            message: if clean_msg.is_empty() {
                err_name.to_string()
            } else {
                clean_msg
            },
        };
    }
    ServiceError {
        kind: "Failed".to_string(),
        message: err.to_string(),
    }
}

/// True when `io.github.nfuaos.Cleanup1` is running or activatable on the system (or test) bus.
pub fn installed(address: Option<&str>) -> bool {
    let Ok(conn) = open_connection(address) else {
        return false;
    };
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) else {
        return false;
    };
    if let Ok(names) = proxy.call::<_, _, Vec<String>>("ListActivatableNames", &()) {
        if names.iter().any(|n| n == BUS_NAME) {
            return true;
        }
    }
    proxy
        .call::<_, _, bool>("NameHasOwner", &(BUS_NAME,))
        .unwrap_or(false)
}

pub struct CleanupClient {
    conn: Connection,
}

impl CleanupClient {
    pub fn connect(address: Option<&str>) -> Result<Self, ServiceError> {
        Ok(Self {
            conn: open_connection(address)?,
        })
    }

    fn proxy(&self) -> Result<Proxy<'_>, ServiceError> {
        Proxy::new(&self.conn, BUS_NAME, OBJ_PATH, IFACE).map_err(map_zbus_error)
    }

    pub fn authorize(&self) -> Result<bool, ServiceError> {
        let proxy = self.proxy()?;
        proxy.call::<_, _, bool>("Authorize", &()).map_err(map_zbus_error)
    }

    pub fn clean(&self, category: &str, options: &Value) -> Result<Value, ServiceError> {
        let proxy = self.proxy()?;
        let opts_json = serde_json::to_string(options).unwrap_or_else(|_| "{}".to_string());
        let raw: String = proxy
            .call("Clean", &(category, opts_json.as_str()))
            .map_err(map_zbus_error)?;
        serde_json::from_str(&raw).map_err(|e| ServiceError {
            kind: "Failed".into(),
            message: format!("invalid helper response: {e}"),
        })
    }
}

/// App Installer's kernel plan (`io.github.nfuaos.Install1.KernelPlan`, read-only, no password): the
/// one place that decides which kernels may go. `None` when the helper cannot be asked.
pub fn kernel_plan() -> Option<Value> {
    let conn = Connection::system().ok()?;
    let proxy = Proxy::new(&conn, "io.github.nfuaos.Install1", "/io/github/nfuaos/Install1", "io.github.nfuaos.Install1").ok()?;
    let text: String = proxy.call("KernelPlan", &("{}",)).ok()?;
    serde_json::from_str::<Value>(&text).ok().filter(Value::is_object)
}
