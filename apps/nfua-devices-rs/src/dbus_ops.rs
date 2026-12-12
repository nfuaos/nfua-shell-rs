//! Native D-Bus operations via `zbus::blocking`:
//! - System bus connection (`$NFUA_DEVICES_SYSTEM_BUS` stand-in, or real system bus; refused in harness without stand-in).
//! - BlueZ (`org.bluez`): adapter/device enumeration, power on, discovery, pair/trust/connect, disconnect, remove.
//! - UDisks2 (`org.freedesktop.UDisks2`): drives, blocks, filesystems, mount points, safe eject (unmount + power off / eject).
//! - systemd (`org.freedesktop.systemd1`): CUPS unit states, Turn on / Turn off printing with polkit interactive auth.
//! - Avahi (`org.freedesktop.Avahi`): zero-config `_ipps._tcp` & `_ipp._tcp` printer browse + resolve + live watch.
//! - Desktop notifications (`org.freedesktop.Notifications` or `$NFUA_DEVICES_NOTIFY_LOG`) + flocked `printers-seen.json`.

use crate::cups::{UnitState, ALL_UNITS, ON_UNITS};
use crate::gate;
use nfua_common_rs::{config, i18n, paths};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

pub const ENV_SYSTEM_BUS: &str = "NFUA_DEVICES_SYSTEM_BUS";
pub const ENV_NOTIFY_LOG: &str = "NFUA_DEVICES_NOTIFY_LOG";
pub const APP: &str = "nfua-devices";
pub const TITLE: &str = "Devices and Printers";

const BLUEZ_DEST: &str = "org.bluez";
const BLUEZ_ADAPTER: &str = "org.bluez.Adapter1";
const BLUEZ_DEVICE: &str = "org.bluez.Device1";
const BLUEZ_BATTERY: &str = "org.bluez.Battery1";

const UDISKS_DEST: &str = "org.freedesktop.UDisks2";
const UDISKS_ROOT: &str = "/org/freedesktop/UDisks2";
const UDISKS_DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const UDISKS_BLOCK: &str = "org.freedesktop.UDisks2.Block";
const UDISKS_FS: &str = "org.freedesktop.UDisks2.Filesystem";

const SD_DEST: &str = "org.freedesktop.systemd1";
const SD_PATH: &str = "/org/freedesktop/systemd1";
const SD_MGR: &str = "org.freedesktop.systemd1.Manager";
const SD_UNIT: &str = "org.freedesktop.systemd1.Unit";

const AVAHI_DEST: &str = "org.freedesktop.Avahi";
const AVAHI_SERVER: &str = "org.freedesktop.Avahi.Server";
const AVAHI_SERVER2: &str = "org.freedesktop.Avahi.Server2";
const AVAHI_BROWSER: &str = "org.freedesktop.Avahi.ServiceBrowser";
const AVAHI_TYPES: &[&str] = &["_ipps._tcp", "_ipp._tcp"];
pub const MAX_FOUND_PRINTERS: usize = 64;

