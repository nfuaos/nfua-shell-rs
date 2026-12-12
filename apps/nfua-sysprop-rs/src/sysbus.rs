//! Native D-Bus clients (`zbus::blocking`) for `io.github.nfuaos.SysProp1`,
//! `org.freedesktop.hostname1`, `org.freedesktop.timedate1`, and `org.freedesktop.systemd1`,
//! plus strict automation / test-harness read-only gating matching `sysbus.py` 1:1.

use crate::rules;
use nfua_common_rs::paths;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::task::Poll;
use std::time::{Duration, Instant};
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
    /// Technical lines shown under the message (unit state, the bus error).
    pub detail: Vec<String>,
}

impl ServiceError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            detail: Vec::new(),
        }
    }

    pub fn with_detail(mut self, line: impl Into<String>) -> Self {
        self.detail.push(line.into());
        self
    }
}

/// Longest wait for a query (no password dialog).
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(25);
/// Longest wait for a change: the password dialog plus the change itself.
pub const CHANGE_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest wait for a start or stop job of a unit to finish.
pub const JOB_TIMEOUT: Duration = Duration::from_secs(20);
/// What a call that ran out of time reports.
pub const NO_ANSWER: &str = "The system did not answer in time.";

/// Runs `fut` to completion, or gives up with a `TimedOut` I/O error after `limit`.
pub fn bounded<T>(fut: impl Future<Output = zbus::Result<T>>, limit: Duration) -> zbus::Result<T> {
    let mut fut = pin!(fut);
    let mut timer = async_io::Timer::after(limit);
    async_io::block_on(std::future::poll_fn(|cx| {
        if let Poll::Ready(r) = fut.as_mut().poll(cx) {
            return Poll::Ready(r);
        }
        if std::pin::Pin::new(&mut timer).poll(cx).is_ready() {
            return Poll::Ready(Err(timed_out()));
        }
        Poll::Pending
    }))
}

fn timed_out() -> zbus::Error {
    zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::new(std::io::ErrorKind::TimedOut, NO_ANSWER)))
}

/// The call ran out of time ([`bounded`]).
pub fn is_timeout(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut)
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

/// Strict automation detection: checks `nfua_common_rs::paths::in_automation()` plus the
/// agent-session and vendor-agent prefixes (hashed, see `agent_gate`).
pub fn in_automation() -> bool {
    if paths::in_automation() {
        return true;
    }
    env::vars_os().any(|(k, v)| {
        !v.is_empty() && nfua_common_rs::agent_gate::is_secret_env_key(k.as_encoded_bytes())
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

/// The system bus (or the stand-in bus); refused inside a test harness.
pub fn system_connection() -> Result<Connection, ServiceError> {
    connect_bus(false)
}

/// A well-known name on the system bus is owned or can be bus-activated.
pub fn system_name_available(name: &str) -> bool {
    connect_bus(false).is_ok_and(|c| dbus_has_name(&c, name))
}

fn map_zbus_err(e: zbus::Error, err_prefix: Option<&str>) -> ServiceError {
    if is_timeout(&e) {
        return ServiceError::new("NoReply", NO_ANSWER);
    }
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

/// One method call with a bounded wait: [`QUERY_TIMEOUT`], or [`CHANGE_TIMEOUT`] when polkit may
/// show its password dialog (`interactive`).
#[allow(clippy::too_many_arguments)]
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
    let (flags, limit) = if interactive {
        (zbus::proxy::MethodFlags::AllowInteractiveAuth.into(), CHANGE_TIMEOUT)
    } else {
        (Default::default(), QUERY_TIMEOUT)
    };
    let out: Option<R> = bounded(proxy.inner().call_with_flags(method, flags, body), limit)
        .map_err(|e| map_zbus_err(e, err_prefix))?;
    out.ok_or_else(|| ServiceError::new("NoReply", "empty D-Bus reply"))
}

#[allow(clippy::too_many_arguments)]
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
    call_typed::<_, ()>(conn, dest, path, iface, method, body, interactive, err_prefix)
}

fn dbus_has_name(conn: &Connection, name: &str) -> bool {
    let bus = |method: &'static str| {
        conn.inner().call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            method,
            &(),
        )
    };
    let owned = bounded(
        conn.inner().call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(name,),
        ),
        QUERY_TIMEOUT,
    );
    if let Ok(reply) = owned {
        if let Ok(true) = reply.body().deserialize::<bool>() {
            return true;
        }
    }
    if let Ok(reply) = bounded(bus("ListActivatableNames"), QUERY_TIMEOUT) {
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

    /// Queue a start job; returns once systemd accepted it (not when the unit runs).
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

    /// Start `unit` and wait (at most [`JOB_TIMEOUT`]) until it is really active.
    pub fn start_and_wait(&self, unit: &str) -> Result<(), ServiceError> {
        self.run_job("StartUnit", unit, true)
    }

    /// Stop `unit` and wait (at most [`JOB_TIMEOUT`]) until it is really down.
    pub fn stop_and_wait(&self, unit: &str) -> Result<(), ServiceError> {
        self.run_job("StopUnit", unit, false)
    }

    fn run_job(&self, method: &str, unit: &str, want_active: bool) -> Result<(), ServiceError> {
        let conn = connect_bus(self.user)?;
        let job: OwnedObjectPath = call_typed(
            &conn,
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            method,
            &(unit, "replace"),
            true,
            None,
        )?;
        let t0 = Instant::now();
        wait_for_job(
            unit,
            want_active,
            JOB_TIMEOUT,
            || unit_snapshot(&conn, unit, &job),
            || t0.elapsed(),
            || std::thread::sleep(Duration::from_millis(100)),
        )
    }

    /// Enable the unit file, then make systemd reload. A failed reload is reported as
    /// `ReloadFailed`: the unit file is already enabled then.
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
        reload(&conn)
    }

    /// Disable the unit file, then make systemd reload (a failed reload is `ReloadFailed`).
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
        reload(&conn)
    }
}

