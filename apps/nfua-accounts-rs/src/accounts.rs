//! Read side of User Accounts: AccountsService over D-Bus, signed-in sessions from logind,
//! passwd/group database, and stage-2 helper (`io.github.nfuaos.Accounts1`) client.
//! 1:1 parity with `nfua-accounts/accounts.py` + `helperclient.py`.

use nfua_common_rs::i18n;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

pub const ACC: &str = "org.freedesktop.Accounts";
pub const ACC_PATH: &str = "/org/freedesktop/Accounts";
pub const USER_IFACE: &str = "org.freedesktop.Accounts.User";
pub const LOGIN1: &str = "org.freedesktop.login1";
pub const LOGIN1_PATH: &str = "/org/freedesktop/login1";
pub const LOGIN1_MGR: &str = "org.freedesktop.login1.Manager";
pub const LOGIN1_SESSION: &str = "org.freedesktop.login1.Session";
pub const STANDIN_NAME: &str = "io.github.nfuaos.AccountsStandIn";

pub const HELPER_NAME: &str = "io.github.nfuaos.Accounts1";
pub const HELPER_PATH: &str = "/io/github/nfuaos/Accounts1";
pub const HELPER_IFACE: &str = "io.github.nfuaos.Accounts1";

pub const REAL_SYSTEM_BUS: &[&str] = &[
    "unix:path=/run/dbus/system_bus_socket",
    "unix:path=/var/run/dbus/system_bus_socket",
];

pub const ADMIN_GROUPS: &[&str] = &["sudo", "admin"];
pub const UID_MIN: i64 = 1000;
pub const UID_MAX: i64 = 60_000;

pub const STANDARD: i32 = 0;
pub const ADMINISTRATOR: i32 = 1;

pub const MODE_REGULAR: i32 = 0;
pub const MODE_AT_LOGIN: i32 = 1;
pub const MODE_NONE: i32 = 2;

pub const POWERFUL_GROUPS: &[&str] = &[
    "sudo",
    "admin",
    "adm",
    "shadow",
    "disk",
    "root",
    "docker",
    "lxd",
    "libvirt",
    "kvm",
    "nopasswdlogin",
    "input",
    "incus-admin",
    "systemd-journal",
    "kmem",
    "wheel",
];

pub fn type_name(account_type: i32) -> &'static str {
    if account_type == ADMINISTRATOR {
        "Administrator"
    } else {
        "Standard user"
    }
}

pub fn type_display(account_type: i32) -> &'static str {
    i18n::tr(type_name(account_type))
}

pub fn group_word(name: &str) -> &'static str {
    match name {
        "sudo" => "Administrators: members can run anything as root (sudo) and approve administrator prompts",
        "admin" => "Administrators (old name): members approve administrator prompts",
        "users" => "Users: ordinary accounts",
        "adm" => "Can read the system logs",
        "lpadmin" => "Printer administrators: can add and change printers",
        "sambashare" => "Can share folders on the network (Samba usershares)",
        "plugdev" => "Can use removable devices",
        "dialout" => "Can use serial ports and modems",
        "cdrom" => "Can use CD and DVD drives",
        "dip" => "Can start dial-up connections",
        "audio" => "Can use sound devices directly",
        "video" => "Can use video devices directly",
        "render" => "Can use the graphics card for computing",
        "input" => "Can read keyboards and mice directly",
        "netdev" => "Can change network devices",
        "bluetooth" => "Can use Bluetooth",
        "scanner" => "Can use scanners",
        "kvm" => "Can run virtual machines (KVM)",
        "libvirt" => "Can manage virtual machines (libvirt)",
        "docker" => "Can control Docker (as powerful as root)",
        "lxd" => "Can control LXD containers (as powerful as root)",
        "incus-admin" => "Can control Incus containers (as powerful as root)",
        "shadow" => "Can read password hashes",
        "disk" => "Can read and write whole disks directly",
        "kmem" => "Can read kernel memory directly",
        "wheel" => "Administrators (traditional Unix group): members may gain root privileges",
        "root" => "The root account's group",
        "systemd-journal" => "Can read the whole system journal",
        "nopasswdlogin" => "Can sign in without a password",
        _ => "",
    }
}

pub fn system_bus_address() -> String {
    env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| REAL_SYSTEM_BUS[0].to_string())
}

