//! Native blocking `zbus` NetworkManager D-Bus client with strict `gate` enforcement.

use crate::consts as K;
use crate::gate;
use std::collections::HashMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

pub type RawProfile = HashMap<String, HashMap<String, OwnedValue>>;

#[derive(Debug, Clone)]
pub struct NmError {
    pub kind: String,
    pub message: String,
}

impl NmError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }

    pub fn from_zbus(err: zbus::Error) -> Self {
        let msg = err.to_string();
        let kind = if msg.contains("AccessDenied") || msg.contains("PermissionDenied") {
            "Denied"
        } else if msg.contains("ServiceUnknown") || msg.contains("NameHasNoOwner") {
            "NotRunning"
        } else if msg.contains("NoReply") || msg.contains("Timeout") {
            "Timeout"
        } else if msg.contains("Invalid") {
            "Invalid"
        } else if msg.contains("UnknownMethod") || msg.contains("UnknownObject") {
            "Unknown"
        } else {
            "Failed"
        };
        Self::new(kind, msg)
    }
}

impl fmt::Display for NmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for NmError {}

pub fn u32_to_ip4(n: u32) -> String {
    // NetworkManager stores IPv4 u32 in network byte order in host memory (little-endian x86_64: bytes are a,b,c,d).
    let b = n.to_ne_bytes();
    Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()
}

pub fn ip4_to_u32(s: &str) -> Result<u32, NmError> {
    let addr = Ipv4Addr::from_str(s.trim())
        .map_err(|_| NmError::new("Invalid", format!("{s} is not a valid IPv4 address")))?;
    Ok(u32::from_ne_bytes(addr.octets()))
}

pub fn bytes_to_ip6(bytes: &[u8]) -> Option<String> {
    if bytes.len() != 16 {
        return None;
    }
    let arr: [u8; 16] = bytes.try_into().ok()?;
    Some(Ipv6Addr::from(arr).to_string())
}

pub fn ip6_to_bytes(s: &str) -> Result<Vec<u8>, NmError> {
    let clean = s.trim().split('%').next().unwrap_or("");
    let addr = Ipv6Addr::from_str(clean)
        .map_err(|_| NmError::new("Invalid", format!("{s} is not a valid IPv6 address")))?;
    Ok(addr.octets().to_vec())
}

/// Helper to read a string out of a `zvariant::OwnedValue`.
pub fn val_str(v: &OwnedValue) -> Option<String> {
    <&str>::try_from(v).ok().map(|s| s.to_string())
}

pub fn val_bool(v: &OwnedValue) -> Option<bool> {
    bool::try_from(v).ok()
}

pub fn val_u32(v: &OwnedValue) -> Option<u32> {
    u32::try_from(v)
        .ok()
        .or_else(|| i32::try_from(v).ok().and_then(|x| u32::try_from(x).ok()))
        .or_else(|| u8::try_from(v).ok().map(u32::from))
        .or_else(|| u16::try_from(v).ok().map(u32::from))
}

pub fn val_i32(v: &OwnedValue) -> Option<i32> {
    i32::try_from(v)
        .ok()
        .or_else(|| u32::try_from(v).ok().and_then(|x| i32::try_from(x).ok()))
        .or_else(|| i64::try_from(v).ok().and_then(|x| i32::try_from(x).ok()))
}

pub fn val_i64(v: &OwnedValue) -> Option<i64> {
    i64::try_from(v)
        .ok()
        .or_else(|| i32::try_from(v).ok().map(i64::from))
        .or_else(|| u32::try_from(v).ok().map(i64::from))
        .or_else(|| u64::try_from(v).ok().and_then(|x| i64::try_from(x).ok()))
}

pub fn val_path(v: &OwnedValue) -> Option<String> {
    OwnedObjectPath::try_from(v.clone())
        .ok()
        .map(|p| p.to_string())
        .or_else(|| val_str(v))
}

pub fn val_path_vec(v: &OwnedValue) -> Vec<String> {
    Vec::<OwnedObjectPath>::try_from(v.clone())
        .map(|list| list.into_iter().map(|p| p.to_string()).collect())
        .unwrap_or_default()
}

pub fn val_str_vec(v: &OwnedValue) -> Vec<String> {
    Vec::<String>::try_from(v.clone()).unwrap_or_default()
}