/// What systemd says after a unit file change was saved.
pub const RELOAD_FAILED: &str = "The change was saved, but systemd did not reload its settings.";

fn reload(conn: &Connection) -> Result<(), ServiceError> {
    call_void(
        conn,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "Reload",
        &(),
        true,
        None,
    )
    .map_err(|e| ServiceError::new("ReloadFailed", RELOAD_FAILED).with_detail(format!("{}: {}", e.kind, e.message)))
}

/// One look at a unit while its job runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitSnapshot {
    /// The job object still exists.
    pub job_running: bool,
    pub active: String,
    pub sub: String,
    /// The unit's `Result` (`success`, `exit-code`, `timeout`, ...).
    pub result: String,
}

/// Where a start / stop job stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobVerdict {
    Pending,
    Done,
    Failed,
    TimedOut,
}

/// Decide from one snapshot. A start is done once the unit is `active`; a stop once it is
/// `inactive` or `failed`. A finished job that did not get there failed.
pub fn judge_job(want_active: bool, snap: &UnitSnapshot, timed_out: bool) -> JobVerdict {
    let reached = if want_active {
        snap.active == "active"
    } else {
        matches!(snap.active.as_str(), "inactive" | "failed")
    };
    if reached {
        JobVerdict::Done
    } else if (want_active && snap.active == "failed") || !snap.job_running {
        JobVerdict::Failed
    } else if timed_out {
        JobVerdict::TimedOut
    } else {
        JobVerdict::Pending
    }
}

pub const START_FAILED: &str = "The service did not start.";
pub const STOP_FAILED: &str = "The service did not stop.";
pub const START_SLOW: &str = "The service did not finish starting in time.";
pub const STOP_SLOW: &str = "The service did not finish stopping in time.";

/// Poll `snapshot` until the job is done, failed, or `limit` has passed.
pub fn wait_for_job(
    unit: &str,
    want_active: bool,
    limit: Duration,
    mut snapshot: impl FnMut() -> Result<UnitSnapshot, ServiceError>,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(),
) -> Result<(), ServiceError> {
    loop {
        let snap = snapshot()?;
        let line = || {
            let result = if snap.result.is_empty() { String::new() } else { format!(", result: {}", snap.result) };
            format!("{unit}: {} ({}{result})", snap.active, snap.sub)
        };
        match judge_job(want_active, &snap, elapsed() >= limit) {
            JobVerdict::Pending => pause(),
            JobVerdict::Done => return Ok(()),
            JobVerdict::Failed => {
                let msg = if want_active { START_FAILED } else { STOP_FAILED };
                return Err(ServiceError::new("Failed", msg).with_detail(line()));
            }
            JobVerdict::TimedOut => {
                let msg = if want_active { START_SLOW } else { STOP_SLOW };
                return Err(ServiceError::new("Timeout", msg).with_detail(line()));
            }
        }
    }
}