pub fn is_real_bus(address: &str) -> bool {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return true;
    }
    for entry in trimmed.split(';') {
        let entry = entry.trim();
        let first = entry.split(',').next().unwrap_or("").trim();
        if REAL_SYSTEM_BUS.contains(&first) {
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
                }
            }
        }
    }
    false
}

/// Normalize a D-Bus error into `NotAuthorized: …` / `Dismissed: …` / `NoReply: …` / `ServiceUnknown: …` / `Failed: …`.
pub fn dbus_error_text(err: &zbus::Error) -> String {
    let full = err.to_string();
    let low = full.to_ascii_lowercase();
    let kind = if low.contains("dismissed") || low.contains("cancel") {
        "Dismissed"
    } else if low.contains("permissiondenied")
        || low.contains("notauthorized")
        || low.contains("accessdenied")
        || low.contains("not authorized")
    {
        "NotAuthorized"
    } else if low.contains("timeout") || low.contains("timed out") || low.contains("noreply") {
        "NoReply"
    } else if low.contains("serviceunknown") || low.contains("was not provided by any .service") {
        "ServiceUnknown"
    } else {
        "Failed"
    };
    format!("{kind}: {full}")
}

#[derive(Debug, Clone)]
pub struct Bus {
    pub address: String,
    conn: Option<Connection>,
    stand_in_cached: Option<bool>,
}

impl Bus {
    pub fn new(address: Option<String>) -> Self {
        Self {
            address: address.unwrap_or_else(system_bus_address),
            conn: None,
            stand_in_cached: None,
        }
    }

    pub fn conn(&mut self) -> Result<&Connection, String> {
        if self.conn.is_none() {
            let conn = if env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_some()
                || !is_real_bus(&self.address)
            {
                zbus::blocking::connection::Builder::address(self.address.as_str())
                    .map_err(|e| format!("the system bus cannot be reached: {e}"))?
                    .build()
                    .map_err(|e| format!("the system bus cannot be reached: {e}"))?
            } else {
                Connection::system()
                    .map_err(|e| format!("the system bus cannot be reached: {e}"))?
            };
            self.conn = Some(conn);
        }
        Ok(self.conn.as_ref().unwrap())
    }

