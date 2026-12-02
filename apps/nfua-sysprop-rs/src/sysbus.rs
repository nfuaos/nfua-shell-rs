//! Native D-Bus clients (`zbus::blocking`) for `io.github.nfuaos.SysProp1`,
//! `org.freedesktop.hostname1`, `org.freedesktop.timedate1`, and `org.freedesktop.systemd1`,
//! plus strict automation / test-harness read-only gating matching `sysbus.py` 1:1.

use crate::rules;
use nfua_common_rs::paths;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt;
use std::path::PathBuf;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

pub const SERVICE_COPY: &str = "/usr/local/libexec/nfua-sysprop/nfua-sysprop-service";
pub const PACKAGED_COPY: &str = "/usr/libexec/nfua/nfua-sysprop-service";
pub const STATE_DIR: &str = "/var/lib/nfua-sysprop";

pub const INSTALL_HINT: &str = "The System Properties helper is not installed: run nfua-sysprop's installer.";
pub const AUTOMATION_GATE: &str = concat!(
    "Started from an automation session (agent marker variables): this window only ",
    "shows the settings. To change something, open System Properties from the Start menu, ",
    "the Control Panel or the Run box (sysdm.cpl)."
);

#[derive(Debug, Clone)]
pub struct ServiceError {
    pub kind: String,
    pub message: String,
}

impl ServiceError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

pub fn stand_in(user: bool) -> Option<String> {
    let key = if user {
        "NFUA_SYSPROP_USER_BUS_ADDRESS"
    } else {
        "NFUA_SYSPROP_BUS_ADDRESS"
    };
    env::var(key).ok().filter(|v| !v.is_empty())
}

pub fn in_harness() -> bool {
    ["NFUA_HARNESS", "NFUA_COMMON_RESTART_TEST", "NFUA_NO_BUS", "NFUA_HIDDEN_DISPLAY"]
        .iter()
        .any(|k| env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

/// Strict automation detection: checks `nfua_common_rs::paths::in_automation()` plus
/// standard agent prefixes (`CLAUDE`, `ANTHROPIC_`, `ANTIGRAVITY_`).
pub fn in_automation() -> bool {
    if paths::in_automation() {
        return true;
    }
    env::vars().any(|(k, v)| {
        !v.is_empty()
            && (k.starts_with("CLAUDE")
                || k.starts_with("ANTHROPIC_")
                || k.starts_with("ANTIGRAVITY_"))
    })
}

/// Returns `None` when mutations are allowed, or `Some(reason)` when gated read-only.
pub fn gate() -> Option<String> {
    if stand_in(false).is_some() {
        return None;
    }
    if env::var("NFUA_SYSPROP_READONLY")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_SYSPROP_READONLY): nothing is changed.".into());
    }
    if in_harness() {
        return Some("Inside a test harness only the stand-in services may be changed.".into());
    }
    if in_automation() {
        return Some(AUTOMATION_GATE.into());
    }
    None
}

/// Resolve a system file path, prefixing `$NFUA_SYSPROP_ROOT` when stand-in bus or test root is set.
pub fn real_path(path: &str) -> PathBuf {
    let root = env::var("NFUA_SYSPROP_ROOT")
        .ok()
        .filter(|v| !v.is_empty())
        .filter(|_| stand_in(false).is_some() || in_harness());
    if let Some(r) = root {
        PathBuf::from(r).join(path.trim_start_matches('/'))
    } else {
        PathBuf::from(path)
    }
}

pub fn state_file(name: &str) -> PathBuf {
    real_path(&format!("{STATE_DIR}/{name}"))
}