fn raw_fake_bus_addr() -> Option<String> {
    env::var(ENV_SYSTEM_BUS)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn is_real_system_bus_address(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("system")
        || trimmed.starts_with("system:")
    {
        return true;
    }
    for entry in trimmed.split(';') {
        let entry = entry.trim();
        let first = entry.split(',').next().unwrap_or("").trim();
        if matches!(
            first,
            "unix:path=/run/dbus/system_bus_socket"
                | "unix:path=/var/run/dbus/system_bus_socket"
                | "/run/dbus/system_bus_socket"
                | "/var/run/dbus/system_bus_socket"
        ) {
            return true;
        }
        if let Some((_, rest)) = entry.split_once(':') {
            for kv in rest.split(',') {
                if let Some(p) = kv.trim().strip_prefix("path=") {
                    let p = p.trim();
                    if p == "/run/dbus/system_bus_socket" || p == "/var/run/dbus/system_bus_socket"
                    {
                        return true;
                    }
                    if let Ok(canon) = fs::canonicalize(p) {
                        if canon == std::path::Path::new("/run/dbus/system_bus_socket")
                            || canon == std::path::Path::new("/var/run/dbus/system_bus_socket")
                        {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

pub fn valid_fake_bus_addr() -> Option<String> {
    if !gate::in_harness() {
        return None;
    }
    let addr = raw_fake_bus_addr()?;
    if addr.chars().any(char::is_control) || is_real_system_bus_address(&addr) {
        return None;
    }
    Some(addr)
}

pub fn is_fake_bus() -> bool {
    valid_fake_bus_addr().is_some()
}

pub fn connect_system() -> Result<Connection, String> {
    if let Some(raw) = raw_fake_bus_addr() {
        if !gate::in_harness() {
            return Err(
                "stand-in system bus ($NFUA_DEVICES_SYSTEM_BUS) is only allowed inside a test harness"
                    .to_string(),
            );
        }
        if raw.chars().any(char::is_control) || is_real_system_bus_address(&raw) {
            return Err(
                "stand-in system bus ($NFUA_DEVICES_SYSTEM_BUS) cannot target the real system bus"
                    .to_string(),
            );
        }
        return zbus::blocking::connection::Builder::address(raw.as_str())
            .map_err(|e| format!("the stand-in bus cannot be reached: {e}"))?
            .build()
            .map_err(|e| format!("the stand-in bus cannot be reached: {e}"));
    }
    if gate::in_harness() {
        return Err("inside a test harness the real system bus is never used".to_string());
    }
    Connection::system().map_err(|e| format!("the system bus cannot be reached: {e}"))
}

fn has_owner(conn: &Connection, name: &str) -> bool {
    if let Ok(rep) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    ) {
        if let Ok(true) = rep.body().deserialize::<bool>() {
            return true;
        }
    }
    if let Ok(rep) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListActivatableNames",
        &(),
    ) {
        if let Ok(names) = rep.body().deserialize::<Vec<String>>() {
            return names.iter().any(|n| n == name);
        }
    }
    false
}

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

fn managed_objects(conn: &Connection, dest: &str, path: &str) -> Result<ManagedObjects, String> {
    let rep = conn
        .call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .map_err(format_zbus_err)?;
    rep.body().deserialize().map_err(|e| e.to_string())
}

fn call_auth_reply<B, R>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> Result<(), String>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
{
    let proxy = zbus::blocking::Proxy::new(conn, dest, path, iface).map_err(format_zbus_err)?;
    proxy
        .call_with_flags::<_, _, R>(
            method,
            zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
            body,
        )
        .map(|_| ())
        .map_err(format_zbus_err)
}

fn call_auth_unit<B: serde::Serialize + zbus::zvariant::DynamicType>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> Result<(), String> {
    call_auth_reply::<B, ()>(conn, dest, path, iface, method, body)
}

fn set_prop_bool(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    prop: &str,
    val: bool,
) -> Result<(), String> {
    call_auth_reply::<_, ()>(
        conn,
        dest,
        path,
        "org.freedesktop.DBus.Properties",
        "Set",
        &(iface, prop, ZValue::Bool(val)),
    )
}

fn format_zbus_err(e: zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(name, msg, _) => {
            if let Some(m) = msg {
                if !m.trim().is_empty() {
                    return m;
                }
            }
            name.to_string()
        }
        other => other.to_string(),
    }
}

fn val_str(map: &HashMap<String, OwnedValue>, key: &str) -> String {
    map.get(key)
        .and_then(|v| <&str>::try_from(v).ok())
        .map(String::from)
        .unwrap_or_default()
}

fn val_obj_path(map: &HashMap<String, OwnedValue>, key: &str) -> String {
    map.get(key)
        .and_then(|v| {
            OwnedObjectPath::try_from(v.clone())
                .ok()
                .map(|p| p.to_string())
        })
        .unwrap_or_default()
}

fn val_bool(map: &HashMap<String, OwnedValue>, key: &str) -> bool {
    map.get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn val_u64(map: &HashMap<String, OwnedValue>, key: &str) -> u64 {
    map.get(key)
        .and_then(|v| {
            u64::try_from(v)
                .ok()
                .or_else(|| u32::try_from(v).ok().map(u64::from))
                .or_else(|| u8::try_from(v).ok().map(u64::from))
        })
        .unwrap_or(0)
}

fn val_i16_opt(map: &HashMap<String, OwnedValue>, key: &str) -> Option<i16> {
    map.get(key).and_then(|v| i16::try_from(v).ok())
}

fn val_bytes_str(v: &OwnedValue) -> String {
    if let Ok(bytes) = <Vec<u8>>::try_from(v.clone()) {
        let trimmed = match bytes.iter().position(|&b| b == 0) {
            Some(idx) => &bytes[..idx],
            None => &bytes[..],
        };
        return String::from_utf8_lossy(trimmed).into_owned();
    }
    String::new()
}

// =========================================================================
// BlueZ
// =========================================================================

pub fn bt_state_text(st: &str) -> &'static str {
    match st {
        "on" => "Bluetooth is on",
        "off" => "Bluetooth is off",
        "no-adapter" => "This PC has no Bluetooth adapter",
        "no-service" => "The Bluetooth service is not running",
        _ => "Bluetooth cannot be read",
    }
}

pub fn bt_icon_kind(icon: &str) -> &'static str {
    match icon {
        "audio-headset" | "audio-headphones" => "headset",
        "audio-card" | "audio-speakers" | "multimedia-player" => "speakers",
        "input-keyboard" => "keyboard",
        "input-mouse" | "input-tablet" => "mouse",
        "input-gaming" => "gamepad",
        "phone" | "modem" => "phone",
        "camera-video" | "camera-photo" => "webcam",
        "computer" => "computer_other",
        "printer" => "printer",
        "video-display" => "monitor",
        _ => "bluetooth",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtAdapter {
    pub path: String,
    pub address: String,
    pub name: String,
    pub powered: bool,
    pub discovering: bool,
    pub pairable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtDevice {
    pub path: String,
    pub address: String,
    pub name: String,
    pub icon: String,
    pub kind: String,
    pub paired: bool,
    pub bonded: bool,
    pub trusted: bool,
    pub connected: bool,
    pub blocked: bool,
    pub adapter: String,
    pub rssi: Option<i16>,
    pub battery: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtState {
    pub state: String,
    pub text: String,
    pub why: String,
    pub adapters: Vec<BtAdapter>,
    pub devices: Vec<BtDevice>,
    pub fake: bool,
}

impl BtState {
    pub fn paired(&self) -> Vec<&BtDevice> {
        self.devices
            .iter()
            .filter(|d| d.paired || d.bonded)
            .collect()
    }

    pub fn found(&self) -> Vec<&BtDevice> {
        self.devices
            .iter()
            .filter(|d| !(d.paired || d.bonded))
            .collect()
    }
}

pub fn bluez_state() -> BtState {
    let mut out = BtState {
        state: "unreadable".to_string(),
        text: String::new(),
        why: String::new(),
        adapters: Vec::new(),
        devices: Vec::new(),
        fake: is_fake_bus(),
    };
    let conn = match connect_system() {
        Ok(c) => c,
        Err(why) => {
            out.why = why;
            out.text = bt_state_text(&out.state).to_string();
            return out;
        }
    };
    if !has_owner(&conn, BLUEZ_DEST) {
        out.state = "no-service".to_string();
        out.text = bt_state_text(&out.state).to_string();
        return out;
    }
    match managed_objects(&conn, BLUEZ_DEST, "/") {
        Ok(objs) => {
            let mut entries: Vec<(String, _)> =
                objs.into_iter().map(|(p, v)| (p.to_string(), v)).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (path, ifaces) in entries {
                if let Some(p) = ifaces.get(BLUEZ_ADAPTER) {
                    let alias = val_str(p, "Alias");
                    let name = if alias.is_empty() {
                        val_str(p, "Name")
                    } else {
                        alias
                    };
                    out.adapters.push(BtAdapter {
                        path: path.clone(),
                        address: val_str(p, "Address"),
                        name,
                        powered: val_bool(p, "Powered"),
                        discovering: val_bool(p, "Discovering"),
                        pairable: val_bool(p, "Pairable"),
                    });
                }
                if let Some(p) = ifaces.get(BLUEZ_DEVICE) {
                    let alias = val_str(p, "Alias");
                    let raw_name = val_str(p, "Name");
                    let addr = val_str(p, "Address");
                    let name = if !alias.is_empty() {
                        alias
                    } else if !raw_name.is_empty() {
                        raw_name
                    } else {
                        addr.clone()
                    };
                    let icon = val_str(p, "Icon");
                    let kind = bt_icon_kind(&icon).to_string();
                    let battery = ifaces
                        .get(BLUEZ_BATTERY)
                        .and_then(|b| b.get("Percentage"))
                        .and_then(|v| u8::try_from(v).ok());
                    out.devices.push(BtDevice {
                        path,
                        address: addr,
                        name,
                        icon,
                        kind,
                        paired: val_bool(p, "Paired"),
                        bonded: val_bool(p, "Bonded"),
                        trusted: val_bool(p, "Trusted"),
                        connected: val_bool(p, "Connected"),
                        blocked: val_bool(p, "Blocked"),
                        adapter: val_obj_path(p, "Adapter"),
                        rssi: val_i16_opt(p, "RSSI"),
                        battery,
                    });
                }
            }
            if out.adapters.is_empty() {
                out.state = "no-adapter".to_string();
            } else if out.adapters.iter().any(|a| a.powered) {
                out.state = "on".to_string();
            } else {
                out.state = "off".to_string();
            }
        }
        Err(why) => {
            out.why = why.clone();
            if ["ServiceUnknown", "NoSuchUnit", "Spawn", "NameHasNoOwner", "UnknownObject"]
                .iter()
                .any(|w| why.contains(w))
            {
                out.state = "no-service".to_string();
            }
        }
    }
    out.text = bt_state_text(&out.state).to_string();
    out
}

pub fn bluez_power_on(adapter: &str) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    set_prop_bool(&conn, BLUEZ_DEST, adapter, BLUEZ_ADAPTER, "Powered", true)
}

pub fn bluez_start_search(adapter: &str) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    call_auth_unit(&conn, BLUEZ_DEST, adapter, BLUEZ_ADAPTER, "StartDiscovery", &())
}

pub fn bluez_stop_search(adapter: &str) {
    if gate::check(is_fake_bus()).is_some() {
        return;
    }
    if let Ok(conn) = connect_system() {
        let _ = conn.call_method(Some(BLUEZ_DEST), adapter, Some(BLUEZ_ADAPTER), "StopDiscovery", &());
    }
}

pub fn bluez_pair(device: &str) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    call_auth_unit(&conn, BLUEZ_DEST, device, BLUEZ_DEVICE, "Pair", &())?;
    set_prop_bool(&conn, BLUEZ_DEST, device, BLUEZ_DEVICE, "Trusted", true)?;
    let _ = call_auth_unit(&conn, BLUEZ_DEST, device, BLUEZ_DEVICE, "Connect", &());
    Ok(())
}

pub fn bluez_connect(device: &str) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    call_auth_unit(&conn, BLUEZ_DEST, device, BLUEZ_DEVICE, "Connect", &())
}

pub fn bluez_disconnect(device: &str) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    call_auth_unit(&conn, BLUEZ_DEST, device, BLUEZ_DEVICE, "Disconnect", &())
}

pub fn bluez_remove(adapter: &str, device: &str) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    let op = OwnedObjectPath::try_from(device.to_string()).map_err(|e| e.to_string())?;
    call_auth_unit(&conn, BLUEZ_DEST, adapter, BLUEZ_ADAPTER, "RemoveDevice", &(op,))
}

// =========================================================================
// UDisks2
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsEntry {
    pub block: String,
    pub node: String,
    pub label: String,
    pub fstype: String,
    pub mounts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveInfo {
    pub path: String,
    pub vendor: String,
    pub model: String,
    pub bus: String,
    pub removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    pub size: u64,
    pub nodes: Vec<String>,
    pub mounts: Vec<String>,
    pub filesystems: Vec<FsEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisksState {
    pub ok: bool,
    pub why: String,
    pub drives: HashMap<String, DriveInfo>,
    pub by_node: HashMap<String, DriveInfo>,
    pub fake: bool,
}

pub fn udisks_state() -> DisksState {
    let mut out = DisksState {
        ok: false,
        why: String::new(),
        drives: HashMap::new(),
        by_node: HashMap::new(),
        fake: is_fake_bus(),
    };
    let conn = match connect_system() {
        Ok(c) => c,
        Err(why) => {
            out.why = why;
            return out;
        }
    };
    if !has_owner(&conn, UDISKS_DEST) {
        out.why = "the disk service (udisks2) is not running".to_string();
        return out;
    }
    let objs = match managed_objects(&conn, UDISKS_DEST, UDISKS_ROOT) {
        Ok(o) => o,
        Err(why) => {
            out.why = why;
            return out;
        }
    };

    let mut raw_drives: HashMap<String, &HashMap<String, OwnedValue>> = HashMap::new();
    type UdisksIfaces<'a> = &'a HashMap<String, HashMap<String, OwnedValue>>;
    let mut blocks: Vec<(String, UdisksIfaces<'_>)> = Vec::new();
    for (p, ifaces) in &objs {
        let ps = p.to_string();
        if let Some(d) = ifaces.get(UDISKS_DRIVE) {
            raw_drives.insert(ps.clone(), d);
        }
        if ifaces.contains_key(UDISKS_BLOCK) {
            blocks.push((ps, ifaces));
        }
    }
    blocks.sort_by(|a, b| a.0.cmp(&b.0));

    for (bp, ifs) in blocks {
        let b = &ifs[UDISKS_BLOCK];
        let dpath = val_obj_path(b, "Drive");
        let Some(d) = raw_drives.get(&dpath) else {
            continue;
        };
        let node = b.get("Device").map(val_bytes_str).unwrap_or_default();
        let rec = out.drives.entry(dpath.clone()).or_insert_with(|| DriveInfo {
            path: dpath.clone(),
            vendor: val_str(d, "Vendor"),
            model: val_str(d, "Model"),
            bus: val_str(d, "ConnectionBus"),
            removable: val_bool(d, "Removable"),
            ejectable: val_bool(d, "Ejectable"),
            can_power_off: val_bool(d, "CanPowerOff"),
            size: val_u64(d, "Size"),
            nodes: Vec::new(),
            mounts: Vec::new(),
            filesystems: Vec::new(),
        });
        if !node.is_empty() {
            rec.nodes.push(node.clone());
        }
        if let Some(fs_map) = ifs.get(UDISKS_FS) {
            let mut mps = Vec::new();
            if let Some(mp_val) = fs_map.get("MountPoints") {
                if let Ok(arr) = <Vec<Vec<u8>>>::try_from(mp_val.clone()) {
                    for raw in arr {
                        let trimmed = match raw.iter().position(|&x| x == 0) {
                            Some(idx) => &raw[..idx],
                            None => &raw[..],
                        };
                        mps.push(String::from_utf8_lossy(trimmed).into_owned());
                    }
                }
            }
            rec.mounts.extend(mps.iter().cloned());
            rec.filesystems.push(FsEntry {
                block: bp,
                node,
                label: val_str(b, "IdLabel"),
                fstype: val_str(b, "IdType"),
                mounts: mps,
            });
        }
    }

    for rec in out.drives.values() {
        for n in &rec.nodes {
            out.by_node.insert(n.clone(), rec.clone());
        }
    }
    out.ok = true;
    out
}

pub fn udisks_plan(drive: &DriveInfo) -> Vec<String> {
    let mut steps = Vec::new();
    for f in &drive.filesystems {
        if !f.mounts.is_empty() {
            steps.push(format!(
                "Filesystem.Unmount {} ({})",
                f.node,
                f.mounts.join(", ")
            ));
        }
    }
    steps.push(format!(
        "Drive.{} {}",
        if drive.can_power_off { "PowerOff" } else { "Eject" },
        drive.path
    ));
    steps
}

pub fn udisks_eject(drive: &DriveInfo) -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    let mut opts: HashMap<&str, ZValue<'_>> = HashMap::new();
    opts.insert("auth.no_user_interaction", ZValue::Bool(false));
    for fs in &drive.filesystems {
        if !fs.mounts.is_empty() {
            call_auth_unit(&conn, UDISKS_DEST, &fs.block, UDISKS_FS, "Unmount", &(&opts,))?;
        }
    }
    if drive.can_power_off {
        call_auth_unit(&conn, UDISKS_DEST, &drive.path, UDISKS_DRIVE, "PowerOff", &(&opts,))?;
    } else if drive.ejectable {
        call_auth_unit(&conn, UDISKS_DEST, &drive.path, UDISKS_DRIVE, "Eject", &(&opts,))?;
    }
    Ok(())
}

// =========================================================================
// systemd CUPS units
// =========================================================================

pub fn systemd_cups_units() -> HashMap<String, UnitState> {
    let mut out = HashMap::new();
    let Ok(conn) = connect_system() else {
        return out;
    };
    for &u in ALL_UNITS {
        let file = conn
            .call_method(Some(SD_DEST), SD_PATH, Some(SD_MGR), "GetUnitFileState", &(u,))
            .ok()
            .and_then(|r| r.body().deserialize::<String>().ok())
            .unwrap_or_else(|| "missing".to_string());
        let active = conn
            .call_method(Some(SD_DEST), SD_PATH, Some(SD_MGR), "LoadUnit", &(u,))
            .ok()
            .and_then(|r| r.body().deserialize::<OwnedObjectPath>().ok())
            .and_then(|path| {
                conn.call_method(
                    Some(SD_DEST),
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(SD_UNIT, "ActiveState"),
                )
                .ok()
                .and_then(|r| r.body().deserialize::<OwnedValue>().ok())
                .and_then(|v| <&str>::try_from(&v).ok().map(String::from))
            })
            .unwrap_or_else(|| "unknown".to_string());
        out.insert(u.to_string(), UnitState { file, active });
    }
    out
}

pub fn systemd_printing_on() -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    let units_vec: Vec<&str> = ON_UNITS.to_vec();
    call_auth_reply::<_, (bool, Vec<(String, String, String)>)>(
        &conn,
        SD_DEST,
        SD_PATH,
        SD_MGR,
        "EnableUnitFiles",
        &(units_vec, false, false),
    )?;
    for &u in ON_UNITS {
        call_auth_reply::<_, OwnedObjectPath>(
            &conn,
            SD_DEST,
            SD_PATH,
            SD_MGR,
            "StartUnit",
            &(u, "replace"),
        )?;
    }
    Ok(())
}

pub fn systemd_printing_off() -> Result<(), String> {
    if let Some(why) = gate::check(is_fake_bus()) {
        return Err(why);
    }
    let conn = connect_system()?;
    for &u in ALL_UNITS {
        if let Err(e) = call_auth_reply::<_, OwnedObjectPath>(
            &conn,
            SD_DEST,
            SD_PATH,
            SD_MGR,
            "StopUnit",
            &(u, "replace"),
        ) {
            if !e.contains("NoSuchUnit") && !e.contains("not loaded") {
                return Err(e);
            }
        }
    }
    let units_vec: Vec<&str> = ALL_UNITS.to_vec();
    call_auth_reply::<_, Vec<(String, String, String)>>(
        &conn,
        SD_DEST,
        SD_PATH,
        SD_MGR,
        "DisableUnitFiles",
        &(units_vec, false),
    )?;
    Ok(())
}

// =========================================================================
// Avahi zero-config printers
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundPrinter {
    pub id: String,
    pub name: String,
    pub model: String,
    pub location: String,
    pub host: String,
    pub address: String,
    pub port: u16,
    pub rp: String,
    pub uuid: String,
    pub secure: bool,
    pub usb: bool,
    pub uri: String,
    pub stype: String,
    pub adminurl: String,
    pub color: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvahiState {
    pub ok: bool,
    pub why: String,
    pub printers: Vec<FoundPrinter>,
}

pub fn percent_encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_txt(aay: &[Vec<u8>]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for item in aay {
        let s = String::from_utf8_lossy(item);
        if let Some((k, v)) = s.split_once('=') {
            if !k.is_empty() {
                out.insert(k.to_ascii_lowercase(), v.to_string());
            }
        }
    }
    out
}

pub fn build_found_entry(
    name: &str,
    stype: &str,
    host: &str,
    address: &str,
    port: u16,
    txt_raw: &[Vec<u8>],
) -> FoundPrinter {
    let t = parse_txt(txt_raw);
    let rp = t
        .get("rp")
        .map(|s| s.trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ipp/print".to_string());
    let usb = address.starts_with("127.") || address == "::1";
    let secure = stype.starts_with("_ipps");
    let uuid = t
        .get("uuid")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let uri = if usb {
        format!("ipp://localhost:{port}/{rp}")
    } else {
        let qn = percent_encode_uri_component(name);
        if uuid.is_empty() {
            format!("dnssd://{qn}.{stype}.local/")
        } else {
            format!("dnssd://{qn}.{stype}.local/?uuid={uuid}")
        }
    };
    let model = t
        .get("ty")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            t.get("product")
                .map(|s| s.trim_matches(|c| c == '(' || c == ')').to_string())
                .unwrap_or_default()
        });
    FoundPrinter {
        id: if uuid.is_empty() {
            name.to_ascii_lowercase()
        } else {
            uuid.clone()
        },
        name: name.to_string(),
        model,
        location: t.get("note").cloned().unwrap_or_default(),
        host: host.trim_end_matches('.').to_string(),
        address: address.to_string(),
        port,
        rp,
        uuid,
        secure,
        usb,
        uri,
        stype: stype.to_string(),
        adminurl: t.get("adminurl").cloned().unwrap_or_default(),
        color: t.get("color").map(|s| s == "T").unwrap_or(false),
    }
}

pub fn merge_found(found: Vec<FoundPrinter>) -> Vec<FoundPrinter> {
    let mut out: HashMap<String, FoundPrinter> = HashMap::new();
    for mut e in found {
        let k = if e.uuid.is_empty() {
            e.name.to_ascii_lowercase()
        } else {
            e.uuid.clone()
        };
        match out.get(&k) {
            None => {
                out.insert(k, e);
            }
            Some(old) => {
                if e.secure && !old.secure && !old.usb {
                    if e.address.is_empty() {
                        e.address = old.address.clone();
                    }
                    out.insert(k, e);
                }
            }
        }
    }
    let mut list: Vec<FoundPrinter> = out.into_values().collect();
    list.sort_by_key(|a| a.name.to_ascii_lowercase());
    list.truncate(MAX_FOUND_PRINTERS);
    list
}

fn resolve_avahi_service(
    conn: &Connection,
    iface: i32,
    proto: i32,
    name: &str,
    stype: &str,
    domain: &str,
) -> Option<FoundPrinter> {
    let rep = conn
        .call_method(
            Some(AVAHI_DEST),
            "/",
            Some(AVAHI_SERVER),
            "ResolveService",
            &(iface, proto, name, stype, domain, 0i32, 0u32),
        )
        .ok()?;
    type AvahiServiceReply = (
        i32,
        i32,
        String,
        String,
        String,
        String,
        i32,
        String,
        u16,
        Vec<Vec<u8>>,
        u32,
    );
    let (_i, _p, rname, rstype, _dom, host, _ap, address, port, txt, _flags): AvahiServiceReply =
        rep.body().deserialize().ok()?;
    Some(build_found_entry(&rname, &rstype, &host, &address, port, &txt))
}

pub fn avahi_browse(timeout: Duration) -> Result<Vec<FoundPrinter>, String> {
    let conn = connect_system()?;
    if !has_owner(&conn, AVAHI_DEST) {
        let _ = conn.close();
        return Err("the zero-config service (Avahi) does not run".to_string());
    }

    let rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(AVAHI_BROWSER)
    {
        Ok(b) => b.build(),
        Err(e) => {
            let _ = conn.close();
            return Err(e.to_string());
        }
    };
    let iter = match zbus::blocking::MessageIterator::for_match_rule(rule, &conn, Some(256)) {
        Ok(it) => it,
        Err(e) => {
            let _ = conn.close();
            return Err(e.to_string());
        }
    };

    let mut paths: HashSet<String> = HashSet::new();
    for &t in AVAHI_TYPES {
        if let Ok(rep) = conn.call_method(
            Some(AVAHI_DEST),
            "/",
            Some(AVAHI_SERVER2),
            "ServiceBrowserPrepare",
            &(-1i32, -1i32, t, "local", 0u32),
        ) {
            if let Ok(p) = rep.body().deserialize::<OwnedObjectPath>() {
                let ps = p.to_string();
                paths.insert(ps.clone());
                let _ = conn.call_method(Some(AVAHI_DEST), ps.as_str(), Some(AVAHI_BROWSER), "Start", &());
            }
        }
    }
    if paths.is_empty() {
        drop(iter);
        let _ = conn.close();
        return Ok(Vec::new());
    }

    let mut items: HashMap<(String, String), (i32, i32, String)> = HashMap::new();
    let mut done: HashSet<String> = HashSet::new();
    let (tx, rx) = std::sync::mpsc::channel::<zbus::Message>();
    let expected = paths.len();
    let paths_clone = paths.clone();

    let reader_handle = std::thread::spawn(move || {
        for msg_res in iter {
            let Ok(msg) = msg_res else { break };
            let path = msg
                .header()
                .path()
                .map(|p| p.as_str().to_string())
                .unwrap_or_default();
            if !paths_clone.contains(&path) {
                continue;
            }
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + timeout;
    while done.len() < expected {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem = (deadline - now).min(Duration::from_millis(100));
        match rx.recv_timeout(rem) {
            Ok(msg) => {
                let path = msg
                    .header()
                    .path()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_default();
                let member = msg.header().member().map(|m| m.as_str().to_string());
                match member.as_deref() {
                    Some("ItemNew") => {
                        if let Ok((iface, proto, sname, stype, domain, _flags)) =
                            msg.body().deserialize::<(i32, i32, String, String, String, u32)>()
                        {
                            let key = (sname, stype);
                            if items.contains_key(&key) || items.len() < MAX_FOUND_PRINTERS {
                                items.entry(key).or_insert((iface, proto, domain));
                            }
                        }
                    }
                    Some("AllForNow" | "Failure") => {
                        done.insert(path);
                    }
                    _ => {}
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(rx);

    for p in &paths {
        let _ = conn.call_method(Some(AVAHI_DEST), p.as_str(), Some(AVAHI_BROWSER), "Free", &());
    }

    let mut found = Vec::new();
    for ((name, stype), (iface, proto, domain)) in items {
        if found.len() >= MAX_FOUND_PRINTERS {
            break;
        }
        if let Some(entry) = resolve_avahi_service(&conn, iface, proto, &name, &stype, &domain) {
            found.push(entry);
        }
    }

    // Close the D-Bus socket so the reader thread unblocks from MessageIterator::next() and joins.
    let _ = conn.close();
    let _ = reader_handle.join();
    Ok(merge_found(found))
}

pub fn avahi_state(timeout: Duration) -> AvahiState {
    match avahi_browse(timeout) {
        Ok(printers) => AvahiState {
            ok: true,
            why: String::new(),
            printers,
        },
        Err(why) => AvahiState {
            ok: false,
            why,
            printers: Vec::new(),
        },
    }
}

// =========================================================================
// Notifications & printers-seen.json (with exclusive flock)
// =========================================================================

pub fn seen_file() -> PathBuf {
    paths::app_dir(paths::XdgKind::Config, APP)
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join("printers-seen.json")
}

pub fn printer_seen_key(p: &FoundPrinter) -> String {
    if !p.uuid.is_empty() {
        p.uuid.to_ascii_lowercase()
    } else {
        p.name.to_ascii_lowercase()
    }
}

pub fn mark_first_time(printers: &[FoundPrinter]) -> Vec<FoundPrinter> {
    let path = seen_file();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let Ok(lk) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
    else {
        return Vec::new();
    };
    // SAFETY: `lk.as_raw_fd()` is a valid open file descriptor.
    let _ = unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_EX) };

    let mut seen: Map<String, Value> = config::read(&path);
    let mut new_printers = Vec::new();
    for p in printers {
        let k = printer_seen_key(p);
        if !k.is_empty() && !seen.contains_key(&k) {
            seen.insert(k, Value::String(p.name.clone()));
            new_printers.push(p.clone());
        }
    }
    if !new_printers.is_empty() {
        let _ = config::atomic_write_json(&path, &seen);
    }
    // SAFETY: unlock before dropping `lk`.
    let _ = unsafe { libc::flock(lk.as_raw_fd(), libc::LOCK_UN) };
    new_printers
}

pub fn notify_body(p: &FoundPrinter, printing_on: bool, has_queue: bool) -> String {
    let where_key = if p.usb { "on USB" } else { "on the network" };
    let title = i18n::tr(TITLE);
    if i18n::current_locale() == "en" {
        if has_queue {
            format!("Found {where_key} and set up: it is ready to print.")
        } else if printing_on {
            format!("Found {where_key}. Open {title} to add it with one click.")
        } else {
            format!("Found {where_key}. Open {title} and turn on printing to use it.")
        }
    } else {
        let where_tr = i18n::tr(where_key);
        let found_tr = i18n::tr("Found");
        if has_queue {
            format!("{found_tr} ({where_tr}) — {}", i18n::tr("Ready"))
        } else if printing_on {
            format!("{found_tr} ({where_tr}) — {title}: {}", i18n::tr("Add this printer"))
        } else {
            format!(
                "{found_tr} ({where_tr}) — {title}: {}",
                i18n::tr("Turn on printing")
            )
        }
    }
}

pub fn send_notification(summary: &str, text: &str) -> u32 {
    let open_lbl = i18n::tr("Open");
    notify(summary, text, &["default", open_lbl])
}

/// A notification without an action, for processes that exit right after sending it.
pub fn send_notification_plain(summary: &str, text: &str) -> u32 {
    notify_full(i18n::tr(TITLE), APP, summary, text, &[])
}

/// A desktop notification with an explicit app name and icon name (e.g. hotplug toasts).
pub fn send_notification_with_icon(
    app_name: &str,
    icon: &str,
    summary: &str,
    text: &str,
) -> u32 {
    notify_full(app_name, icon, summary, text, &[])
}

fn notify(summary: &str, text: &str, actions: &[&str]) -> u32 {
    notify_full(i18n::tr(TITLE), APP, summary, text, actions)
}

fn notify_full(
    app_name: &str,
    icon: &str,
    summary: &str,
    text: &str,
    actions: &[&str],
) -> u32 {
    if let Ok(log) = env::var(ENV_NOTIFY_LOG) {
        if !log.is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log) {
                let line = json!({
                    "summary": summary,
                    "body": text,
                    "app": app_name,
                    "icon": icon,
                });
                let _ = writeln!(f, "{line}");
                return 1;
            }
        }
    }
    if gate::in_harness() || paths::in_automation() || paths::in_test() {
        return 0;
    }
    let Ok(conn) = Connection::session() else {
        return 0;
    };
    let mut hints: HashMap<&str, ZValue<'_>> = HashMap::new();
    hints.insert("desktop-entry", ZValue::from(APP));
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(app_name, 0u32, icon, summary, text, actions, hints, -1i32),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<u32>().ok())
    .unwrap_or(0)
}

pub fn notify_printers_found(
    found: &[FoundPrinter],
    printing_on: bool,
    queued_ids: &HashSet<String>,
) -> Vec<FoundPrinter> {
    let new = mark_first_time(found);
    for p in &new {
        let k = printer_seen_key(p);
        let summary = if i18n::current_locale() == "en" {
            format!("Printer ready: {}", p.name)
        } else {
            format!("{} ({}): {}", i18n::tr("Printer"), i18n::tr("Ready"), p.name)
        };
        let text = notify_body(p, printing_on, queued_ids.contains(&k));
        send_notification(&summary, &text);
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avahi_entry_and_merge_prefers_ipps() {
        let ipp = build_found_entry(
            "Hall Printer",
            "_ipp._tcp",
            "hall.local.",
            "192.0.2.20",
            631,
            &[b"uuid=ABCD-1234".to_vec(), b"ty=Hall Co 5".to_vec(), b"rp=ipp/print".to_vec()],
        );
        let ipps = build_found_entry(
            "Hall Printer",
            "_ipps._tcp",
            "hall.local.",
            "192.0.2.20",
            631,
            &[b"uuid=abcd-1234".to_vec(), b"ty=Hall Co 5".to_vec(), b"rp=ipp/print".to_vec()],
        );
        assert_eq!(
            ipps.uri,
            "dnssd://Hall%20Printer._ipps._tcp.local/?uuid=abcd-1234"
        );
        let merged = merge_found(vec![ipp, ipps]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].secure);
    }

    #[test]
    fn test_avahi_loopback_is_usb() {
        let e = build_found_entry(
            "USB Printer",
            "_ipp._tcp",
            "localhost.",
            "127.0.0.1",
            60000,
            &[b"rp=ipp/print".to_vec()],
        );
        assert!(e.usb);
        assert_eq!(e.uri, "ipp://localhost:60000/ipp/print");
    }

    #[test]
    fn test_merge_found_caps_discovered_printers() {
        let printers: Vec<FoundPrinter> = (0..(MAX_FOUND_PRINTERS + 20))
            .map(|i| {
                build_found_entry(
                    &format!("NetPrinter-{i:03}"),
                    "_ipp._tcp",
                    "net.local.",
                    "192.0.2.10",
                    631,
                    &[b"rp=ipp/print".to_vec()],
                )
            })
            .collect();
        let merged = merge_found(printers);
        assert_eq!(merged.len(), MAX_FOUND_PRINTERS);
    }

    #[test]
    fn test_real_bus_rejected_by_stand_in_validation() {
        assert!(is_real_system_bus_address("unix:path=/run/dbus/system_bus_socket"));
        assert!(is_real_system_bus_address("unix:guid=abc,path=/var/run/dbus/system_bus_socket"));
        assert!(is_real_system_bus_address("system:foo"));
        assert!(!is_real_system_bus_address("unix:path=/tmp/fake-devices-bus"));
    }
}