    pub fn has_owner(&mut self, name: &str) -> bool {
        let Ok(conn) = self.conn() else {
            return false;
        };
        let Ok(rep) = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(name,),
        ) else {
            return false;
        };
        rep.body().deserialize::<bool>().unwrap_or(false)
    }

    pub fn list_activatable_names(&mut self) -> Vec<String> {
        let Ok(conn) = self.conn() else {
            return Vec::new();
        };
        let Ok(rep) = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListActivatableNames",
            &(),
        ) else {
            return Vec::new();
        };
        rep.body().deserialize::<Vec<String>>().unwrap_or_default()
    }

    pub fn stand_in(&mut self) -> bool {
        if let Some(v) = self.stand_in_cached {
            return v;
        }
        let v = !is_real_bus(&self.address) && self.has_owner(STANDIN_NAME);
        self.stand_in_cached = Some(v);
        v
    }

    pub fn helper_installed(&mut self) -> bool {
        if self.has_owner(HELPER_NAME) {
            return true;
        }
        self.list_activatable_names()
            .iter()
            .any(|n| n == HELPER_NAME)
    }

    pub fn helper_descriptions(&mut self) -> Descriptions {
        let Ok(conn) = self.conn() else {
            return Descriptions::default();
        };
        let Ok(rep) = conn.call_method(
            Some(HELPER_NAME),
            HELPER_PATH,
            Some(HELPER_IFACE),
            "GetDescriptions",
            &(),
        ) else {
            return Descriptions::default();
        };
        let Ok(raw_json) = rep.body().deserialize::<String>() else {
            return Descriptions::default();
        };
        serde_json::from_str::<Descriptions>(&raw_json).unwrap_or_default()
    }

    pub fn call_with_flags<B, R>(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
        interactive: bool,
    ) -> Result<R, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        let conn = self.conn()?;
        let proxy = zbus::blocking::Proxy::new(conn, dest, path, iface)
            .map_err(|e| dbus_error_text(&e))?;
        if interactive {
            proxy
                .call_with_flags::<_, _, R>(
                    method,
                    zbus::proxy::MethodFlags::AllowInteractiveAuth.into(),
                    body,
                )
                .map_err(|e| dbus_error_text(&e))?
                .ok_or_else(|| "Failed: empty D-Bus reply".to_string())
        } else {
            proxy
                .call::<_, _, R>(method, body)
                .map_err(|e| dbus_error_text(&e))
        }
    }

    pub fn get_all_props(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
    ) -> Result<HashMap<String, OwnedValue>, String> {
        let conn = self.conn()?;
        let rep = conn
            .call_method(
                Some(dest),
                path,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &(iface,),
            )
            .map_err(|e| dbus_error_text(&e))?;
        rep.body()
            .deserialize::<HashMap<String, OwnedValue>>()
            .map_err(|e| format!("Failed: {e}"))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Descriptions {
    #[serde(default)]
    pub users: BTreeMap<String, String>,
    #[serde(default)]
    pub groups: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct User {
    pub path: Option<String>,
    pub name: String,
    pub uid: i64,
    pub real_name: String,
    pub home: String,
    pub shell: String,
    pub account_type: i32,
    pub icon: String,
    pub locked: bool,
    pub password_mode: i32,
    pub hint_set: bool,
    pub autologin: bool,
    pub system: bool,
    pub local: bool,
    pub login_time: i64,
    pub groups: Vec<String>,
    pub signed_in: bool,
    #[serde(default)]
    pub has_processes: bool,
    pub me: bool,
    pub known: bool,
}

impl User {
    pub fn display(&self) -> &str {
        if self.real_name.is_empty() {
            &self.name
        } else {
            &self.real_name
        }
    }

    pub fn admin(&self) -> bool {
        self.account_type == ADMINISTRATOR
            || self.groups.iter().any(|g| ADMIN_GROUPS.contains(&g.as_str()))
    }

    pub fn usable_admin(&self) -> bool {
        self.admin() && !self.locked
    }

    pub fn password_text(&self) -> &'static str {
        if self.locked {
            "Disabled"
        } else if self.password_mode == MODE_NONE {
            "No password"
        } else if self.password_mode == MODE_AT_LOGIN {
            "Password set at next sign-in"
        } else {
            "Password protected"
        }
    }

    pub fn password_display(&self) -> &'static str {
        i18n::tr(self.password_text())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "real_name": self.real_name,
            "display": self.display(),
            "uid": self.uid,
            "type": if self.admin() { "administrator" } else { "standard" },
            "account_type": self.account_type,
            "picture": self.icon,
            "locked": self.locked,
            "password_mode": self.password_mode,
            "password": self.password_text(),
            "hint_set": self.hint_set,
            "autologin": self.autologin,
            "home": self.home,
            "shell": self.shell,
            "groups": self.groups,
            "signed_in": self.signed_in,
            "has_processes": self.has_processes,
            "is_current_user": self.me,
            "system": self.system,
            "known_to_accountsservice": self.known,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
    pub listed_members: Vec<String>,
    pub primary_of: Vec<String>,
    pub description: String,
}

impl Group {
    pub fn builtin(&self) -> bool {
        (self.gid as i64) < UID_MIN
    }

    pub fn personal(&self) -> bool {
        self.primary_of.len() == 1
            && self.primary_of[0] == self.name
            && self.listed_members.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "gid": self.gid,
            "members": self.members,
            "description": self.description,
            "builtin": self.builtin(),
            "personal": self.personal(),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct State {
    pub users: Vec<User>,
    pub system_users: Vec<User>,
    pub groups: Vec<Group>,
    pub me_name: Option<String>,
    pub errors: Vec<String>,
    pub accounts_ok: bool,
    pub stand_in: bool,
    pub helper: bool,
    pub descriptions: Descriptions,
}

impl State {
    pub fn me(&self) -> Option<&User> {
        let name = self.me_name.as_deref()?;
        self.user(name)
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users
            .iter()
            .chain(self.system_users.iter())
            .find(|u| u.name == name)
    }

    pub fn group(&self, name: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.name == name)
    }

    pub fn admins(&self, usable: bool) -> Vec<&User> {
        self.users
            .iter()
            .filter(|u| if usable { u.usable_admin() } else { u.admin() })
            .collect()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "users": self.users.iter().map(User::to_json).collect::<Vec<_>>(),
            "me": self.me_name,
            "accountsservice": self.accounts_ok,
            "stand_in": self.stand_in,
            "errors": self.errors,
        })
    }
}

#[derive(Debug, Clone)]
struct PasswdEntry {
    name: String,
    uid: i64,
    gid: u32,
    gecos: String,
    dir: String,
    shell: String,
}