pub fn helper_copy_exists() -> Option<PathBuf> {
    for p in [PACKAGED_COPY, SERVICE_COPY] {
        let pb = real_path(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Connection wrapper
// ---------------------------------------------------------------------------

fn connect_bus(user: bool) -> Result<Connection, ServiceError> {
    if let Some(addr) = stand_in(user) {
        let builder = zbus::blocking::connection::Builder::address(addr.as_str())
            .map_err(|e| ServiceError::new("Bus", e.to_string()))?;
        return builder
            .build()
            .map_err(|e| ServiceError::new("Bus", e.to_string()));
    }
    if in_harness() {
        return Err(ServiceError::new(
            "Refused",
            "inside a test harness the real buses are not used",
        ));
    }
    let res = if user {
        Connection::session()
    } else {
        Connection::system()
    };
    res.map_err(|e| ServiceError::new("Bus", e.to_string()))
}

fn map_zbus_err(e: zbus::Error, err_prefix: Option<&str>) -> ServiceError {
    if let zbus::Error::MethodError(name, detail, _) = &e {
        let remote = name.as_str();
        let msg = detail.clone().unwrap_or_else(|| remote.to_string());
        if let Some(pref) = err_prefix {
            if let Some(kind) = remote.strip_prefix(pref) {
                return ServiceError::new(kind, msg);
            }
        }
        if matches!(
            remote,
            "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"
        ) {
            return ServiceError::new("NotInstalled", msg);
        }
        if matches!(
            remote,
            "org.freedesktop.DBus.Error.AccessDenied"
                | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
        ) {
            return ServiceError::new("NotAuthorized", msg);
        }
        if remote == "org.freedesktop.DBus.Error.NoReply" || remote.contains("Timeout") {
            return ServiceError::new("NoReply", msg);
        }
        return ServiceError::new("Bus", msg);
    }
    ServiceError::new("Bus", e.to_string())
}

fn call_typed<B, R>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
    interactive: bool,
    err_prefix: Option<&str>,
) -> Result<R, ServiceError>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
{
    let proxy = zbus::blocking::Proxy::new(conn, dest, path, iface)
        .map_err(|e| map_zbus_err(e, err_prefix))?;
    if interactive {
        let out: Option<R> = proxy
            .call_with_flags(
                method,
                zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                body,
            )
            .map_err(|e| map_zbus_err(e, err_prefix))?;
        out.ok_or_else(|| ServiceError::new("NoReply", "empty D-Bus reply"))
    } else {
        proxy
            .call(method, body)
            .map_err(|e| map_zbus_err(e, err_prefix))
    }
}

fn call_void<B>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
    interactive: bool,
    err_prefix: Option<&str>,
) -> Result<(), ServiceError>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let proxy = zbus::blocking::Proxy::new(conn, dest, path, iface)
        .map_err(|e| map_zbus_err(e, err_prefix))?;
    if interactive {
        let _: Option<()> = proxy
            .call_with_flags(
                method,
                zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                body,
            )
            .map_err(|e| map_zbus_err(e, err_prefix))?;
        Ok(())
    } else {
        let _: () = proxy
            .call(method, body)
            .map_err(|e| map_zbus_err(e, err_prefix))?;
        Ok(())
    }
}

fn dbus_has_name(conn: &Connection, name: &str) -> bool {
    if let Ok(reply) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    ) {
        if let Ok(true) = reply.body().deserialize::<bool>() {
            return true;
        }
    }
    if let Ok(reply) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListActivatableNames",
        &(),
    ) {
        if let Ok(names) = reply.body().deserialize::<Vec<String>>() {
            return names.iter().any(|n| n == name);
        }
    }
    false
}

fn json_to_variant(v: &Value) -> zbus::zvariant::Value<'static> {
    match v {
        Value::Bool(b) => zbus::zvariant::Value::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                zbus::zvariant::Value::I32(i as i32)
            } else {
                zbus::zvariant::Value::Str(n.to_string().into())
            }
        }
        Value::String(s) => zbus::zvariant::Value::Str(s.clone().into()),
        _ => zbus::zvariant::Value::Str(v.to_string().into()),
    }
}

// ---------------------------------------------------------------------------
// Root Helper (`io.github.nfuaos.SysProp1`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct HelperClient;

impl HelperClient {
    pub fn installed(&self) -> bool {
        let Ok(conn) = connect_bus(false) else {
            return false;
        };
        dbus_has_name(&conn, rules::BUS_NAME)
    }

