//! Local Users and Groups, read-only: reads NSS (`getpwent`/`getgrent`, fallback `/etc/passwd`
//! and `/etc/group`) or `$NFUA_COMPMGMT_USERS_FIXTURE` JSON for isolated tests. Nothing is written.

use std::collections::{BTreeSet, HashMap};
use std::ffi::CStr;
use std::fs;

use nfua_common_rs::i18n::{self, MsgKey};
use serde_json::{json, Value};

use crate::snapins;

const NO_LOGIN: &[&str] = &[
    "/usr/sbin/nologin",
    "/sbin/nologin",
    "/bin/false",
    "/usr/bin/false",
    "",
];

fn group_description(name: &str) -> &'static str {
    match name {
        "root" => "The superuser's group",
        "sudo" => "Members can run programs as an administrator (sudo)",
        "admin" => "Members can run programs as an administrator (legacy)",
        "adm" => "Members can read the system logs",
        "lpadmin" => "Members can manage printers",
        "sambashare" => "Members can share folders on the network",
        "plugdev" => "Members can use removable devices",
        "dialout" => "Members can use serial ports and modems",
        "audio" => "Direct access to sound devices",
        "video" => "Direct access to video devices",
        "render" => "Direct access to the GPU's render nodes",
        "input" => "Direct access to input devices",
        "cdrom" => "Direct access to optical drives",
        "disk" => "Raw access to disks",
        "docker" => "Members can use Docker",
        "users" => "Ordinary users",
        "nogroup" => "No group (unprivileged)",
        "systemd-journal" => "Members can read every log of the journal",
        "netdev" => "Members can manage network devices",
        "bluetooth" => "Members can use Bluetooth",
        "kvm" => "Members can run virtual machines (KVM)",
        "libvirt" => "Members can manage virtual machines",
        "vboxusers" => "Members can use virtual machine USB devices",
        "shadow" => "Can read the password hashes",
        "tty" => "Terminals",
        "lp" => "Printing",
        "mail" => "Mail",
        "staff" => "Can change /usr/local (historic)",
        _ => "",
    }
}