#[derive(Debug, Clone)]
struct GroupEntry {
    name: String,
    gid: u32,
    mem: Vec<String>,
}

fn parse_passwd_file(path: &str) -> Result<Vec<PasswdEntry>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("passwd: {e}"))?;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let p: Vec<&str> = line.split(':').collect();
        if p.len() >= 7 {
            if let (Ok(uid), Ok(gid)) = (p[2].parse::<i64>(), p[3].parse::<u32>()) {
                out.push(PasswdEntry {
                    name: p[0].to_string(),
                    uid,
                    gid,
                    gecos: p[4].to_string(),
                    dir: p[5].to_string(),
                    shell: p[6].to_string(),
                });
            }
        }
    }
    Ok(out)
}

fn parse_group_file(path: &str) -> Result<Vec<GroupEntry>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("groups: {e}"))?;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let p: Vec<&str> = line.split(':').collect();
        if p.len() >= 4 {
            if let Ok(gid) = p[2].parse::<u32>() {
                let mem = p[3]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .collect();
                out.push(GroupEntry {
                    name: p[0].to_string(),
                    gid,
                    mem,
                });
            }
        }
    }
    Ok(out)
}

fn db_passwd(stand_in: bool, errors: &mut Vec<String>) -> Vec<PasswdEntry> {
    let path = if stand_in {
        env::var("NFUA_ACCOUNTS_PASSWD_FILE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/etc/passwd".into())
    } else {
        "/etc/passwd".into()
    };
    match parse_passwd_file(&path) {
        Ok(v) => v,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    }
}

fn db_group(stand_in: bool, errors: &mut Vec<String>) -> Vec<GroupEntry> {
    let path = if stand_in {
        env::var("NFUA_ACCOUNTS_GROUP_FILE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/etc/group".into())
    } else {
        "/etc/group".into()
    };
    match parse_group_file(&path) {
        Ok(v) => v,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    }
}

fn prop_str(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let v = map.get(key)?;
    String::try_from(v.try_clone().ok()?).ok()
}

fn prop_bool(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    let v = map.get(key)?;
    bool::try_from(v.try_clone().ok()?).ok()
}

fn prop_i64(map: &HashMap<String, OwnedValue>, key: &str) -> Option<i64> {
    let v = map.get(key)?;
    if let Ok(n) = i64::try_from(v.try_clone().ok()?) {
        return Some(n);
    }
    if let Ok(n) = u64::try_from(v.try_clone().ok()?) {
        return Some(n as i64);
    }
    if let Ok(n) = i32::try_from(v.try_clone().ok()?) {
        return Some(i64::from(n));
    }
    if let Ok(n) = u32::try_from(v.try_clone().ok()?) {
        return Some(i64::from(n));
    }
    None
}

fn user_from_props(
    raw: Option<&HashMap<String, OwnedValue>>,
    pw: Option<&PasswdEntry>,
    path: Option<String>,
) -> User {
    let gecos = pw
        .map(|p| p.gecos.split(',').next().unwrap_or("").to_string())
        .unwrap_or_default();
    if let Some(m) = raw {
        let name = prop_str(m, "UserName")
            .filter(|s| !s.is_empty())
            .or_else(|| pw.map(|p| p.name.clone()))
            .unwrap_or_default();
        let uid = prop_i64(m, "Uid")
            .or_else(|| pw.map(|p| p.uid))
            .unwrap_or(-1);
        let real_name = prop_str(m, "RealName").unwrap_or(gecos);
        let home = prop_str(m, "HomeDirectory")
            .filter(|s| !s.is_empty())
            .or_else(|| pw.map(|p| p.dir.clone()))
            .unwrap_or_default();
        let shell = prop_str(m, "Shell")
            .filter(|s| !s.is_empty())
            .or_else(|| pw.map(|p| p.shell.clone()))
            .unwrap_or_default();
        let account_type = prop_i64(m, "AccountType").unwrap_or(i64::from(STANDARD)) as i32;
        let icon = prop_str(m, "IconFile").unwrap_or_default();
        let locked = prop_bool(m, "Locked").unwrap_or(false);
        let password_mode = prop_i64(m, "PasswordMode").unwrap_or(i64::from(MODE_REGULAR)) as i32;
        let hint_set = prop_str(m, "PasswordHint")
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let autologin = prop_bool(m, "AutomaticLogin").unwrap_or(false);
        let system = prop_bool(m, "SystemAccount").unwrap_or(false);
        let local = prop_bool(m, "LocalAccount").unwrap_or(true);
        let login_time = prop_i64(m, "LoginTime").unwrap_or(0);
        User {
            path,
            name,
            uid,
            real_name,
            home,
            shell,
            account_type,
            icon,
            locked,
            password_mode,
            hint_set,
            autologin,
            system,
            local,
            login_time,
            groups: Vec::new(),
            signed_in: false,
            has_processes: false,
            me: false,
            known: true,
        }
    } else {
        let uid = pw.map(|p| p.uid).unwrap_or(-1);
        User {
            path: None,
            name: pw.map(|p| p.name.clone()).unwrap_or_default(),
            uid,
            real_name: gecos,
            home: pw.map(|p| p.dir.clone()).unwrap_or_default(),
            shell: pw.map(|p| p.shell.clone()).unwrap_or_default(),
            account_type: STANDARD,
            icon: String::new(),
            locked: false,
            password_mode: MODE_REGULAR,
            hint_set: false,
            autologin: false,
            system: !(UID_MIN..=UID_MAX).contains(&uid),
            local: true,
            login_time: 0,
            groups: Vec::new(),
            signed_in: false,
            has_processes: false,
            me: false,
            known: false,
        }
    }
}