pub fn val_u8_vec(v: &OwnedValue) -> Vec<u8> {
    Vec::<u8>::try_from(v.clone()).unwrap_or_default()
}

pub fn val_u32_vec(v: &OwnedValue) -> Vec<u32> {
    Vec::<u32>::try_from(v.clone()).unwrap_or_default()
}

pub fn val_bytes_vec(v: &OwnedValue) -> Vec<Vec<u8>> {
    Vec::<Vec<u8>>::try_from(v.clone()).unwrap_or_default()
}

pub fn val_dict_vec(v: &OwnedValue) -> Vec<HashMap<String, OwnedValue>> {
    Vec::<HashMap<String, OwnedValue>>::try_from(v.clone()).unwrap_or_default()
}

pub fn val_dict_str(v: &OwnedValue) -> HashMap<String, String> {
    let Ok(map) = HashMap::<String, OwnedValue>::try_from(v.clone()) else {
        return HashMap::new();
    };
    map.into_iter()
        .filter_map(|(k, val)| {
            if let Some(s) = val_str(&val) {
                Some((k, s))
            } else if let Some(n) = val_i64(&val) {
                Some((k, n.to_string()))
            } else if let Some(b) = val_bool(&val) {
                Some((k, b.to_string()))
            } else {
                None
            }
        })
        .collect()
}

/// Convert a `RawProfile` into a JSON value with all secret keys stripped (safe for backups/logs).
pub fn raw_profile_to_safe_json(raw: &RawProfile) -> serde_json::Value {
    let mut root = serde_json::Map::new();
    for (sec, map) in raw {
        let mut smap = serde_json::Map::new();
        for (k, v) in map {
            if is_secret_key(sec, k) {
                continue;
            }
            smap.insert(k.clone(), owned_value_to_json(v));
        }
        root.insert(sec.clone(), serde_json::Value::Object(smap));
    }
    serde_json::Value::Object(root)
}

pub fn is_secret_key(section: &str, key: &str) -> bool {
    if key.contains("psk")
        || key.contains("password")
        || key.contains("secret")
        || key.contains("private-key")
        || key.contains("wep-key")
        || key == "pin"
    {
        return true;
    }
    matches!(section, "802-11-wireless-security" | "802-1x") && key == "leap-password"
}

fn owned_value_to_json(v: &OwnedValue) -> serde_json::Value {
    if let Some(s) = val_str(v) {
        return serde_json::Value::String(s);
    }
    if let Some(b) = val_bool(v) {
        return serde_json::Value::Bool(b);
    }
    if let Some(n) = val_i64(v) {
        return serde_json::Value::Number(n.into());
    }
    if let Ok(list) = Vec::<String>::try_from(v.clone()) {
        return serde_json::Value::Array(list.into_iter().map(serde_json::Value::String).collect());
    }
    if let Ok(list) = Vec::<u32>::try_from(v.clone()) {
        return serde_json::Value::Array(list.into_iter().map(|n| serde_json::json!(n)).collect());
    }
    if let Ok(list) = Vec::<u8>::try_from(v.clone()) {
        if let Ok(s) = String::from_utf8(list.clone()) {
            return serde_json::Value::String(s);
        }
        return serde_json::Value::Array(list.into_iter().map(|n| serde_json::json!(n)).collect());
    }
    if let Ok(list) = Vec::<HashMap<String, OwnedValue>>::try_from(v.clone()) {
        let arr = list
            .into_iter()
            .map(|m| {
                let mut obj = serde_json::Map::new();
                for (k, val) in m {
                    obj.insert(k, owned_value_to_json(&val));
                }
                serde_json::Value::Object(obj)
            })
            .collect();
        return serde_json::Value::Array(arr);
    }
    if let Ok(m) = HashMap::<String, String>::try_from(v.clone()) {
        let mut obj = serde_json::Map::new();
        for (k, val) in m {
            obj.insert(k, serde_json::Value::String(val));
        }
        return serde_json::Value::Object(obj);
    }
    serde_json::Value::String(format!("{v:?}"))
}

pub struct NmClient {
    conn: Option<Connection>,
}

impl Default for NmClient {
    fn default() -> Self {
        Self::new()
    }
}

