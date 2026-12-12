//! Native `zbus` systemd D-Bus client (`org.freedesktop.systemd1`) for both system and user scopes.
//!
//! - Connects to `$NFUA_SERVICES_SYSTEM_ADDRESS` / `$NFUA_SERVICES_USER_ADDRESS` (peer-to-peer
//!   D-Bus stand-in server in tests/benchmarks) OR real system/session bus when not in a test harness.
//! - Sends `Flags::AllowInteractiveAuth` on all system-scope mutations so polkit prompts the user
//!   natively (zero `sudo`, zero `pkexec`).
//! - Writes/removes system recovery drop-ins via `StartTransientUnit` matching `sysbus.py`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use zbus::blocking::Connection;
use zbus::proxy::MethodFlags;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::protect::{self, in_harness, Scope};

pub const DEST: &str = "org.freedesktop.systemd1";
pub const PATH: &str = "/org/freedesktop/systemd1";
pub const MANAGER: &str = "org.freedesktop.systemd1.Manager";
pub const UNIT_IFACE: &str = "org.freedesktop.systemd1.Unit";
pub const SERVICE_IFACE: &str = "org.freedesktop.systemd1.Service";
pub const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

pub type UnitRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

pub type UnitFileRow = (String, String);

pub type ExecStartRow = (
    String,
    Vec<String>,
    bool,
    u64,
    u64,
    u64,
    u64,
    u32,
    i32,
    i32,
);

const ROOT_SCRIPT: &str = r#"set -eu
op=$1; path=$2; dir=$(dirname -- "$path"); tmp=""
trap 'rm -f -- "$tmp"' EXIT
case "$op" in
write) mkdir -p -- "$dir"; tmp=$(mktemp -- "$dir/.nfua.XXXXXX"); printf '%s' "$3" | base64 -d > "$tmp"
       chmod 0644 -- "$tmp"; mv -f -- "$tmp" "$path";;