pub fn find_user_path(bus: &mut Bus, name: &str) -> Result<String, String> {
    let conn = bus.conn()?;
    let rep = conn
        .call_method(Some(ACC), ACC_PATH, Some(ACC), "FindUserByName", &(name,))
        .map_err(|e| dbus_error_text(&e))?;
    let p: OwnedObjectPath = rep.body().deserialize().map_err(|e| format!("Failed: {e}"))?;
    Ok(p.as_str().to_string())
}

fn list_cached_users(bus: &mut Bus) -> Result<Vec<String>, String> {
    let conn = bus.conn()?;
    let rep = conn
        .call_method(Some(ACC), ACC_PATH, Some(ACC), "ListCachedUsers", &())
        .map_err(|e| dbus_error_text(&e))?;
    let paths: Vec<OwnedObjectPath> = rep
        .body()
        .deserialize()
        .map_err(|e| format!("Failed: {e}"))?;
    Ok(paths.into_iter().map(|p| p.as_str().to_string()).collect())
}

fn signed_in_uids(bus: &mut Bus, errors: &mut Vec<String>) -> HashSet<i64> {
    let mut out = HashSet::new();
    let sessions: Vec<(String, u32, String, String, OwnedObjectPath)> = {
        let Ok(conn) = bus.conn() else {
            return out;
        };
        match conn.call_method(
            Some(LOGIN1),
            LOGIN1_PATH,
            Some(LOGIN1_MGR),
            "ListSessions",
            &(),
        ) {
            Ok(rep) => match rep.body().deserialize() {
                Ok(v) => v,
                Err(e) => {
                    errors.push(format!("logind: {e}"));
                    return out;
                }
            },
            Err(e) => {
                errors.push(format!("logind: {}", dbus_error_text(&e)));
                return out;
            }
        }
    };
    for (_sid, uid, _name, _seat, path) in sessions {
        match bus.get_all_props(LOGIN1, path.as_str(), LOGIN1_SESSION) {
            Ok(props) => {
                let cls = prop_str(&props, "Class").unwrap_or_else(|| "user".into());
                let st = prop_str(&props, "State").unwrap_or_default();
                // Count "closing" sessions too (linger/residual processes may still be active).
                if is_active_user_session(&cls, &st) {
                    out.insert(i64::from(uid));
                }
            }
            Err(_) => {
                out.insert(i64::from(uid));
            }
        }
    }
    out
}

pub fn is_active_user_session(class: &str, state: &str) -> bool {
    let _ = state;
    matches!(class, "user" | "user-early" | "user-incomplete")
}

pub fn proc_dir(stand_in: bool) -> PathBuf {
    if stand_in {
        if let Some(p) = env::var_os("NFUA_ACCOUNTS_PROC_DIR").filter(|s| !s.is_empty()) {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("/proc")
}

fn parse_proc_status_uids(raw: &str) -> Vec<i64> {
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest
                .split_whitespace()
                .filter_map(|s| s.parse::<i64>().ok())
                .filter(|&u| u >= 0)
                .collect();
        }
    }
    Vec::new()
}