impl NmClient {
    pub fn new() -> Self {
        Self { conn: None }
    }

    fn ensure_conn(&mut self) -> Result<&Connection, NmError> {
        if let Some(why) = gate::real_bus_refused() {
            return Err(NmError::new("Refused", why));
        }
        if self.conn.is_none() {
            let c = Connection::system().map_err(NmError::from_zbus)?;
            self.conn = Some(c);
        }
        Ok(self.conn.as_ref().unwrap())
    }

    fn check_write(&self) -> Result<(), NmError> {
        if let Some(why) = gate::gate() {
            return Err(NmError::new("Refused", why));
        }
        Ok(())
    }

    pub fn running(&mut self) -> Result<bool, NmError> {
        let conn = self.ensure_conn()?;
        let reply: Result<bool, zbus::Error> = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(K::BUS,),
            )
            .and_then(|m| m.body().deserialize());
        reply.map_err(NmError::from_zbus)
    }

    pub fn has_service(&mut self, bus_name: &str) -> bool {
        let Ok(conn) = self.ensure_conn() else {
            return false;
        };
        let has_owner: bool = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(bus_name,),
            )
            .and_then(|m| m.body().deserialize())
            .unwrap_or(false);
        if has_owner {
            return true;
        }
        let activatable: Vec<String> = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "ListActivatableNames",
                &(),
            )
            .and_then(|m| m.body().deserialize())
            .unwrap_or_default();
        activatable.iter().any(|n| n == bus_name)
    }

    pub fn props(
        &mut self,
        path: &str,
        iface: &str,
    ) -> Result<HashMap<String, OwnedValue>, NmError> {
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(path)
            .map_err(|e| NmError::new("Invalid", format!("bad object path {path}: {e}")))?;
        let msg = conn
            .call_method(
                Some(K::BUS),
                obj,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &(iface,),
            )
            .map_err(NmError::from_zbus)?;
        msg.body().deserialize().map_err(NmError::from_zbus)
    }

    pub fn devices(&mut self) -> Result<Vec<String>, NmError> {
        let conn = self.ensure_conn()?;
        let msg = conn
            .call_method(
                Some(K::BUS),
                K::ROOT,
                Some(K::IFACE),
                "GetAllDevices",
                &(),
            )
            .map_err(NmError::from_zbus)?;
        let list: Vec<OwnedObjectPath> = msg.body().deserialize().map_err(NmError::from_zbus)?;
        Ok(list.into_iter().map(|p| p.to_string()).collect())
    }

    pub fn profiles(&mut self) -> Result<Vec<String>, NmError> {
        let conn = self.ensure_conn()?;
        let msg = conn
            .call_method(
                Some(K::BUS),
                K::SETTINGS,
                Some(K::I_SETTINGS),
                "ListConnections",
                &(),
            )
            .map_err(NmError::from_zbus)?;
        let list: Vec<OwnedObjectPath> = msg.body().deserialize().map_err(NmError::from_zbus)?;
        Ok(list.into_iter().map(|p| p.to_string()).collect())
    }

    pub fn get_settings(&mut self, path: &str) -> Result<RawProfile, NmError> {
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(path)
            .map_err(|e| NmError::new("Invalid", format!("bad path {path}: {e}")))?;
        let msg = conn
            .call_method(Some(K::BUS), obj, Some(K::I_CONN), "GetSettings", &())
            .map_err(NmError::from_zbus)?;
        msg.body().deserialize().map_err(NmError::from_zbus)
    }

    pub fn get_secrets(
        &mut self,
        path: &str,
        setting: &str,
        interactive: bool,
    ) -> Result<RawProfile, NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(path)
            .map_err(|e| NmError::new("Invalid", format!("bad path {path}: {e}")))?;
        if interactive {
            let proxy = zbus::blocking::Proxy::new(conn, K::BUS, obj, K::I_CONN)
                .map_err(NmError::from_zbus)?;
            let reply: Option<RawProfile> = proxy
                .call_with_flags(
                    "GetSecrets",
                    zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                    &(setting,),
                )
                .map_err(NmError::from_zbus)?;
            Ok(reply.unwrap_or_default())
        } else {
            let msg = conn
                .call_method(Some(K::BUS), obj, Some(K::I_CONN), "GetSecrets", &(setting,))
                .map_err(NmError::from_zbus)?;
            msg.body().deserialize().map_err(NmError::from_zbus)
        }
    }

    pub fn add_and_activate_connection(
        &mut self,
        raw: &RawProfile,
        dev_path: &str,
        specific_object: &str,
    ) -> Result<(String, String), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let d = ObjectPath::try_from(dev_path)
            .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?;
        let s = ObjectPath::try_from(specific_object)
            .map_err(|e| NmError::new("Invalid", format!("bad specific path: {e}")))?;
        let msg = conn
            .call_method(
                Some(K::BUS),
                K::ROOT,
                Some(K::IFACE),
                "AddAndActivateConnection",
                &(raw, d, s),
            )
            .map_err(NmError::from_zbus)?;
        let (prof, active): (OwnedObjectPath, OwnedObjectPath) =
            msg.body().deserialize().map_err(NmError::from_zbus)?;
        Ok((prof.to_string(), active.to_string()))
    }

    pub fn update_profile(&mut self, path: &str, raw: &RawProfile) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(path)
            .map_err(|e| NmError::new("Invalid", format!("bad path {path}: {e}")))?;
        let args: HashMap<&str, Value<'_>> = HashMap::new();
        conn.call_method(
            Some(K::BUS),
            obj,
            Some(K::I_CONN),
            "Update2",
            &(raw, K::UPDATE2_TO_DISK, args),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn add_connection(&mut self, raw: &RawProfile) -> Result<String, NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let msg = conn
            .call_method(
                Some(K::BUS),
                K::SETTINGS,
                Some(K::I_SETTINGS),
                "AddConnection",
                &(raw,),
            )
            .map_err(NmError::from_zbus)?;
        let out: OwnedObjectPath = msg.body().deserialize().map_err(NmError::from_zbus)?;
        Ok(out.to_string())
    }

    pub fn delete_profile(&mut self, path: &str) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(path)
            .map_err(|e| NmError::new("Invalid", format!("bad path {path}: {e}")))?;
        conn.call_method(Some(K::BUS), obj, Some(K::I_CONN), "Delete", &())
            .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn activate(
        &mut self,
        profile_path: &str,
        dev_path: &str,
        specific_object: &str,
    ) -> Result<String, NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let p = ObjectPath::try_from(profile_path)
            .map_err(|e| NmError::new("Invalid", format!("bad profile path: {e}")))?;
        let d = ObjectPath::try_from(dev_path)
            .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?;
        let s = ObjectPath::try_from(specific_object)
            .map_err(|e| NmError::new("Invalid", format!("bad specific path: {e}")))?;
        let msg = conn
            .call_method(
                Some(K::BUS),
                K::ROOT,
                Some(K::IFACE),
                "ActivateConnection",
                &(p, d, s),
            )
            .map_err(NmError::from_zbus)?;
        let out: OwnedObjectPath = msg.body().deserialize().map_err(NmError::from_zbus)?;
        Ok(out.to_string())
    }

    pub fn deactivate(&mut self, active_path: &str) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let a = ObjectPath::try_from(active_path)
            .map_err(|e| NmError::new("Invalid", format!("bad active path: {e}")))?;
        conn.call_method(
            Some(K::BUS),
            K::ROOT,
            Some(K::IFACE),
            "DeactivateConnection",
            &(a,),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn disconnect(&mut self, dev_path: &str) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let d = ObjectPath::try_from(dev_path)
            .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?;
        conn.call_method(Some(K::BUS), d, Some(K::I_DEVICE), "Disconnect", &())
            .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn reapply(&mut self, dev_path: &str) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let d = ObjectPath::try_from(dev_path)
            .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?;
        let empty: RawProfile = HashMap::new();
        conn.call_method(
            Some(K::BUS),
            d,
            Some(K::I_DEVICE),
            "Reapply",
            &(empty, 0u64, 0u32),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn set_autoconnect(&mut self, dev_path: &str, on: bool) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let d = ObjectPath::try_from(dev_path)
            .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?;
        conn.call_method(
            Some(K::BUS),
            d,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(K::I_DEVICE, "Autoconnect", Value::Bool(on)),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn set_root_bool(&mut self, prop: &str, on: bool) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        conn.call_method(
            Some(K::BUS),
            K::ROOT,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(K::IFACE, prop, Value::Bool(on)),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn request_scan(&mut self, dev_path: &str) -> Result<(), NmError> {
        let conn = self.ensure_conn()?;
        let d = ObjectPath::try_from(dev_path)
            .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?;
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        conn.call_method(Some(K::BUS), d, Some(K::I_WIRELESS), "RequestScan", &(opts,))
            .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn checkpoint_create(
        &mut self,
        devices: &[String],
        rollback_timeout: u32,
        flags: u32,
    ) -> Result<String, NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let mut paths = Vec::with_capacity(devices.len());
        for d in devices {
            paths.push(
                ObjectPath::try_from(d.as_str())
                    .map_err(|e| NmError::new("Invalid", format!("bad dev path: {e}")))?,
            );
        }
        let msg = conn
            .call_method(
                Some(K::BUS),
                K::ROOT,
                Some(K::IFACE),
                "CheckpointCreate",
                &(paths, rollback_timeout, flags),
            )
            .map_err(NmError::from_zbus)?;
        let cp: OwnedObjectPath = msg.body().deserialize().map_err(NmError::from_zbus)?;
        Ok(cp.to_string())
    }

    pub fn checkpoint_destroy(&mut self, cp_path: &str) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let p = ObjectPath::try_from(cp_path)
            .map_err(|e| NmError::new("Invalid", format!("bad cp path: {e}")))?;
        conn.call_method(
            Some(K::BUS),
            K::ROOT,
            Some(K::IFACE),
            "CheckpointDestroy",
            &(p,),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn checkpoint_rollback(&mut self, cp_path: &str) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let p = ObjectPath::try_from(cp_path)
            .map_err(|e| NmError::new("Invalid", format!("bad cp path: {e}")))?;
        conn.call_method(
            Some(K::BUS),
            K::ROOT,
            Some(K::IFACE),
            "CheckpointRollback",
            &(p,),
        )
        .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn call_service_str(
        &mut self,
        bus: &str,
        obj_path: &str,
        iface: &str,
        method: &str,
        arg: Option<&str>,
        write: bool,
    ) -> Result<String, NmError> {
        if write {
            self.check_write()?;
        }
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(obj_path)
            .map_err(|e| NmError::new("Invalid", format!("bad obj path: {e}")))?;
        if write {
            let proxy = zbus::blocking::Proxy::new(conn, bus, obj, iface)
                .map_err(NmError::from_zbus)?;
            let reply: Option<String> = if let Some(s) = arg {
                proxy
                    .call_with_flags(
                        method,
                        zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                        &(s,),
                    )
                    .map_err(NmError::from_zbus)?
            } else {
                proxy
                    .call_with_flags(
                        method,
                        zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                        &(),
                    )
                    .map_err(NmError::from_zbus)?
            };
            Ok(reply.unwrap_or_default())
        } else {
            let msg = if let Some(s) = arg {
                conn.call_method(Some(bus), obj, Some(iface), method, &(s,))
            } else {
                conn.call_method(Some(bus), obj, Some(iface), method, &())
            }
            .map_err(NmError::from_zbus)?;
            msg.body().deserialize().map_err(NmError::from_zbus)
        }
    }

    pub fn call_service_void_str(
        &mut self,
        bus: &str,
        obj_path: &str,
        iface: &str,
        method: &str,
        arg: &str,
    ) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(obj_path)
            .map_err(|e| NmError::new("Invalid", format!("bad obj path: {e}")))?;
        let proxy = zbus::blocking::Proxy::new(conn, bus, obj, iface)
            .map_err(NmError::from_zbus)?;
        let _: Option<()> = proxy
            .call_with_flags(
                method,
                zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                &(arg,),
            )
            .map_err(NmError::from_zbus)?;
        Ok(())
    }

    pub fn call_firewall_kill_switch(
        &mut self,
        bus: &str,
        obj_path: &str,
        iface: &str,
        enabled: bool,
        opts: HashMap<String, OwnedValue>,
    ) -> Result<(), NmError> {
        self.check_write()?;
        let conn = self.ensure_conn()?;
        let obj = ObjectPath::try_from(obj_path)
            .map_err(|e| NmError::new("Invalid", format!("bad obj path: {e}")))?;
        let proxy = zbus::blocking::Proxy::new(conn, bus, obj, iface)
            .map_err(NmError::from_zbus)?;
        let _: Option<()> = proxy
            .call_with_flags(
                "SetVpnKillSwitch",
                zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                &(enabled, opts),
            )
            .map_err(NmError::from_zbus)?;
        Ok(())
    }
}

/// Reconstruct a best-effort `RawProfile` from a previously saved safe JSON backup.
pub fn json_to_raw_profile(val: &serde_json::Value) -> RawProfile {
    let mut out: RawProfile = HashMap::new();
    let Some(root) = val.as_object() else {
        return out;
    };
    for (sec, sv) in root {
        let Some(smap) = sv.as_object() else {
            continue;
        };
        let mut inner: HashMap<String, OwnedValue> = HashMap::new();
        for (k, v) in smap {
            if sec == "802-11-wireless" && k == "ssid" {
                if let Some(s) = v.as_str() {
                    if let Ok(ov) = OwnedValue::try_from(Value::from(s.as_bytes().to_vec())) {
                        inner.insert(k.clone(), ov);
                    }
                    continue;
                }
            }
            if let Some(ov) = json_value_to_owned(v) {
                inner.insert(k.clone(), ov);
            }
        }
        out.insert(sec.clone(), inner);
    }
    out
}

fn json_value_to_owned(v: &serde_json::Value) -> Option<OwnedValue> {
    match v {
        serde_json::Value::Bool(b) => OwnedValue::try_from(Value::from(*b)).ok(),
        serde_json::Value::String(s) => OwnedValue::try_from(Value::from(s.as_str())).ok(),
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u <= u32::MAX as u64 {
                    OwnedValue::try_from(Value::from(u as u32)).ok()
                } else {
                    OwnedValue::try_from(Value::from(u)).ok()
                }
            } else if let Some(i) = n.as_i64() {
                if i >= i32::MIN as i64 && i <= i32::MAX as i64 {
                    OwnedValue::try_from(Value::from(i as i32)).ok()
                } else {
                    OwnedValue::try_from(Value::from(i)).ok()
                }
            } else {
                None
            }
        }
        serde_json::Value::Array(arr) => {
            if arr.iter().all(|x| x.is_string()) {
                let list: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect();
                OwnedValue::try_from(Value::from(list)).ok()
            } else if arr.iter().all(|x| x.is_u64()) {
                let list: Vec<u32> = arr
                    .iter()
                    .filter_map(|x| x.as_u64().map(|n| n as u32))
                    .collect();
                OwnedValue::try_from(Value::from(list)).ok()
            } else if arr.iter().all(|x| x.is_object()) {
                let list: Vec<HashMap<String, OwnedValue>> = arr
                    .iter()
                    .filter_map(|x| x.as_object())
                    .map(|obj| {
                        let mut m = HashMap::new();
                        for (mk, mv) in obj {
                            if let Some(ov) = json_value_to_owned(mv) {
                                m.insert(mk.clone(), ov);
                            }
                        }
                        m
                    })
                    .collect();
                OwnedValue::try_from(Value::from(list)).ok()
            } else {
                None
            }
        }
        serde_json::Value::Object(obj) => {
            if obj.values().all(|x| x.is_string()) {
                let map: HashMap<String, String> = obj
                    .iter()
                    .filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect();
                OwnedValue::try_from(Value::from(map)).ok()
            } else {
                None
            }
        }
        serde_json::Value::Null => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ip4_u32_roundtrip() {
        let u = ip4_to_u32("192.168.1.111").unwrap();
        assert_eq!(u32_to_ip4(u), "192.168.1.111");
    }

    #[test]
    fn test_ip6_bytes_roundtrip() {
        let b = ip6_to_bytes("2001:db8::50").unwrap();
        assert_eq!(bytes_to_ip6(&b).as_deref(), Some("2001:db8::50"));
    }

    #[test]
    fn test_secret_key_detection() {
        assert!(is_secret_key("802-11-wireless-security", "psk"));
        assert!(is_secret_key("vpn", "password"));
        assert!(is_secret_key("wireguard", "private-key"));
        assert!(!is_secret_key("connection", "id"));
        assert!(!is_secret_key("ipv4", "method"));
    }
}