remove) rm -f -- "$path"
        case "$dir" in /etc/systemd/system/*.d) rmdir -- "$dir" 2>/dev/null || true;; esac;;
*) exit 2;;
esac"#;

fn extract_unix_socket_path(addr: &str) -> Option<String> {
    let trimmed = addr.trim();
    if trimmed.is_empty()
        || trimmed.contains([';', '\0', '%', '\n', '\r', ','])
    {
        return None;
    }
    let rest = trimmed.strip_prefix("unix:path=")?;
    if rest.is_empty() || !rest.starts_with('/') {
        return None;
    }
    Some(rest.to_string())
}

fn is_real_bus_socket_path(path: &Path) -> bool {
    let real_system = [
        Path::new("/run/dbus/system_bus_socket"),
        Path::new("/var/run/dbus/system_bus_socket"),
    ];
    if real_system.iter().any(|p| path == *p || path.starts_with("/run/dbus/") || path.starts_with("/var/run/dbus/")) {
        return true;
    }
    if path.starts_with("/run/user/") && path.file_name().is_some_and(|n| n == "bus") {
        return true;
    }
    for var in ["DBUS_SYSTEM_BUS_ADDRESS", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Ok(val) = env::var(var) {
            for part in val.split(';') {
                if let Some(p_str) = part.trim().strip_prefix("unix:path=").and_then(|r| r.split(',').next()) {
                    let p = Path::new(p_str);
                    if path == p || fs::canonicalize(p).ok().as_deref() == Some(path) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Validate a stand-in D-Bus socket address so real system/user D-Bus sockets (or symlinks /
/// D-Bus multi-address fallbacks pointing at them) can never bypass the read-only gate.
pub fn validate_stand_in_address(raw: &str) -> Result<String, String> {
    let Some(sock_str) = extract_unix_socket_path(raw) else {
        return Err("stand-in bus address must be a single unix:path=/... socket".into());
    };
    let sock_path = Path::new(&sock_str);
    if is_real_bus_socket_path(sock_path) {
        return Err("stand-in bus address cannot point to a real system or user D-Bus socket".into());
    }
    if let Ok(meta) = fs::symlink_metadata(sock_path) {
        if meta.file_type().is_symlink() {
            return Err("stand-in bus socket cannot be a symlink".into());
        }
        // SAFETY: `geteuid()` always succeeds.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 && meta.uid() != euid {
            return Err("stand-in bus socket must be owned by the current user".into());
        }
    }
    let canonical = match fs::canonicalize(sock_path) {
        Ok(c) => c,
        Err(_) => {
            let Some(parent) = sock_path.parent() else {
                return Err("stand-in bus path has no parent directory".into());
            };
            let Some(fname) = sock_path.file_name() else {
                return Err("stand-in bus path has no socket name".into());
            };
            let Ok(parent_c) = fs::canonicalize(parent) else {
                return Err("stand-in bus directory does not exist".into());
            };
            parent_c.join(fname)
        }
    };
    if is_real_bus_socket_path(&canonical) {
        return Err("stand-in bus address resolves to a real system or user D-Bus socket".into());
    }
    Ok(format!("unix:path={sock_str}"))
}

pub fn stand_in_address(scope: Scope) -> Option<String> {
    let key = match scope {
        Scope::System => "NFUA_SERVICES_SYSTEM_ADDRESS",
        Scope::User => "NFUA_SERVICES_USER_ADDRESS",
    };
    let raw = env::var(key).ok().filter(|v| !v.trim().is_empty())?;
    validate_stand_in_address(&raw).ok()
}

pub fn format_dbus_error(err: &str) -> String {
    if err.contains("AccessDenied") || err.contains("InteractiveAuthorizationRequired") {
        let rest = err.rsplit_once(": ").map(|(_, r)| r.trim()).unwrap_or("not authorized");
        return format!("Access is denied. (polkit: {rest})");
    }
    if err.contains("NoSuchUnit") {
        let rest = err.rsplit_once(": ").map(|(_, r)| r.trim()).unwrap_or(err);
        return format!("The specified service does not exist as an installed service. ({rest})");
    }
    err.to_string()
}

pub fn is_access_denied(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    err.contains("AccessDenied")
        || err.contains("InteractiveAuthorizationRequired")
        || low.contains("not authorized")
}

#[cfg(test)]
pub fn unit_object_path(name: &str) -> String {
    let mut out = String::with_capacity(PATH.len() + 6 + name.len() * 2);
    out.push_str(PATH);
    out.push_str("/unit/");
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_alphanumeric() && !(i == 0 && ch.is_ascii_digit()) {
            out.push(ch);
        } else {
            out.push_str(&format!("_{:02x}", ch as u32));
        }
    }
    out
}

pub fn is_valid_root_dropin_path(path: &str) -> bool {
    if path.contains("..") {
        return false;
    }
    let Some(rest) = path.strip_prefix("/etc/systemd/system/") else {
        return false;
    };
    let Some((dir, file)) = rest.split_once('/') else {
        return false;
    };
    if file != "90-nfua-services.conf" {
        return false;
    }
    let Some(unit) = dir.strip_suffix(".service.d") else {
        return false;
    };
    !unit.is_empty()
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'@' | b'-'))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Thread-safe lazy wrapper around one systemd D-Bus manager (system or user).
pub struct Manager {
    pub scope: Scope,
    address: Option<String>,
    conn: Mutex<Option<Connection>>,
}

impl Manager {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            address: stand_in_address(scope),
            conn: Mutex::new(None),
        }
    }

    pub fn is_fake(&self) -> bool {
        self.address.is_some()
    }

    pub fn dest(&self) -> Option<&'static str> {
        Some(DEST)
    }

    pub fn connect(&self) -> Result<Connection, String> {
        let mut guard = self.conn.lock().map_err(|_| "manager lock poisoned".to_string())?;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        let c = if let Some(addr) = &self.address {
            let safe_addr = validate_stand_in_address(addr)?;
            zbus::blocking::connection::Builder::address(safe_addr.as_str())
                .map_err(|e| format!("invalid address: {e}"))?
                .build()
                .map_err(|e| format!("bus connect failed: {e}"))?
        } else if in_harness() {
            return Err(format!(
                "test harness without a stand-in manager: the real {} manager is never used",
                self.scope.as_str()
            ));
        } else {
            match self.scope {
                Scope::System => {
                    Connection::system().map_err(|e| format!("system bus unavailable: {e}"))?
                }
                Scope::User => {
                    Connection::session().map_err(|e| format!("session bus unavailable: {e}"))?
                }
            }
        };
        *guard = Some(c.clone());
        Ok(c)
    }

    fn call_raw<B, R>(
        &self,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
        interactive: bool,
    ) -> Result<R, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'a> zbus::zvariant::DynamicDeserialize<'a>,
    {
        let conn = self.connect()?;
        if !interactive {
            let reply = conn
                .call_method(self.dest(), path, Some(iface), method, body)
                .map_err(|e| format_dbus_error(&e.to_string()))?;
            return reply
                .body()
                .deserialize::<R>()
                .map_err(|e| format!("decode {method}: {e}"));
        }
        let mut pb = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&conn)
            .path(path)
            .map_err(|e| e.to_string())?
            .interface(iface)
            .map_err(|e| e.to_string())?
            .cache_properties(zbus::proxy::CacheProperties::No);
        if let Some(d) = self.dest() {
            pb = pb.destination(d).map_err(|e| e.to_string())?;
        }
        let proxy = pb.build().map_err(|e| e.to_string())?;
        let opt = proxy
            .call_with_flags::<_, _, R>(method, MethodFlags::AllowInteractiveAuth.into(), body)
            .map_err(|e| format_dbus_error(&e.to_string()))?;
        opt.ok_or_else(|| format!("empty reply for {method}"))
    }

    fn call_void<B: serde::Serialize + zbus::zvariant::DynamicType>(
        &self,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
        interactive: bool,
    ) -> Result<(), String> {
        let conn = self.connect()?;
        if !interactive {
            conn.call_method(self.dest(), path, Some(iface), method, body)
                .map_err(|e| format_dbus_error(&e.to_string()))?;
            return Ok(());
        }
        let mut pb = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&conn)
            .path(path)
            .map_err(|e| e.to_string())?
            .interface(iface)
            .map_err(|e| e.to_string())?
            .cache_properties(zbus::proxy::CacheProperties::No);
        if let Some(d) = self.dest() {
            pb = pb.destination(d).map_err(|e| e.to_string())?;
        }
        let proxy = pb.build().map_err(|e| e.to_string())?;
        let _ = proxy
            .call_with_flags::<_, _, ()>(
                method,
                MethodFlags::AllowInteractiveAuth.into(),
                body,
            )
            .map_err(|e| format_dbus_error(&e.to_string()))?;
        Ok(())
    }

    // ------------------------------------------------------------------ reads
    pub fn list_units(&self) -> Result<Vec<UnitRow>, String> {
        let states: Vec<&str> = Vec::new();
        let patterns: Vec<&str> = vec!["*.service"];
        self.call_raw(
            PATH,
            MANAGER,
            "ListUnitsByPatterns",
            &(states, patterns),
            false,
        )
    }

    pub fn list_unit_files(&self) -> Result<Vec<UnitFileRow>, String> {
        let states: Vec<&str> = Vec::new();
        let patterns: Vec<&str> = vec!["*.service"];
        self.call_raw(
            PATH,
            MANAGER,
            "ListUnitFilesByPatterns",
            &(states, patterns),
            false,
        )
    }

    pub fn get_all_props(
        &self,
        path: &str,
        iface: &str,
    ) -> Result<HashMap<String, OwnedValue>, String> {
        self.call_raw(path, PROPS_IFACE, "GetAll", &(iface,), false)
    }

    pub fn get_prop(&self, path: &str, iface: &str, prop: &str) -> Result<OwnedValue, String> {
        self.call_raw(path, PROPS_IFACE, "Get", &(iface, prop), false)
    }

    pub fn unit_path(&self, name: &str, load: bool) -> Result<Option<String>, String> {
        match self.call_raw::<_, OwnedObjectPath>(PATH, MANAGER, "GetUnit", &(name,), false) {
            Ok(p) => Ok(Some(p.as_str().to_string())),
            Err(_) if !load => Ok(None),
            Err(_) => {
                let p: OwnedObjectPath =
                    self.call_raw(PATH, MANAGER, "LoadUnit", &(name,), false)?;
                Ok(Some(p.as_str().to_string()))
            }
        }
    }

    pub fn subscribe(&self) -> Result<(), String> {
        match self.call_void(PATH, MANAGER, "Subscribe", &(), false) {
            Ok(()) => Ok(()),
            Err(e) if e.contains("AlreadySubscribed") => Ok(()),
            Err(e) => Err(e),
        }
    }

    // ------------------------------------------------------------------ changes
    fn interactive(&self) -> bool {
        self.scope == Scope::System
    }

    pub fn find_start_conflict(&self, name: &str) -> Option<(String, String)> {
        const PULL_KEYS: &[&str] = &["Requires", "Requisite", "Wants", "BindsTo", "Upholds"];
        const MAX_VISITED: usize = 256;

        fn prop_vec(map: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
            map.get(key)
                .and_then(|v| Vec::<String>::try_from(v.try_clone().ok()?).ok())
                .unwrap_or_default()
        }

        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        let mut checked_aliases: HashSet<String> = HashSet::new();
        visited.insert(name.to_string());
        queue.push_back(name.to_string());

        while let Some(cur) = queue.pop_front() {
            let Ok(Some(upath)) = self.unit_path(&cur, true) else {
                continue;
            };
            let Ok(uprops) = self.get_all_props(&upath, UNIT_IFACE) else {
                continue;
            };

            let mut conflicts = prop_vec(&uprops, "Conflicts");
            conflicts.extend(prop_vec(&uprops, "ConflictedBy"));
            // Pass 1: direct pattern match against stop-blocked unit names.
            for target in &conflicts {
                if let Some(why) = protect::hard_blocks(self.scope, target).get("stop") {
                    return Some((target.clone(), why.clone()));
                }
            }
            // Pass 2: resolve Names on already-loaded conflicting units in case an alias matched.
            for target in conflicts {
                if !checked_aliases.insert(target.clone()) {
                    continue;
                }
                if let Ok(Some(tpath)) = self.unit_path(&target, false) {
                    if let Ok(tprops) = self.get_all_props(&tpath, UNIT_IFACE) {
                        let tnames = prop_vec(&tprops, "Names");
                        let refs: Vec<&str> = tnames.iter().map(String::as_str).collect();
                        if let Some(why) = protect::hard_blocks_for(self.scope, &refs).get("stop") {
                            return Some((target, why.clone()));
                        }
                    }
                }
            }

            for pk in PULL_KEYS {
                for dep in prop_vec(&uprops, pk) {
                    if visited.len() >= MAX_VISITED {
                        break;
                    }
                    if visited.insert(dep.clone()) {
                        queue.push_back(dep);
                    }
                }
            }
        }
        None
    }

    pub fn ensure_no_start_conflict(&self, name: &str) -> Result<(), String> {
        if let Some((blocked_unit, why)) = self.find_start_conflict(name) {
            return Err(protect::blocked_text(&format!(
                "starting {name} conflicts with {blocked_unit} ({why})"
            )));
        }
        Ok(())
    }

    pub fn start_unit(&self, name: &str) -> Result<(), String> {
        self.ensure_no_start_conflict(name)?;
        let _: OwnedObjectPath = self.call_raw(
            PATH,
            MANAGER,
            "StartUnit",
            &(name, "replace"),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn stop_unit(&self, name: &str) -> Result<(), String> {
        let _: OwnedObjectPath = self.call_raw(
            PATH,
            MANAGER,
            "StopUnit",
            &(name, "replace"),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn restart_unit(&self, name: &str) -> Result<(), String> {
        self.ensure_no_start_conflict(name)?;
        let _: OwnedObjectPath = self.call_raw(
            PATH,
            MANAGER,
            "RestartUnit",
            &(name, "replace"),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn freeze_unit(&self, name: &str) -> Result<(), String> {
        self.call_void(PATH, MANAGER, "FreezeUnit", &(name,), self.interactive())
    }

    pub fn thaw_unit(&self, name: &str) -> Result<(), String> {
        self.call_void(PATH, MANAGER, "ThawUnit", &(name,), self.interactive())
    }

    pub fn enable_unit_files(&self, name: &str) -> Result<(), String> {
        let _: (bool, Vec<(String, String, String)>) = self.call_raw(
            PATH,
            MANAGER,
            "EnableUnitFiles",
            &(vec![name], false, false),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn disable_unit_files(&self, name: &str) -> Result<(), String> {
        let _: Vec<(String, String, String)> = self.call_raw(
            PATH,
            MANAGER,
            "DisableUnitFiles",
            &(vec![name], false),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn mask_unit_files(&self, name: &str) -> Result<(), String> {
        let _: Vec<(String, String, String)> = self.call_raw(
            PATH,
            MANAGER,
            "MaskUnitFiles",
            &(vec![name], false, false),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn unmask_unit_files(&self, name: &str) -> Result<(), String> {
        let _: Vec<(String, String, String)> = self.call_raw(
            PATH,
            MANAGER,
            "UnmaskUnitFiles",
            &(vec![name], false),
            self.interactive(),
        )?;
        Ok(())
    }

    pub fn reload(&self) -> Result<(), String> {
        self.call_void(PATH, MANAGER, "Reload", &(), self.interactive())
    }

    /// Write or remove a system recovery drop-in via a transient oneshot service (polkit asks).
    pub fn root_file(&self, op: &str, path: &str, data: Option<&str>) -> Result<String, String> {
        if self.scope != Scope::System {
            return Err("root writes are for the system manager only".into());
        }
        if (op != "write" && op != "remove") || !is_valid_root_dropin_path(path) {
            return Err(format!("refused root path {path:?}"));
        }
        let b64 = if op == "write" {
            base64_encode(data.unwrap_or("").as_bytes())
        } else {
            String::new()
        };
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            % 1_000_000_000;
        let unit_name = format!("nfua-services-write-{}-{ts_ms}.service", std::process::id());
        let mut argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            ROOT_SCRIPT.to_string(),
            "sh".to_string(),
            op.to_string(),
            path.to_string(),
        ];
        if op == "write" {
            argv.push(b64);
        }
        let desc = format!("Services: {op} {path}");
        let exec_ex: Vec<(String, Vec<String>, Vec<String>)> = vec![(
            "/bin/sh".to_string(),
            argv,
            vec!["no-env-expand".to_string()],
        )];
        let props: Vec<(&str, Value<'_>)> = vec![
            ("Description", Value::from(desc)),
            ("Type", Value::from("oneshot")),
            ("NoNewPrivileges", Value::from(true)),
            ("PrivateNetwork", Value::from(true)),
            ("ExecStartEx", Value::from(exec_ex)),
        ];
        let aux: Vec<(String, Vec<(String, Value<'_>)>)> = Vec::new();
        let _: OwnedObjectPath = self.call_raw(
            PATH,
            MANAGER,
            "StartTransientUnit",
            &(unit_name.as_str(), "fail", props, aux),
            true,
        )?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let Ok(Some(up)) = self.unit_path(&unit_name, false) else {
                return Ok(unit_name);
            };
            let st = self
                .get_prop(&up, UNIT_IFACE, "ActiveState")
                .ok()
                .and_then(|v| String::try_from(v).ok())
                .unwrap_or_default();
            if st == "inactive" {
                return Ok(unit_name);
            }
            if st == "failed" {
                let _ = self.call_void(
                    PATH,
                    MANAGER,
                    "ResetFailedUnit",
                    &(unit_name.as_str(),),
                    true,
                );
                return Err(format!(
                    "the root helper could not {op} {path} (see journalctl -u {unit_name})"
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(format!("the root helper did not finish in 30 s ({unit_name})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unit_object_path_escaping() {
        assert_eq!(
            unit_object_path("cups.service"),
            "/org/freedesktop/systemd1/unit/cups_2eservice"
        );
        assert_eq!(
            unit_object_path("user@1000.service"),
            "/org/freedesktop/systemd1/unit/user_401000_2eservice"
        );
        assert_eq!(
            unit_object_path("1foo.service"),
            "/org/freedesktop/systemd1/unit/_31foo_2eservice"
        );
    }

    #[test]
    fn test_root_dropin_path_validation() {
        assert!(is_valid_root_dropin_path(
            "/etc/systemd/system/cups.service.d/90-nfua-services.conf"
        ));
        assert!(!is_valid_root_dropin_path(
            "/etc/systemd/system/cups.service.d/other.conf"
        ));
        assert!(!is_valid_root_dropin_path(
            "/etc/systemd/system/../passwd"
        ));
        assert!(!is_valid_root_dropin_path(
            "/tmp/cups.service.d/90-nfua-services.conf"
        ));
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"[Service]\nRestart=on-failure\n"), "W1NlcnZpY2VdClJlc3RhcnQ9b24tZmFpbHVyZQo=");
    }

    #[test]
    fn test_stand_in_address_validation_blocks_real_bus_and_symlinks() {
        let uid = unsafe { libc::geteuid() };
        assert!(validate_stand_in_address("unix:path=/run/dbus/system_bus_socket").is_err());
        assert!(validate_stand_in_address("unix:path=/var/run/dbus/system_bus_socket").is_err());
        assert!(validate_stand_in_address(&format!("unix:path=/run/user/{uid}/bus")).is_err());
        assert!(validate_stand_in_address("unix:path=/tmp/ok.sock;unix:path=/run/dbus/system_bus_socket").is_err());
        assert!(validate_stand_in_address("unix:path=/tmp/%2frun%2fdbus").is_err());
        assert!(validate_stand_in_address("unix:abstract=/tmp/fake").is_err());

        let tmp = std::env::temp_dir().join(format!("nfua-svc-bus-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("fake.sock");
        assert!(validate_stand_in_address(&format!("unix:path={}", sock.display())).is_ok());
        let link = tmp.join("evil-link.sock");
        let _ = std::os::unix::fs::symlink("/run/dbus/system_bus_socket", &link);
        assert!(validate_stand_in_address(&format!("unix:path={}", link.display())).is_err());

        // Attempting to point NFUA_SERVICES_SYSTEM_ADDRESS at the real system bus socket
        // must NOT mark Manager as fake or disable change_gate().
        env::set_var("NFUA_SERVICES_SYSTEM_ADDRESS", "unix:path=/run/dbus/system_bus_socket");
        env::set_var("NFUA_SERVICES_READONLY", "1");
        let m = Manager::new(Scope::System);
        assert!(!m.is_fake());
        assert!(protect::change_gate(m.is_fake()).is_some());
        env::remove_var("NFUA_SERVICES_SYSTEM_ADDRESS");
        env::remove_var("NFUA_SERVICES_READONLY");

        let _ = fs::remove_dir_all(&tmp);
    }
}