pub fn active_process_uids_in(proc_root: &Path) -> HashSet<i64> {
    let mut out = HashSet::new();
    let Ok(rd) = fs::read_dir(proc_root) else {
        return out;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) || name_str == "0" {
            continue;
        }
        let base = ent.path();
        match fs::read_to_string(base.join("status")) {
            Ok(raw) => {
                let uids = parse_proc_status_uids(&raw);
                if uids.is_empty() {
                    if let Ok(md) = fs::metadata(&base) {
                        out.insert(i64::from(md.uid()));
                    }
                } else {
                    for u in uids {
                        out.insert(u);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                if let Ok(md) = fs::metadata(&base) {
                    out.insert(i64::from(md.uid()));
                }
            }
        }
    }
    out
}

pub fn user_has_running_processes_in(uid: i64, proc_root: &Path) -> bool {
    if uid < 0 {
        return false;
    }
    active_process_uids_in(proc_root).contains(&uid)
}

pub fn user_has_running_processes(uid: i64, stand_in: bool) -> bool {
    user_has_running_processes_in(uid, &proc_dir(stand_in))
}

/// Optional JSON mock fixture for safe tests & visual proof without touching real system accounts.
#[derive(Debug, Deserialize)]
struct MockFixture {
    users: Vec<User>,
    #[serde(default)]
    system_users: Vec<User>,
    #[serde(default)]
    groups: Vec<Group>,
    #[serde(default)]
    me: Option<String>,
    #[serde(default)]
    helper: bool,
    #[serde(default)]
    descriptions: Descriptions,
    #[serde(default)]
    stand_in: bool,
}

fn read_mock_state(path: &str) -> Option<State> {
    let raw = fs::read_to_string(path).ok()?;
    let fx: MockFixture = serde_json::from_str(&raw).ok()?;
    let mut st = State {
        users: fx.users,
        system_users: fx.system_users,
        groups: fx.groups,
        me_name: fx.me,
        errors: Vec::new(),
        accounts_ok: true,
        stand_in: fx.stand_in,
        helper: fx.helper,
        descriptions: fx.descriptions,
    };
    if st.me_name.is_none() {
        st.me_name = st
            .users
            .iter()
            .find(|u| u.me)
            .or_else(|| st.users.first())
            .map(|u| u.name.clone());
    }
    Some(st)
}

/// Read full state from AccountsService + logind + passwd/group + helper. Never panics.
pub fn read_state(bus: &mut Bus) -> State {
    if let Ok(mock_path) = env::var("NFUA_ACCOUNTS_MOCK_JSON") {
        if !mock_path.is_empty() {
            if let Some(st) = read_mock_state(&mock_path) {
                return st;
            }
        }
    }

    let mut st = State::default();
    let myuid = unsafe { libc::getuid() } as i64;
    st.stand_in = bus.stand_in();

    let mut by_name: HashMap<String, User> = HashMap::new();
    match list_cached_users(bus) {
        Ok(paths) => {
            for p in paths {
                match bus.get_all_props(ACC, &p, USER_IFACE) {
                    Ok(raw) => {
                        let u = user_from_props(Some(&raw), None, Some(p));
                        if !u.name.is_empty() {
                            by_name.insert(u.name.clone(), u);
                        }
                    }
                    Err(e) => st.errors.push(format!("AccountsService {p}: {e}")),
                }
            }
            st.accounts_ok = true;
        }
        Err(e) => st.errors.push(format!("AccountsService: {e}")),
    }

    let mut pw_all = db_passwd(st.stand_in, &mut st.errors);
    pw_all.sort_by_key(|p| p.uid);

    let mut primary_by_gid: HashMap<u32, Vec<String>> = HashMap::new();
    for p in &pw_all {
        primary_by_gid
            .entry(p.gid)
            .or_default()
            .push(p.name.clone());
    }

    for p in &pw_all {
        if by_name.contains_key(&p.name) {
            continue;
        }
        if (UID_MIN..=UID_MAX).contains(&p.uid) && st.accounts_ok {
            if let Ok(path) = find_user_path(bus, &p.name) {
                if let Ok(raw) = bus.get_all_props(ACC, &path, USER_IFACE) {
                    let u = user_from_props(Some(&raw), Some(p), Some(path));
                    by_name.insert(u.name.clone(), u);
                    continue;
                }
            }
        }
        let u = user_from_props(None, Some(p), None);
        if (UID_MIN..=UID_MAX).contains(&p.uid) {
            by_name.insert(u.name.clone(), u);
        } else {
            st.system_users.push(u);
        }
    }

    let mut human = Vec::new();
    for (_k, u) in by_name {
        if !u.system || (UID_MIN..=UID_MAX).contains(&u.uid) {
            human.push(u);
        } else {
            st.system_users.push(u);
        }
    }
    human.sort_by(|a, b| {
        (a.uid != myuid)
            .cmp(&(b.uid != myuid))
            .then_with(|| a.display().to_lowercase().cmp(&b.display().to_lowercase()))
    });
    st.users = human;

    // Groups
    let gr_all = db_group(st.stand_in, &mut st.errors);
    let mut groups = Vec::with_capacity(gr_all.len());
    for g in gr_all {
        let primary_of = primary_by_gid.get(&g.gid).cloned().unwrap_or_default();
        let mut all_members: BTreeSet<String> = g.mem.iter().cloned().collect();
        for p in &primary_of {
            all_members.insert(p.clone());
        }
        groups.push(Group {
            description: group_word(&g.name).to_string(),
            name: g.name,
            gid: g.gid,
            members: all_members.into_iter().collect(),
            listed_members: g.mem,
            primary_of,
        });
    }
    groups.sort_by(|a, b| a.name.cmp(&b.name));

    let mut member_of: HashMap<String, BTreeSet<String>> = HashMap::new();
    for g in &groups {
        for m in &g.members {
            member_of.entry(m.clone()).or_default().insert(g.name.clone());
        }
    }
    for u in st.users.iter_mut().chain(st.system_users.iter_mut()) {
        if let Some(gs) = member_of.get(&u.name) {
            u.groups = gs.iter().cloned().collect();
        }
    }
    st.groups = groups;

    // Sessions & running processes
    let uids = signed_in_uids(bus, &mut st.errors);
    let proc_uids = active_process_uids_in(&proc_dir(st.stand_in));
    for u in &mut st.users {
        u.signed_in = uids.contains(&u.uid);
        u.has_processes = proc_uids.contains(&u.uid);
        u.me = u.uid == myuid;
        if u.me {
            st.me_name = Some(u.name.clone());
        }
    }
    if st.me_name.is_none() {
        if let Some(p) = pw_all.iter().find(|p| p.uid == myuid) {
            if let Some(u) = st
                .users
                .iter_mut()
                .chain(st.system_users.iter_mut())
                .find(|u| u.name == p.name)
            {
                u.me = true;
                st.me_name = Some(u.name.clone());
            }
        }
    }

    st.helper = bus.helper_installed();
    if st.helper {
        st.descriptions = bus.helper_descriptions();
    }
    st
}

/// lusrmgr's Groups folder filter: by default hides personal groups and unlisted daemon groups.
pub fn interesting_groups(groups: &[Group], show_all: bool) -> Vec<&Group> {
    if show_all {
        return groups.iter().collect();
    }
    groups
        .iter()
        .filter(|g| !g.personal() && (!g.builtin() || !group_word(&g.name).is_empty()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_closing_session_powerful_groups_and_proc_uid_detection() {
        assert!(is_active_user_session("user", "closing"));
        assert!(is_active_user_session("user-early", "closing"));
        assert!(!is_active_user_session("greeter", "active"));

        for g in [
            "nopasswdlogin",
            "input",
            "incus-admin",
            "systemd-journal",
            "kmem",
            "wheel",
        ] {
            assert!(POWERFUL_GROUPS.contains(&g), "missing powerful group: {g}");
            assert!(!group_word(g).is_empty(), "missing description for: {g}");
        }

        assert!(is_real_bus("unix:path=/run/dbus/system_bus_socket"));
        assert!(is_real_bus(
            "unix:guid=1234,path=/run/dbus/system_bus_socket"
        ));
        assert!(is_real_bus("unix:path=/var/run/dbus/system_bus_socket"));
        assert!(!is_real_bus("unix:path=/tmp/fake-standin-bus"));

        let tmp = PathBuf::from(format!("/tmp/nfua-acc-proc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("4321")).unwrap();
        fs::write(
            tmp.join("4321/status"),
            "Name:\tbash\nUid:\t1002\t1002\t1002\t1002\n",
        )
        .unwrap();
        assert!(user_has_running_processes_in(1002, &tmp));
        assert!(!user_has_running_processes_in(1003, &tmp));
        let _ = fs::remove_dir_all(&tmp);
    }
}