    pub fn boot_state(&self) -> Result<Value, ServiceError> {
        let conn = connect_bus(false)?;
        let s: String = call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "GetBootEntries",
            &(),
            false,
            Some(rules::ERR_PREFIX),
        )?;
        serde_json::from_str(&s).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn preview_boot(&self, req: &serde_json::Map<String, Value>) -> Result<String, ServiceError> {
        let conn = connect_bus(false)?;
        let map: HashMap<String, zbus::zvariant::Value<'static>> = req
            .iter()
            .map(|(k, v)| (k.clone(), json_to_variant(v)))
            .collect();
        call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "PreviewBootSettings",
            &(map,),
            false,
            Some(rules::ERR_PREFIX),
        )
    }

    pub fn set_boot(&self, req: &serde_json::Map<String, Value>) -> Result<Value, ServiceError> {
        let conn = connect_bus(false)?;
        let map: HashMap<String, zbus::zvariant::Value<'static>> = req
            .iter()
            .map(|(k, v)| (k.clone(), json_to_variant(v)))
            .collect();
        let s: String = call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "SetBootSettings",
            &(map,),
            true,
            Some(rules::ERR_PREFIX),
        )?;
        serde_json::from_str(&s).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn probe_others(&self) -> Result<Value, ServiceError> {
        let conn = connect_bus(false)?;
        let s: String = call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "ProbeOtherSystems",
            &(),
            true,
            Some(rules::ERR_PREFIX),
        )?;
        serde_json::from_str(&s).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn set_system_env(
        &self,
        set_vars: &BTreeMap<String, String>,
        remove: &[String],
        confirmed: &[String],
        base: &str,
    ) -> Result<String, ServiceError> {
        let conn = connect_bus(false)?;
        let map: HashMap<String, String> = set_vars
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "SetSystemEnvironment",
            &(map, remove, confirmed, base),
            true,
            Some(rules::ERR_PREFIX),
        )
    }

    pub fn set_computer_name(&self, name: &str, base: &str) -> Result<Value, ServiceError> {
        let conn = connect_bus(false)?;
        let s: String = call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "SetComputerName",
            &(name, base),
            true,
            Some(rules::ERR_PREFIX),
        )?;
        serde_json::from_str(&s).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn tidy_hosts(&self) -> Result<bool, ServiceError> {
        let conn = connect_bus(false)?;
        call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "TidyHosts",
            &(),
            true,
            Some(rules::ERR_PREFIX),
        )
    }

    pub fn mitigations(&self) -> Result<rules::MitigationsState, ServiceError> {
        let conn = connect_bus(false)?;
        let s: String = call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "GetMitigations",
            &(),
            false,
            Some(rules::ERR_PREFIX),
        )?;
        serde_json::from_str(&s).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn set_mitigations(&self, enabled: bool, base: &str) -> Result<Value, ServiceError> {
        let conn = connect_bus(false)?;
        let s: String = call_typed(
            &conn,
            rules::BUS_NAME,
            rules::OBJ_PATH,
            rules::IFACE_NAME,
            "SetMitigations",
            &(enabled, base),
            true,
            Some(rules::ERR_PREFIX),
        )?;
        serde_json::from_str(&s).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Hostnamed (`org.freedesktop.hostname1`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct HostnamedClient;

impl HostnamedClient {
    pub fn pretty(&self) -> Result<String, ServiceError> {
        let conn = connect_bus(false)?;
        let v: OwnedValue = call_typed(
            &conn,
            "org.freedesktop.hostname1",
            "/org/freedesktop/hostname1",
            "org.freedesktop.DBus.Properties",
            "Get",
            &("org.freedesktop.hostname1", "PrettyHostname"),
            false,
            None,
        )?;
        String::try_from(v).map_err(|e| ServiceError::new("Bus", e.to_string()))
    }

    pub fn set_pretty(&self, value: &str) -> Result<(), ServiceError> {
        let conn = connect_bus(false)?;
        call_void(
            &conn,
            "org.freedesktop.hostname1",
            "/org/freedesktop/hostname1",
            "org.freedesktop.hostname1",
            "SetPrettyHostname",
            &(value, true),
            true,
            None,
        )
    }
}

// ---------------------------------------------------------------------------
// Timedated (`org.freedesktop.timedate1`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ClockState {
    pub local_rtc: bool,
    pub ntp: bool,
    pub timezone: String,
}

#[derive(Debug, Default, Clone)]
pub struct TimedatedClient;

impl TimedatedClient {
    pub fn state(&self) -> Result<ClockState, ServiceError> {
        let conn = connect_bus(false)?;
        let props: HashMap<String, OwnedValue> = call_typed(
            &conn,
            "org.freedesktop.timedate1",
            "/org/freedesktop/timedate1",
            "org.freedesktop.DBus.Properties",
            "GetAll",
            &("org.freedesktop.timedate1",),
            false,
            None,
        )?;
        let local_rtc = props
            .get("LocalRTC")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let ntp = props
            .get("NTP")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let timezone = props
            .get("Timezone")
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default();
        Ok(ClockState {
            local_rtc,
            ntp,
            timezone,
        })
    }

    pub fn set_local_rtc(&self, local: bool) -> Result<(), ServiceError> {
        let conn = connect_bus(false)?;
        call_void(
            &conn,
            "org.freedesktop.timedate1",
            "/org/freedesktop/timedate1",
            "org.freedesktop.timedate1",
            "SetLocalRTC",
            &(local, false, true),
            true,
            None,
        )
    }
}

// ---------------------------------------------------------------------------
// Systemd (`org.freedesktop.systemd1`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SystemdClient {
    pub user: bool,
}