fn user_builtin_text(name: &str) -> Option<&'static str> {
    match name {
        "root" => Some("Built-in account for administering the computer (the superuser)"),
        "nobody" => Some("Built-in account with no rights (used by services)"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub full: String,
    pub home: String,
    pub shell: String,
    pub groups: Vec<String>,
    pub primary: String,
    pub kind: String, // "user" | "superuser" | "system"
    pub admin: bool,
}

impl Account {
    fn new(name: String, uid: u32, gid: u32, gecos: &str, home: String, shell: String) -> Self {
        let first = gecos.split(',').next().unwrap_or("");
        let full = if !first.is_empty() && first != name {
            first.to_string()
        } else {
            String::new()
        };
        Self {
            name,
            uid,
            gid,
            full,
            home,
            shell,
            groups: Vec::new(),
            primary: String::new(),
            kind: "user".to_string(),
            admin: false,
        }
    }

    pub fn can_sign_in(&self) -> bool {
        !NO_LOGIN.contains(&self.shell.as_str()) && !self.shell.ends_with("/nologin")
    }

    pub fn description(&self) -> String {
        if let Some(txt) = user_builtin_text(&self.name) {
            return txt.to_string();
        }
        if self.kind == "user" {
            return if self.admin {
                "Administrator".to_string()
            } else {
                "Standard user".to_string()
            };
        }
        let what = if !self.full.is_empty() {
            self.full.as_str()
        } else {
            self.name.as_str()
        };
        format!("System account for {what}")
    }

    pub fn display_description(&self) -> String {
        if let Some(txt) = user_builtin_text(&self.name) {
            return i18n::tr_dyn(txt).into_owned();
        }
        if self.kind == "user" {
            return if self.admin {
                i18n::tr("Administrator").to_owned()
            } else {
                i18n::tr("Standard user").to_owned()
            };
        }
        let what = if !self.full.is_empty() {
            self.full.as_str()
        } else {
            self.name.as_str()
        };
        if i18n::current_locale() == "en" {
            format!("System account for {what}")
        } else {
            format!("{}: {what}", i18n::t(MsgKey::System))
        }
    }

    #[allow(dead_code)]
    pub fn as_json(&self) -> Value {
        let mut sorted_groups = self.groups.clone();
        sorted_groups.sort();
        json!({
            "name": self.name,
            "full_name": self.full,
            "description": self.description(),
            "uid": self.uid,
            "gid": self.gid,
            "primary_group": self.primary,
            "home": self.home,
            "shell": self.shell,
            "kind": self.kind,
            "administrator": self.admin,
            "can_sign_in": self.can_sign_in(),
            "member_of": sorted_groups,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Group {
    pub name: String,
    pub gid: u32,
    pub members: Vec<String>,
    pub primary_of: Vec<String>,
}

impl Group {
    pub fn description(&self) -> &'static str {
        group_description(&self.name)
    }

    pub fn display_description(&self) -> String {
        let raw = group_description(&self.name);
        if raw.is_empty() {
            String::new()
        } else {
            i18n::tr_dyn(raw).into_owned()
        }
    }

    pub fn all_members(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for m in &self.members {
            set.insert(m.clone());
        }
        for p in &self.primary_of {
            set.insert(p.clone());
        }
        set.into_iter().collect()
    }

    #[allow(dead_code)]
    pub fn as_json(&self) -> Value {
        json!({
            "name": self.name,
            "gid": self.gid,
            "description": self.description(),
            "members": self.all_members(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct UsersSnapshot {
    pub accounts: Vec<Account>,
    pub groups: Vec<Group>,
}

fn read_fixture() -> Option<Value> {
    let path = snapins::env_var("USERS_FIXTURE")?;
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn read_login_defs(fx: Option<&Value>) -> (u32, u32) {
    let mut lo = 1000u32;
    let mut hi = 60000u32;
    if let Some(obj) = fx
        .and_then(|v| v.get("login_defs"))
        .and_then(|v| v.as_object())
    {
        if let Some(v) = obj.get("UID_MIN").and_then(|v| v.as_u64()) {
            lo = v as u32;
        }
        if let Some(v) = obj.get("UID_MAX").and_then(|v| v.as_u64()) {
            hi = v as u32;
        }
        return (lo, hi);
    }
    if let Ok(text) = fs::read_to_string("/etc/login.defs") {
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(k) = parts.next() else { continue };
            let Some(v) = parts.next() else { continue };
            if k == "UID_MIN" {
                if let Ok(n) = v.parse::<u32>() {
                    lo = n;
                }
            } else if k == "UID_MAX" {
                if let Ok(n) = v.parse::<u32>() {
                    hi = n;
                }
            }
        }
    }
    (lo, hi)
}

fn parse_passwd_lines(lines: &[String]) -> Vec<Account> {
    let mut out = Vec::new();
    for line in lines {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 7 {
            if let (Ok(uid), Ok(gid)) = (f[2].parse::<u32>(), f[3].parse::<u32>()) {
                out.push(Account::new(
                    f[0].to_string(),
                    uid,
                    gid,
                    f[4],
                    f[5].to_string(),
                    f[6].to_string(),
                ));
            }
        }
    }
    out
}

fn parse_group_lines(lines: &[String]) -> Vec<Group> {
    let mut out = Vec::new();
    for line in lines {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 4 {
            if let Ok(gid) = f[2].parse::<u32>() {
                let members: Vec<String> = f[3]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                out.push(Group {
                    name: f[0].to_string(),
                    gid,
                    members,
                    primary_of: Vec::new(),
                });
            }
        }
    }
    out
}

fn read_nss_passwd() -> Vec<Account> {
    let mut out = Vec::new();
    // SAFETY: Standard POSIX NSS enumeration; protected to read-only strings copied immediately.
    unsafe {
        libc::setpwent();
        loop {
            let ptr = libc::getpwent();
            if ptr.is_null() {
                break;
            }
            let pw = &*ptr;
            let name = if pw.pw_name.is_null() {
                String::new()
            } else {
                CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned()
            };
            let gecos = if pw.pw_gecos.is_null() {
                String::new()
            } else {
                CStr::from_ptr(pw.pw_gecos).to_string_lossy().into_owned()
            };
            let dir = if pw.pw_dir.is_null() {
                String::new()
            } else {
                CStr::from_ptr(pw.pw_dir).to_string_lossy().into_owned()
            };
            let shell = if pw.pw_shell.is_null() {
                String::new()
            } else {
                CStr::from_ptr(pw.pw_shell).to_string_lossy().into_owned()
            };
            out.push(Account::new(name, pw.pw_uid, pw.pw_gid, &gecos, dir, shell));
        }
        libc::endpwent();
    }
    if out.is_empty() {
        if let Ok(text) = fs::read_to_string("/etc/passwd") {
            let lines: Vec<String> = text.lines().map(str::to_string).collect();
            return parse_passwd_lines(&lines);
        }
    }
    out
}

fn read_nss_group() -> Vec<Group> {
    let mut out = Vec::new();
    // SAFETY: Standard POSIX NSS enumeration; strings copied immediately before next call.
    unsafe {
        libc::setgrent();
        loop {
            let ptr = libc::getgrent();
            if ptr.is_null() {
                break;
            }
            let gr = &*ptr;
            let name = if gr.gr_name.is_null() {
                String::new()
            } else {
                CStr::from_ptr(gr.gr_name).to_string_lossy().into_owned()
            };
            let mut members = Vec::new();
            if !gr.gr_mem.is_null() {
                let mut cur = gr.gr_mem;
                while !(*cur).is_null() {
                    members.push(CStr::from_ptr(*cur).to_string_lossy().into_owned());
                    cur = cur.add(1);
                }
            }
            out.push(Group {
                name,
                gid: gr.gr_gid,
                members,
                primary_of: Vec::new(),
            });
        }
        libc::endgrent();
    }
    if out.is_empty() {
        if let Ok(text) = fs::read_to_string("/etc/group") {
            let lines: Vec<String> = text.lines().map(str::to_string).collect();
            return parse_group_lines(&lines);
        }
    }
    out
}

impl UsersSnapshot {
    pub fn load() -> Self {
        let fx = read_fixture();
        let (lo, hi) = read_login_defs(fx.as_ref());
        let mut accounts = match fx.as_ref() {
            Some(v) => {
                let lines: Vec<String> = v
                    .get("passwd")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                parse_passwd_lines(&lines)
            }
            None => read_nss_passwd(),
        };
        let mut groups = match fx.as_ref() {
            Some(v) => {
                let lines: Vec<String> = v
                    .get("group")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                parse_group_lines(&lines)
            }
            None => read_nss_group(),
        };

        let mut gid_to_idx: HashMap<u32, usize> = HashMap::new();
        for (idx, g) in groups.iter().enumerate() {
            gid_to_idx.entry(g.gid).or_insert(idx);
        }

        for a in &mut accounts {
            a.kind = if (lo..=hi).contains(&a.uid) {
                "user".to_string()
            } else if a.uid == 0 {
                "superuser".to_string()
            } else {
                "system".to_string()
            };
            if let Some(&gidx) = gid_to_idx.get(&a.gid) {
                a.primary = groups[gidx].name.clone();
                groups[gidx].primary_of.push(a.name.clone());
            }
        }

        let mut user_groups: HashMap<String, BTreeSet<String>> = HashMap::new();
        for g in &groups {
            for m in g.all_members() {
                user_groups.entry(m).or_default().insert(g.name.clone());
            }
        }
        for a in &mut accounts {
            if let Some(gs) = user_groups.get(&a.name) {
                a.groups = gs.iter().cloned().collect();
            }
            a.admin = a.uid == 0
                || a.groups
                    .iter()
                    .any(|g| g == "sudo" || g == "admin" || g == "wheel");
        }

        accounts.sort_by(|a, b| {
            let ka = a.kind != "user";
            let kb = b.kind != "user";
            ka.cmp(&kb)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        groups.sort_by_key(|a| a.name.to_ascii_lowercase());

        Self { accounts, groups }
    }

    pub fn account(&self, name: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.name == name)
    }

    pub fn group(&self, name: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.name == name)
    }

    pub fn people_count(&self) -> usize {
        self.accounts.iter().filter(|a| a.kind == "user").count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_malformed_passwd_and_group_lines_are_skipped() {
        let acc = parse_passwd_lines(&lines(&[
            "",
            ":::::::",
            "short:x:1",
            "neg:x:-1:5:,,,:/h:/bin/sh",
            "huge:x:99999999999:5::/h:/bin/sh",
            "ok:x:1000:1000:Ok User,,,:/h/ok:/bin/sh",
            "extra:x:1001:1001::/h:/bin/sh:trailing:fields",
            "\u{fffd}\u{0}:x:1002:1002::/:/bin/false",
        ]));
        let names: Vec<&str> = acc.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["ok", "extra", "\u{fffd}\u{0}"]);

        let grp = parse_group_lines(&lines(&["", "g", "g:x:abc:", "wheel:x:10:,,a,,b,", "big:x:1:" ]));
        assert_eq!(grp.len(), 2);
        assert_eq!(grp[0].members, ["a", "b"]);
        assert!(grp[1].members.is_empty());
    }
}