/// The job and unit state right now (system or user bus).
fn unit_snapshot(conn: &Connection, unit: &str, job: &OwnedObjectPath) -> Result<UnitSnapshot, ServiceError> {
    // The job first: once it is gone, the unit state read next is the final one.
    let job_running = call_typed::<_, OwnedValue>(
        conn,
        "org.freedesktop.systemd1",
        job.as_str(),
        "org.freedesktop.DBus.Properties",
        "Get",
        &("org.freedesktop.systemd1.Job", "State"),
        false,
        None,
    )
    .is_ok();
    let path: OwnedObjectPath = call_typed(
        conn,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "LoadUnit",
        &(unit,),
        false,
        None,
    )?;
    let get_all = |iface: &str| {
        call_typed::<_, HashMap<String, OwnedValue>>(
            conn,
            "org.freedesktop.systemd1",
            path.as_str(),
            "org.freedesktop.DBus.Properties",
            "GetAll",
            &(iface,),
            false,
            None,
        )
    };
    let props = get_all("org.freedesktop.systemd1.Unit")?;
    let kind = if unit.ends_with(".socket") { "Socket" } else { "Service" };
    let result = get_all(&format!("org.freedesktop.systemd1.{kind}"))
        .map(|p| prop_str(&p, "Result"))
        .unwrap_or_default();
    Ok(UnitSnapshot { job_running, active: prop_str(&props, "ActiveState"), sub: prop_str(&props, "SubState"), result })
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

    fn snap(job_running: bool, active: &str) -> UnitSnapshot {
        UnitSnapshot { job_running, active: active.into(), sub: "x".into(), result: String::new() }
    }

    #[test]
    fn job_verdicts_for_start_and_stop() {
        use JobVerdict::*;
        // Start: active is done; failed or a finished job short of active is a failure.
        assert_eq!(judge_job(true, &snap(true, "activating"), false), Pending);
        assert_eq!(judge_job(true, &snap(true, "active"), false), Done);
        assert_eq!(judge_job(false, &snap(false, "inactive"), true), Done, "done wins over the clock");
        assert_eq!(judge_job(true, &snap(false, "active"), false), Done);
        assert_eq!(judge_job(true, &snap(true, "failed"), false), Failed);
        assert_eq!(judge_job(true, &snap(false, "inactive"), false), Failed);
        assert_eq!(judge_job(true, &snap(false, "activating"), false), Failed, "auto-restart loop, no job");
        assert_eq!(judge_job(true, &snap(true, "activating"), true), TimedOut);
        // Stop: inactive or failed is down.
        assert_eq!(judge_job(false, &snap(true, "deactivating"), false), Pending);
        assert_eq!(judge_job(false, &snap(true, "failed"), false), Done);
        assert_eq!(judge_job(false, &snap(false, "active"), false), Failed, "started again");
        assert_eq!(judge_job(false, &snap(true, "deactivating"), true), TimedOut);
    }

    #[test]
    fn job_wait_polls_until_done_failed_or_out_of_time() {
        let run = |want: bool, seq: Vec<UnitSnapshot>, limit_polls: u32| {
            let mut seq = seq.into_iter();
            let mut last = None;
            let polls = std::cell::Cell::new(0u32);
            let mut paused = 0u32;
            let r = wait_for_job(
                "ssh.service",
                want,
                Duration::from_secs(20),
                || {
                    polls.set(polls.get() + 1);
                    let s = seq.next().or(last.clone()).unwrap();
                    last = Some(s.clone());
                    Ok(s)
                },
                || Duration::from_secs(if polls.get() >= limit_polls { 20 } else { 0 }),
                || paused += 1,
            );
            (r, paused)
        };
        let (r, paused) = run(true, vec![snap(true, "activating"), snap(true, "activating"), snap(false, "active")], 99);
        assert!(r.is_ok());
        assert_eq!(paused, 2);
        // The unit failed: the real state comes through.
        let mut failed = snap(false, "failed");
        failed.sub = "failed".into();
        failed.result = "exit-code".into();
        let (r, _) = run(true, vec![snap(true, "activating"), failed], 99);
        let e = r.unwrap_err();
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("Failed", START_FAILED));
        assert_eq!(e.detail, ["ssh.service: failed (failed, result: exit-code)"]);
        // Never finishes: bounded.
        let (r, paused) = run(true, vec![snap(true, "activating")], 5);
        let e = r.unwrap_err();
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("Timeout", START_SLOW));
        assert_eq!(paused, 4);
        let (r, _) = run(false, vec![snap(true, "deactivating")], 3);
        assert_eq!(r.unwrap_err().message, STOP_SLOW);
        // The bus fails mid-wait: that error, at once.
        let r = wait_for_job("x", true, Duration::from_secs(1), || Err(ServiceError::new("Bus", "gone")), || Duration::ZERO, || {});
        assert_eq!(r.unwrap_err().kind, "Bus");
    }

    #[test]
    fn bounded_calls_give_up_on_a_silent_service() {
        let Some(bus) = crate::test_bus::PrivateBus::start() else {
            eprintln!("dbus-daemon not available: skipped");
            return;
        };
        // Owns a name, never answers.
        let silent = bus.connect();
        silent.request_name("io.github.nfuaos.Silent1").unwrap();
        let conn = bus.connect();
        let proxy = zbus::blocking::Proxy::new(&conn, "io.github.nfuaos.Silent1", "/x", "io.github.nfuaos.Silent1").unwrap();
        let t0 = Instant::now();
        let r: zbus::Result<String> = bounded(proxy.inner().call("Get", &()), Duration::from_millis(200));
        let e = r.unwrap_err();
        assert!(is_timeout(&e), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        let mapped = map_zbus_err(e, None);
        assert_eq!((mapped.kind.as_str(), mapped.message.as_str()), ("NoReply", NO_ANSWER));
        // A quick answer passes through unchanged.
        let ask = async {
            let reply = conn
                .inner()
                .call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "NameHasOwner", &("io.github.nfuaos.Silent1",))
                .await?;
            reply.body().deserialize::<bool>()
        };
        assert!(bounded(ask, Duration::from_secs(5)).unwrap());
        drop(silent);
    }

    #[test]
    fn test_agent_automation_gate() {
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