impl SystemdClient {
    pub fn new(user: bool) -> Self {
        Self { user }
    }

    pub fn unit_props(
        &self,
        unit: &str,
        ifaces: &[&str],
    ) -> Result<HashMap<String, OwnedValue>, ServiceError> {
        let conn = connect_bus(self.user)?;
        let unit_path: OwnedObjectPath = call_typed(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "LoadUnit",
            &(unit,),
            false,
            None,
        )?;
        let mut all = HashMap::new();
        for iface in ifaces {
            let full = format!("org.freedesktop.systemd1.{iface}");
            if let Ok(map) = call_typed::<_, HashMap<String, OwnedValue>>(
                &conn,
                "org.freedesktop.systemd1",
                unit_path.as_str(),
                "org.freedesktop.DBus.Properties",
                "GetAll",
                &(full.as_str(),),
                false,
                None,
            ) {
                all.extend(map);
            }
        }
        Ok(all)
    }

    pub fn start(&self, unit: &str) -> Result<(), ServiceError> {
        let conn = connect_bus(self.user)?;
        let _: OwnedObjectPath = call_typed(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartUnit",
            &(unit, "replace"),
            true,
            None,
        )?;
        Ok(())
    }

    pub fn stop(&self, unit: &str) -> Result<(), ServiceError> {
        let conn = connect_bus(self.user)?;
        let _: OwnedObjectPath = call_typed(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StopUnit",
            &(unit, "replace"),
            true,
            None,
        )?;
        Ok(())
    }

    pub fn enable(&self, unit: &str) -> Result<(), ServiceError> {
        let conn = connect_bus(self.user)?;
        let units = vec![unit];
        let _: (bool, Vec<(String, String, String)>) = call_typed(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "EnableUnitFiles",
            &(units, false, true),
            true,
            None,
        )?;
        let _ = call_void(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Reload",
            &(),
            true,
            None,
        );
        Ok(())
    }

    pub fn disable(&self, unit: &str) -> Result<(), ServiceError> {
        let conn = connect_bus(self.user)?;
        let units = vec![unit];
        let _: Vec<(String, String, String)> = call_typed(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "DisableUnitFiles",
            &(units, false),
            true,
            None,
        )?;
        let _ = call_void(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Reload",
            &(),
            true,
            None,
        );
        Ok(())
    }
}

pub fn prop_str(props: &HashMap<String, OwnedValue>, key: &str) -> String {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
        .unwrap_or_default()
}

pub fn prop_u64(props: &HashMap<String, OwnedValue>, key: &str) -> Option<u64> {
    props
        .get(key)
        .and_then(|v| u64::try_from(v).ok())
        .filter(|&x| x > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_real_path_prefix_when_harness() {
        env::set_var("NFUA_HARNESS", "1");
        env::set_var("NFUA_SYSPROP_ROOT", "/tmp/fake-root-sp");
        assert_eq!(real_path("/etc/hostname"), Path::new("/tmp/fake-root-sp/etc/hostname"));
        env::remove_var("NFUA_SYSPROP_ROOT");
        env::remove_var("NFUA_HARNESS");
    }

    #[test]
    fn test_claude_automation_gate() {
        let prev_bus = env::var_os("NFUA_SYSPROP_BUS_ADDRESS");
        env::remove_var("NFUA_SYSPROP_BUS_ADDRESS");
        env::set_var("CLAUDE_CODE_TEST_MARKER", "1");
        assert!(in_automation());
        assert!(gate().is_some());
        env::remove_var("CLAUDE_CODE_TEST_MARKER");
        if let Some(v) = prev_bus {
            env::set_var("NFUA_SYSPROP_BUS_ADDRESS", v);
        }
    }
}
