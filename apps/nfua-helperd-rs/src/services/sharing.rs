//! `io.github.nfuaos.Sharing1`: the sharing switches that need root: the file server (`smbd`), being
//! found on the network (`wsdd-server`), password protected sharing, and the caller's own network
//! password.
//!
//! The server settings written here always limit access to private networks (`hosts allow`), and
//! file sharing is only switched on while those settings are in place and read by the server.
//!
//! While file sharing is on, the server is also announced on the local network through the mDNS
//! daemon (`/etc/avahi/services/smb.service`, `_smb._tcp` on port 445), so other computers list it
//! under Network without any setup; the file goes away again when file sharing is turned off.

use super::{accounts, args, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::runner::{Io, Output, Runner, Tool};
use crate::{read_optional, store, Config};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use zbus::message::Body;

const READ: &str = "io.github.nfuaos.sharing.read";
const SESSIONS: &str = "io.github.nfuaos.sharing.sessions";
const CHANGE: &str = "io.github.nfuaos.sharing.change";
const SECURITY: &str = "io.github.nfuaos.sharing.security";
const PASSWORD: &str = "io.github.nfuaos.sharing.password";

/// Interface version the clients read.
const SERVICE_VERSION: &str = "1.1";

type Sig = &'static [(&'static str, &'static str)];
const ON: Sig = &[("on", "b")];
const JSON: Sig = &[("json", "s")];

const METHODS: &[Method] = &[
    method("GetState", &[], JSON),
    method("GetSessions", &[], JSON),
    method("SetFileSharing", ON, &[]),
    method("SetDiscovery", ON, &[]),
    method("SetPasswordProtected", ON, &[]),
    method("SetPassword", &[("password", "s")], &[]),
];

pub static INFO: Info = Info {
    key: "sharing",
    iface: "io.github.nfuaos.Sharing1",
    path: "/io/github/nfuaos/Sharing1",
    state_dir: "nfua-sharing",
    methods: METHODS,
    signals: super::CHANGED,
    properties: &[],
};

const SMB_CONF: &str = "/etc/samba/smb.conf";
const INCLUDE: &str = "/etc/samba/nfua-sharing.conf";
const PACKAGED_DIR: &str = "/usr/libexec/nfua/";
/// The line above the include line (the package's removal script looks for exactly these two).
const MARK: &str = "# nfua-sharing: Advanced sharing settings (added by the sharing service of its package; \
                    removing the package removes these two lines)";
const BACKUP: &str = "smb.conf.before-nfua-sharing";
const SMBD: &str = "smbd.service";
/// The mDNS daemon's folder of static services; it only exists when the daemon is installed.
const AVAHI_DIR: &str = "/etc/avahi/services";
const AVAHI_SMB: &str = "/etc/avahi/services/smb.service";
/// First line of the announcement body: a file without it is somebody else's and is never touched.
const AVAHI_MARK: &str = "<!-- nfua-sharing: announces this computer's file sharing (_smb._tcp); \
                          removed again when file sharing is turned off -->";
const WSDD: &str = "wsdd-server.service";

const SYSTEM_DENY: &[&str] =
    &["/etc", "/root", "/boot", "/usr", "/var", "/proc", "/sys", "/dev", "/run/user"];
const HOME_DENY: &[&str] = &[".ssh", ".config", ".local", ".gnupg"];
/// This computer and every private range, nothing else. (In two pieces: the source check for home
/// network addresses would take the whole range for one machine.)
const HOSTS_ALLOW: &str = concat!("127. 10. 172.16.0.0/12 192", ".168. ::1 fe80::/10 fc00::/7");

/// The mDNS announcement of the file server: the host name (`%h`), SMB over TCP on port 445.
fn avahi_smb_text() -> String {
    format!(
        "<?xml version=\"1.0\" standalone='no'?>\n\
         <!DOCTYPE service-group SYSTEM \"avahi-service.dtd\">\n\
         {AVAHI_MARK}\n\
         <service-group>\n\
         \x20 <name replace-wildcards=\"yes\">%h</name>\n\
         \x20 <service>\n\
         \x20   <type>_smb._tcp</type>\n\
         \x20   <port>445</port>\n\
         \x20 </service>\n\
         </service-group>\n"
    )
}

/// The server settings, always written as a whole.
fn include_text(protected: bool, homes: &[String]) -> String {
    let mut deny: Vec<String> = SYSTEM_DENY.iter().map(|s| s.to_string()).collect();
    deny.extend(homes.iter().flat_map(|h| HOME_DENY.iter().map(move |n| format!("{h}/{n}"))));
    let restrict_anon = if protected { "restrict anonymous = 2\n" } else { "" };
    format!(
        "# nfua-sharing: Advanced sharing settings (Control Panel > Network and Sharing Center).\n\
         # Written as a whole by nfua-sharing (its install.py and root service); use the app to\n\
         # change it. Read by /etc/samba/smb.conf through one include line at the end of [global].\n\
         usershare max shares = 100\n\
         usershare allow guests = {}\n\
         map to guest = {}\n\
         usershare prefix deny list = {}\n\
         unix password sync = no\n\
         hosts allow = {HOSTS_ALLOW}\n\
         load printers = no\n\
         printing = bsd\n\
         printcap name = /dev/null\n\
         disable spoolss = yes\n\
         server signing = mandatory\n\
         server smb encrypt = desired\n\
         smb ports = 445\n\
         disable netbios = yes\n\
         wide links = no\n\
         {restrict_anon}",
        if protected { "no" } else { "yes" },
        if protected { "never" } else { "bad user" },
        deny.join(" "),
    )
}

/// `key = value` lines, keys in lower case with single spaces.
fn settings(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with(['#', ';']))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (k.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" "), v.trim().to_string())
        })
        .collect()
}

fn section(line: &str) -> Option<String> {
    Some(line.trim().strip_prefix('[')?.split_once(']')?.0.trim().to_lowercase())
}

/// True when `[global]` of the server's settings reads `line`.
fn has_include(text: &str, line: &str) -> bool {
    let mut global = false;
    text.lines().any(|l| {
        if let Some(s) = section(l) {
            global = s == "global";
        }
        global && l.trim() == line.trim()
    })
}

/// `text` with the mark and the include line after the last setting of `[global]`, before the
/// comments that head the next section.
fn with_include(text: &str, line: &str) -> String {
    if has_include(text, line) {
        return text.to_string();
    }
    let mut lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|l| section(l).as_deref() == Some("global"));
    let Some(start) = start else {
        lines.extend(["[global]", MARK, line]);
        return lines.join("\n") + "\n";
    };
    let next = lines.iter().skip(start + 1).position(|l| section(l).is_some()).map(|n| start + 1 + n);
    let mut at = next.unwrap_or(lines.len());
    while next.is_some() && at > start + 1 {
        let l = lines[at - 1].trim();
        if !l.is_empty() && !l.starts_with(['#', ';']) {
            break;
        }
        at -= 1;
    }
    lines.splice(at..at, [MARK, line]);
    lines.join("\n") + "\n"
}

fn check_password(p: &str) -> Result<()> {
    let len = p.chars().count();
    let why = if p.is_empty() {
        "The password is empty"
    } else if len < 8 {
        "The password must be at least 8 characters"
    } else if len > 127 {
        "The password is longer than 127 characters"
    } else if p.contains(['\n', '\r', '\0']) {
        "The password has a line break or a NUL in it"
    } else {
        return Ok(());
    };
    Err(HelperError::invalid(why))
}

#[derive(Debug, Clone, Copy, Default)]
struct Unit {
    installed: bool,
    active: bool,
    enabled: bool,
}

impl Unit {
    fn json(self) -> Value {
        json!({"installed": self.installed, "active": self.active, "enabled": self.enabled})
    }
}

pub struct Sharing {
    cfg: Config,
    runner: Arc<dyn Runner>,
    /// The package's copy sets the server up itself at the first change; a copy installed by hand
    /// leaves that to its installer.
    packaged: bool,
}

impl Sharing {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        let packaged = std::env::current_exe().is_ok_and(|p| p.starts_with(PACKAGED_DIR));
        Self { cfg, runner, packaged }
    }

    fn run(&self, tool: Tool, args: &[&str]) -> Result<Output> {
        self.runner.run(tool, args).map_err(HelperError::failed)
    }

    fn has(&self, tool: Tool) -> bool {
        self.cfg.path(tool.path()).exists()
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        read_optional(&self.cfg.path(path)).map_err(|e| HelperError::failed(format!("{path}: {e}")))
    }

    fn write(&self, path: &str, text: &str) -> Result<()> {
        store::write_atomic(&self.cfg.path(path), text.as_bytes(), 0o644)
            .map_err(|e| HelperError::failed(format!("{path} was not written: {e}")))
    }

    /// (file server, network discovery)
    fn units(&self) -> Result<(Unit, Unit)> {
        let out = self.run(
            Tool::Systemctl,
            &["show", "--no-pager", "-p", "Id,LoadState,ActiveState,UnitFileState", SMBD, WSDD],
        )?;
        let find = |unit: &str| {
            let block = out.stdout.split("\n\n").find(|b| b.lines().any(|l| l.strip_prefix("Id=") == Some(unit)));
            let get = |k: &str| {
                block.into_iter().flat_map(str::lines).find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).unwrap_or("")
            };
            Unit {
                installed: get("LoadState") == "loaded",
                active: get("ActiveState") == "active",
                enabled: matches!(get("UnitFileState"), "enabled" | "enabled-runtime"),
            }
        };
        Ok((find(SMBD), find(WSDD)))
    }

    /// Home folders of the people who can sign in.
    fn login_homes(&self) -> Result<Vec<String>> {
        let mut v: Vec<String> = accounts::users(&self.cfg)?
            .into_values()
            .filter(|u| {
                (1000..60000).contains(&u.uid)
                    && !u.shell.ends_with("nologin")
                    && !u.shell.ends_with("false")
                    && u.home.starts_with('/')
                    && !u.home.contains(' ')
            })
            .map(|u| u.home.trim_end_matches('/').to_string())
            .collect();
        v.sort();
        v.dedup();
        Ok(v)
    }

    fn user_of(&self, uid: u32) -> Result<String> {
        accounts::users(&self.cfg)?
            .into_iter()
            .find(|(_, u)| u.uid == uid)
            .map(|(n, _)| n)
            .ok_or_else(|| HelperError::failed("the calling account is not in /etc/passwd"))
    }

    fn state(&self, uid: u32) -> Result<Value> {
        let user = self.user_of(uid)?;
        let include = self.read(INCLUDE)?.map(|t| settings(&t));
        let (smbd, wsdd) = self.units()?;
        let (avahi, advertised) = self.avahi_state()?;
        let has_password = if self.has(Tool::PdbEdit) {
            Some(self.run(Tool::PdbEdit, &["-d", "0", "-L", "-u", &user])?.ok)
        } else {
            None
        };
        Ok(json!({
            "service": SERVICE_VERSION,
            "user": user,
            "has_password": has_password,
            "units": {"smbd": smbd.json(), "wsdd": wsdd.json()},
            "mdns": {"installed": avahi, "advertised": advertised},
            "password_protected":
                include.as_ref().map(|i| i.get("usershare allow guests").map(String::as_str) == Some("no")),
            "include": include,
        }))
    }

    /// Who is connected. Root is only needed because the server's state files are root's.
    fn sessions(&self) -> Result<Value> {
        let out = self.run(Tool::SmbStatus, &["--json"])?;
        if !out.ok {
            return Err(HelperError::failed(format!("smbstatus: {}", out.why())));
        }
        let mut v: Value = serde_json::from_str(&out.stdout)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| HelperError::failed("smbstatus gave no JSON"))?;
        for k in ["sessions", "tcons", "open_files"] {
            if v.get(k).is_none() {
                v[k] = json!({});
            }
        }
        Ok(v)
    }

    fn include_line(&self) -> String {
        format!("   include = {INCLUDE}")
    }

    /// `None` = the server accepts its settings (or there is no tool to ask).
    fn refused(&self) -> Option<String> {
        if !self.has(Tool::TestParm) {
            return None;
        }
        let conf = self.cfg.path(SMB_CONF);
        match self.runner.run(Tool::TestParm, &["-s", "--suppress-prompt", &conf.to_string_lossy()]) {
            Ok(o) if o.ok => None,
            Ok(o) => Some(o.why()),
            Err(e) => Some(e),
        }
    }

    fn reload(&self) -> Result<()> {
        if self.units()?.0.active && self.has(Tool::SmbControl) {
            let out = self.run(Tool::SmbControl, &["smbd", "reload-config"])?;
            if !out.ok {
                return Err(HelperError::failed(format!("smbcontrol smbd reload-config: {}", out.why())));
            }
        }
        Ok(())
    }

    /// Ensure the original `smb.conf` backup (and its state directory) is private (`0o700` dir / `0o600` file).
    fn tighten_backup(&self, dir: &std::path::Path, keep: &std::path::Path) -> std::io::Result<()> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        store::ensure_private_dir(dir)?;
        if let Ok(m) = std::fs::symlink_metadata(keep) {
            if m.file_type().is_file() {
                let f = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(keep)?;
                let fm = f.metadata()?;
                // SAFETY: `geteuid` has no preconditions.
                if unsafe { libc::geteuid() } == 0 && (fm.uid() != 0 || fm.gid() != 0) {
                    std::os::unix::fs::fchown(&f, Some(0), Some(0))?;
                }
                if fm.permissions().mode() & 0o7777 != 0o600 {
                    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                }
            }
        }
        Ok(())
    }

    /// The package's one-time setup: our settings file, and the line that makes the server read it.
    fn packaged_setup(&self) -> Result<()> {
        if !self.packaged {
            return Ok(());
        }
        let text = self.read(SMB_CONF)?.ok_or_else(|| {
            HelperError::failed(format!("the file server's settings {SMB_CONF} are missing"))
        })?;
        let new = with_include(&text, &self.include_line());
        let mut changes = Vec::new();
        if self.read(INCLUDE)?.is_none() {
            let ours = include_text(true, &self.login_homes()?);
            changes.push(store::Change::write(self.cfg.path(INCLUDE), ours));
        }
        let dir = self.cfg.state_dir(INFO.state_dir);
        let keep = dir.join(BACKUP);
        if std::fs::symlink_metadata(&keep).is_ok() {
            self.tighten_backup(&dir, &keep)
                .map_err(|e| HelperError::failed(format!("the backup permissions could not be secured: {e}")))?;
        }
        if new != text {
            if !keep.exists() {
                store::ensure_private_dir(&dir)
                    .and_then(|()| store::write_atomic(&keep, text.as_bytes(), 0o600))
                    .map_err(|e| HelperError::failed(format!("the backup could not be made: {e}")))?;
            }
            changes.push(store::Change::write(self.cfg.path(SMB_CONF), new));
        }
        if changes.is_empty() {
            return Ok(());
        }
        let applied = store::apply(&changes)?;
        if let Some(why) = self.refused() {
            return Err(store::undo(&applied, format!("the file server refused the sharing settings: {why}")));
        }
        if let Err(e) = self.reload() {
            let err = store::undo(&applied, format!("the file server could not reload its settings: {}", e.message));
            let _ = self.reload();
            return Err(err);
        }
        Ok(())
    }

    /// File sharing is only switched on behind the private-network limit and hardened Samba defaults.
    fn check_private(&self) -> Result<()> {
        let refuse = |why: &str| {
            Err(HelperError::failed(format!(
                "{why}, so file sharing was not turned on. Set password protected sharing once to write the settings again."
            )))
        };
        let Some(ours) = self.read(INCLUDE)? else {
            return refuse("the sharing settings file is missing");
        };
        let s = settings(&ours);
        if s.get("hosts allow").map(String::as_str) != Some(HOSTS_ALLOW) {
            return refuse("the sharing settings do not limit access to private networks");
        }
        let has_eq = |k: &str, want: &str| s.get(k).is_some_and(|v| v.eq_ignore_ascii_case(want));
        if !has_eq("server signing", "mandatory")
            || !has_eq("server smb encrypt", "desired")
            || s.get("smb ports").map(String::as_str) != Some("445")
            || !has_eq("disable netbios", "yes")
            || !has_eq("wide links", "no")
            || (has_eq("usershare allow guests", "no") && s.get("restrict anonymous").map(String::as_str) != Some("2"))
        {
            return refuse("the sharing settings are missing required SMB security restrictions");
        }
        if !has_include(&self.read(SMB_CONF)?.unwrap_or_default(), &self.include_line()) {
            return refuse("the file server does not read the sharing settings");
        }
        Ok(())
    }

    fn switch(&self, unit: &str, on: bool) -> Result<()> {
        let pick = |u: (Unit, Unit)| if unit == SMBD { u.0 } else { u.1 };
        if !pick(self.units()?).installed {
            return Err(HelperError::failed(format!("{unit} isn't installed")));
        }
        let verb = if on { "enable" } else { "disable" };
        let out = self.run(Tool::Systemctl, &[verb, "--now", unit])?;
        if !out.ok {
            return Err(HelperError::failed(format!("systemctl {verb} {unit}: {}", out.why())));
        }
        if pick(self.units()?).active != on {
            let is = if on { "stopped" } else { "running" };
            return Err(HelperError::failed(format!("{unit} is {is} after the change")));
        }
        Ok(())
    }

    /// `(daemon installed, our announcement in place)`.
    fn avahi_state(&self) -> Result<(bool, bool)> {
        let installed = std::fs::symlink_metadata(self.cfg.path(AVAHI_DIR)).is_ok_and(|m| m.is_dir());
        let is_sym = std::fs::symlink_metadata(self.cfg.path(AVAHI_SMB))
            .is_ok_and(|m| !m.file_type().is_file());
        let ours = !is_sym && self.read(AVAHI_SMB)?.is_some_and(|t| t.contains(AVAHI_MARK));
        Ok((installed, ours))
    }

    /// Announce the file server on the local network while it runs, and stop when it stops. The
    /// mDNS daemon watches its folder, so nothing needs a restart. A file of the same name that
    /// somebody else wrote stays as it is; without the daemon there is nothing to do.
    fn advertise(&self, on: bool) -> Result<()> {
        let (installed, ours) = self.avahi_state()?;
        if on {
            if !installed {
                return Ok(());
            }
            if std::fs::symlink_metadata(self.cfg.path(AVAHI_SMB))
                .is_ok_and(|m| !m.file_type().is_file())
            {
                return Ok(());
            }
            if self.read(AVAHI_SMB)?.is_some_and(|t| !t.contains(AVAHI_MARK)) {
                return Ok(());
            }
            return self.write(AVAHI_SMB, &avahi_smb_text());
        }
        if !ours {
            return Ok(());
        }
        std::fs::remove_file(self.cfg.path(AVAHI_SMB))
            .map_err(|e| HelperError::failed(format!("{AVAHI_SMB} was not removed: {e}")))
    }

    fn set_protected(&self, on: bool) -> Result<()> {
        self.packaged_setup()?;
        let old = self.read(INCLUDE)?.ok_or_else(|| {
            HelperError::failed("the sharing app's server settings file is missing; run its install.py once")
        })?;
        self.write(INCLUDE, &include_text(on, &self.login_homes()?))?;
        if let Some(why) = self.refused() {
            let mut e = HelperError::failed(format!("the file server refused the settings: {why}"));
            if let Err(back) = self.write(INCLUDE, &old) {
                e.message.push_str(&format!(" The old settings could not be put back: {}", back.message));
            }
            return Err(e);
        }
        if let Err(e) = self.reload() {
            let mut err = HelperError::failed(format!("the file server could not reload its settings: {}", e.message));
            match self.write(INCLUDE, &old) {
                Ok(()) => {
                    let _ = self.reload();
                }
                Err(back) => {
                    err.message.push_str(&format!(" The old settings could not be put back: {}", back.message));
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Only ever the caller's own account; the password travels on standard input.
    fn set_password(&self, uid: u32, password: &str) -> Result<()> {
        if uid == 0 {
            return Err(HelperError::invalid("Root gets no network password here"));
        }
        let user = self.user_of(uid)?;
        let typed = format!("{password}\n{password}\n");
        let io = Io { stdin: Some(&typed), ..Io::default() };
        let out = self.runner.run_io(Tool::SmbPasswd, &["-s", "-a", &user], io).map_err(HelperError::failed)?;
        if out.ok { Ok(()) } else { Err(HelperError::failed(format!("smbpasswd: {}", out.why()))) }
    }
}

impl Service for Sharing {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        let switch = |action_for: fn(bool) -> &'static str, run: fn(&Sharing, bool) -> Result<()>| -> Result<Prepared> {
            let (on,): (bool,) = args(body)?;
            let me = self.clone();
            Ok(Prepared::new(Access::Change(action_for(on)), json!({"on": on}), move |_| {
                run(&me, on).map(|()| Reply::Empty)
            }))
        };
        match method {
            "GetState" => Ok(Prepared::new(Access::Read(READ), json!({}), move |c| {
                self.state(c.uid).map(|v| Reply::Text(v.to_string()))
            })),
            "GetSessions" => Ok(Prepared::new(Access::ReadAsk(SESSIONS), json!({}), move |_| {
                self.sessions().map(|v| Reply::Text(v.to_string()))
            })),
            "SetFileSharing" => switch(
                |on| if on { SECURITY } else { CHANGE },
                |s, on| {
                    s.packaged_setup()?;
                    if on {
                        s.check_private()?;
                    }
                    s.switch(SMBD, on)?;
                    s.advertise(on).map_err(|mut e| {
                        let state = if on { "on" } else { "off" };
                        e.message = format!("File sharing is {state}, but the network announcement was not updated: {}", e.message);
                        e
                    })
                },
            ),
            "SetDiscovery" => switch(
                |_| CHANGE,
                |s, on| {
                    s.packaged_setup()?;
                    if on {
                        s.check_private()?;
                    }
                    s.switch(WSDD, on)
                },
            ),
            "SetPasswordProtected" => switch(
                |on| if !on { SECURITY } else { CHANGE },
                Sharing::set_protected,
            ),
            "SetPassword" => {
                let (password,): (String,) = args(body)?;
                check_password(&password)?;
                // Nothing of the password goes into the log, not even its length.
                Ok(Prepared::new(Access::Change(PASSWORD), json!({}), move |c| {
                    self.set_password(c.uid, &password).map(|()| Reply::Empty)
                }))
            }
            _ => Err(not_supported(method)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::Verdict;
    use crate::testing::{fail, ok, snapshot, temp_root, Bench, ClosedGate, MockRunner, OpenGate, TempRoot};
    use std::sync::Mutex;

    const CONF: &str = "# top\n[global]\n   workgroup = HOME\n\n# ---- shares ----\n[homes]\n   comment = x\n";

    fn root(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write(
            "/etc/passwd",
            "root:x:0:0::/root:/bin/sh\nalice:x:1000:1000::/home/alice:/bin/sh\nsvc:x:1500:1::/srv:/usr/sbin/nologin\n",
        );
        r.write(SMB_CONF, CONF);
        for t in [Tool::TestParm, Tool::SmbControl, Tool::PdbEdit] {
            r.write(t.path(), "");
        }
        r
    }

    /// systemctl with a memory.
    fn system(testparm: bool) -> Arc<MockRunner> {
        let on = Mutex::new((false, false));
        MockRunner::new(move |t, a| match (t, a[0]) {
            (Tool::Systemctl, "show") => {
                let on = on.lock().unwrap();
                let s = |b| if b { "active" } else { "inactive" };
                ok(&format!(
                    "Id={SMBD}\nLoadState=loaded\nActiveState={}\nUnitFileState=enabled\n\n\
                     Id={WSDD}\nLoadState=loaded\nActiveState={}\nUnitFileState=disabled\n",
                    s(on.0), s(on.1)
                ))
            }
            (Tool::Systemctl, verb) => {
                let mut on = on.lock().unwrap();
                *(if a[2] == SMBD { &mut on.0 } else { &mut on.1 }) = verb == "enable";
                ok("")
            }
            (Tool::TestParm, _) if !testparm => fail("Unknown parameter"),
            _ => ok(""),
        })
    }

    fn bench(r: &TempRoot, run: Arc<MockRunner>, packaged: bool) -> Bench {
        Bench::new(&r.config(), Arc::new(Sharing { cfg: r.config(), runner: run, packaged }))
    }

    #[test]
    fn the_include_line_goes_to_the_end_of_global() {
        let line = format!("   include = {INCLUDE}");
        let new = with_include(CONF, &line);
        assert_eq!(
            new,
            format!("# top\n[global]\n   workgroup = HOME\n{MARK}\n{line}\n\n# ---- shares ----\n[homes]\n   comment = x\n")
        );
        assert_eq!(with_include(&new, &line), new);
        assert_eq!(with_include("", &line), format!("[global]\n{MARK}\n{line}\n"));
        assert!(with_include("[global]\na = b", &line).ends_with(&format!("a = b\n{MARK}\n{line}\n")));
        // The line in another section does not count.
        let other = format!("[global]\n[homes]\n{line}\n");
        assert!(with_include(&other, &line).starts_with(&format!("[global]\n{MARK}\n{line}\n")));
    }

    #[test]
    fn the_first_change_of_the_package_sets_the_server_up() {
        let r = root("sh-setup");
        let run = system(true);
        let b = bench(&r, run.clone(), true);
        b.call("SetFileSharing", &(true,)).unwrap();
        let ours = r.read(INCLUDE);
        assert!(ours.contains("usershare allow guests = no\nmap to guest = never\n"), "{ours}");
        assert!(ours.contains(&format!("hosts allow = {HOSTS_ALLOW}\n")));
        assert!(ours.contains("/home/alice/.ssh") && !ours.contains("/srv/"));
        assert!(r.read(SMB_CONF).contains(&format!("{MARK}\n   include = {INCLUDE}\n")));
        assert_eq!(r.read(&format!("/var/lib/nfua-sharing/{BACKUP}")), CONF);
        assert!(run.lines().contains(&format!("Systemctl enable --now {SMBD}")));
        let v = b.json("GetState", &());
        assert_eq!((&v["user"], &v["password_protected"]), (&json!("alice"), &json!(true)));
        assert_eq!(v["units"]["smbd"], json!({"installed": true, "active": true, "enabled": true}));
        assert_eq!(v["units"]["wsdd"]["active"], false);
        assert_eq!(v["include"]["hosts allow"], HOSTS_ALLOW);
        b.call("SetDiscovery", &(true,)).unwrap();
        b.call("SetFileSharing", &(false,)).unwrap();
        assert_eq!(b.json("GetState", &())["units"]["smbd"]["active"], false);
    }

    #[test]
    fn file_sharing_is_announced_on_the_local_network_while_it_is_on() {
        let r = root("sh-mdns");
        r.write(&format!("{AVAHI_DIR}/other.service"), "<service-group/>\n");
        let b = bench(&r, system(true), true);
        assert_eq!(b.json("GetState", &())["mdns"], json!({"installed": true, "advertised": false}));
        b.call("SetFileSharing", &(true,)).unwrap();
        let t = r.read(AVAHI_SMB);
        assert!(t.starts_with("<?xml version=\"1.0\" standalone='no'?>\n<!DOCTYPE service-group SYSTEM \"avahi-service.dtd\">\n"), "{t}");
        assert!(t.contains(AVAHI_MARK));
        assert!(t.contains("  <name replace-wildcards=\"yes\">%h</name>\n"), "{t}");
        assert!(t.contains("    <type>_smb._tcp</type>\n    <port>445</port>\n"), "{t}");
        assert!(t.trim_end().ends_with("</service-group>"));
        assert_eq!(b.json("GetState", &())["mdns"], json!({"installed": true, "advertised": true}));
        // On again: same file, no error.
        b.call("SetFileSharing", &(true,)).unwrap();
        assert_eq!(r.read(AVAHI_SMB), t);
        b.call("SetFileSharing", &(false,)).unwrap();
        assert!(!r.path(AVAHI_SMB).exists());
        assert_eq!(r.read(&format!("{AVAHI_DIR}/other.service")), "<service-group/>\n");
        assert_eq!(b.json("GetState", &())["mdns"], json!({"installed": true, "advertised": false}));
        // Off twice is fine too.
        b.call("SetFileSharing", &(false,)).unwrap();
    }

    #[test]
    fn the_announcement_needs_the_mdns_daemon_and_never_takes_over_a_foreign_file() {
        let r = root("sh-mdns-none");
        let b = bench(&r, system(true), true);
        b.call("SetFileSharing", &(true,)).unwrap();
        assert!(!r.path(AVAHI_DIR).exists(), "no daemon: no folder made for it");
        assert_eq!(b.json("GetState", &())["mdns"], json!({"installed": false, "advertised": false}));
        b.call("SetFileSharing", &(false,)).unwrap();

        let r = root("sh-mdns-foreign");
        let mine = "<service-group><name>by hand</name></service-group>\n";
        r.write(AVAHI_SMB, mine);
        let b = bench(&r, system(true), true);
        b.call("SetFileSharing", &(true,)).unwrap();
        assert_eq!(r.read(AVAHI_SMB), mine);
        b.call("SetFileSharing", &(false,)).unwrap();
        assert_eq!(r.read(AVAHI_SMB), mine);
        assert_eq!(b.json("GetState", &())["mdns"]["advertised"], false);
    }

    #[test]
    fn no_announcement_when_sharing_is_refused() {
        let r = root("sh-mdns-refused");
        r.write(&format!("{AVAHI_DIR}/.keep"), "");
        // Not packaged and no settings file: the private-network check refuses.
        let b = bench(&r, system(true), false);
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");
        assert!(!r.path(AVAHI_SMB).exists());
    }

    #[test]
    fn sharing_stays_off_without_the_private_network_limit() {
        let r = root("sh-private");
        let run = system(true);
        let b = bench(&r, run.clone(), false);
        // No settings file; one that lets everybody in; one that the server never reads.
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");
        let good = include_text(true, &[]);
        r.write(INCLUDE, &good.replace(HOSTS_ALLOW, "ALL"));
        r.write(SMB_CONF, &with_include(CONF, &format!("   include = {INCLUDE}")));
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");
        r.write(INCLUDE, &good);
        r.write(SMB_CONF, CONF);
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");
        assert!(!run.lines().iter().any(|l| l.contains("enable")));
        // Turning it off is always possible.
        b.call("SetFileSharing", &(false,)).unwrap();
        r.write(SMB_CONF, &with_include(CONF, &format!("   include = {INCLUDE}")));
        b.call("SetFileSharing", &(true,)).unwrap();
    }

    #[test]
    fn password_protection_keeps_the_network_limit() {
        let r = root("sh-prot");
        let run = system(true);
        let b = bench(&r, run.clone(), true);
        b.call("SetPasswordProtected", &(false,)).unwrap();
        let t = r.read(INCLUDE);
        assert!(t.contains("usershare allow guests = yes\nmap to guest = bad user\n"));
        assert!(t.contains(&format!("hosts allow = {HOSTS_ALLOW}\n")));
        b.call("SetPasswordProtected", &(true,)).unwrap();
        assert_eq!(b.json("GetState", &())["password_protected"], true);
    }

    #[test]
    fn refused_server_settings_are_taken_back() {
        let r = root("sh-refused");
        let b = bench(&r, system(false), true);
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");
        assert_eq!(r.read(SMB_CONF), CONF);
        assert!(!r.path(INCLUDE).exists());
        let old = include_text(true, &[]);
        r.write(INCLUDE, &old);
        let b = bench(&r, system(false), false);
        assert_eq!(b.error("SetPasswordProtected", &(false,)), "Failed");
        assert_eq!(r.read(INCLUDE), old);
    }

    #[test]
    fn the_password_is_only_the_callers_and_never_logged() {
        let r = root("sh-pass");
        let run = system(true);
        let b = bench(&r, run.clone(), false);
        b.call("SetPassword", &("s3cret word",)).unwrap();
        assert_eq!(run.lines(), ["SmbPasswd -s -a alice"]);
        assert_eq!(*run.stdin.lock().unwrap(), ["s3cret word\ns3cret word\n"]);
        assert!(!r.read("/var/lib/nfua-sharing/changes.log").contains("s3cret"));
        for p in ["", "short7", "a\nb", "a\0b", &"x".repeat(128)] {
            // A NUL cannot even be sent.
            assert!(p.contains('\0') || b.error("SetPassword", &(p,)) == "Invalid");
        }
        // Not in the account list: no password for nobody.
        assert!(b.call_as(":1.6", "SetPassword", &("abcdefgh",)).is_err());
        assert_eq!(run.lines().len(), 1);
        assert_eq!(b.auth.asked.lock().unwrap()[0], (PASSWORD.to_string(), true));
    }

    #[test]
    fn sessions_are_private() {
        let r = root("sh-sess");
        let run = MockRunner::new(|_, _| ok("{\"sessions\": {\"1\": {}}}"));
        let b = bench(&r, run.clone(), false);
        let v = b.json("GetSessions", &());
        assert_eq!(v, json!({"sessions": {"1": {}}, "tcons": {}, "open_files": {}}));
        assert_eq!(b.auth.asked.lock().unwrap()[0], (SESSIONS.to_string(), true));
        assert!(r.read("/var/lib/nfua-sharing/changes.log").contains("\"event\":\"read\""));
        let b = bench(&r, MockRunner::new(|_, _| ok("no json")), false);
        assert_eq!(b.error("GetSessions", &()), "Failed");
    }

    #[test]
    fn refused_callers_change_nothing() {
        let r = root("sh-deny");
        let run = system(true);
        let svc = || Arc::new(Sharing { cfg: r.config(), runner: run.clone(), packaged: true });
        let before = snapshot(&r.path("/etc"));
        for (answer, want) in [
            (Ok(Verdict::Denied), "NotAuthorized"),
            (Ok(Verdict::Dismissed), "Dismissed"),
            (Err("gone".to_string()), "NotAuthorized"),
        ] {
            let b = Bench::with(&r.config(), svc(), answer, Arc::new(OpenGate));
            for m in ["SetFileSharing", "SetDiscovery", "SetPasswordProtected"] {
                assert_eq!(b.error(m, &(true,)), want);
            }
            assert_eq!(b.error("SetPassword", &("abcdefgh",)), want);
            assert_eq!(b.error("GetSessions", &()), want);
            assert_eq!(b.error("GetState", &()), want);
        }
        let b = Bench::with(&r.config(), svc(), Ok(Verdict::Authorized), Arc::new(ClosedGate));
        assert_eq!(b.error("SetFileSharing", &(true,)), "AutomationSession");
        assert!(run.lines().is_empty());
        assert_eq!(before, snapshot(&r.path("/etc")));
    }

    #[test]
    fn hardened_smb_settings_and_avahi_symlink_protection() {
        let r = root("sh-hard");
        let run = system(true);
        let b = bench(&r, run.clone(), false);
        let good = include_text(true, &[]);
        r.write(INCLUDE, &good);
        r.write(SMB_CONF, &with_include(CONF, &format!("   include = {INCLUDE}")));

        // Weakened signing fails check_private for both SetFileSharing and SetDiscovery.
        r.write(INCLUDE, &good.replace("server signing = mandatory", "server signing = auto"));
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");
        assert_eq!(b.error("SetDiscovery", &(true,)), "Failed");

        // Missing restrict anonymous = 2 when protected fails check_private.
        r.write(INCLUDE, &good.replace("restrict anonymous = 2\n", ""));
        assert_eq!(b.error("SetFileSharing", &(true,)), "Failed");

        // Valid hardened config succeeds.
        r.write(INCLUDE, &good);
        b.call("SetDiscovery", &(true,)).unwrap();

        // Symlink Avahi dir or service file is never followed or written.
        r.write("/elsewhere/evil", AVAHI_MARK);
        r.link(AVAHI_DIR, r.path("/elsewhere").to_str().unwrap());
        assert_eq!(b.json("GetState", &())["mdns"], json!({"installed": false, "advertised": false}));
        b.call("SetFileSharing", &(true,)).unwrap();
        assert!(!r.path("/elsewhere/smb.service").exists());
    }

    #[test]
    fn polkit_actions_separate_security_weakening_from_normal_changes() {
        let r = root("sh-polkit");
        let b = bench(&r, system(true), true);
        b.call("SetFileSharing", &(true,)).unwrap();
        b.call("SetFileSharing", &(false,)).unwrap();
        b.call("SetPasswordProtected", &(false,)).unwrap();
        b.call("SetPasswordProtected", &(true,)).unwrap();
        b.call("SetDiscovery", &(true,)).unwrap();
        b.call("SetDiscovery", &(false,)).unwrap();
        let asked: Vec<String> = b.auth.asked.lock().unwrap().iter().map(|(a, _)| a.clone()).collect();
        assert_eq!(
            asked,
            vec![
                SECURITY.to_string(),
                CHANGE.to_string(),
                SECURITY.to_string(),
                CHANGE.to_string(),
                CHANGE.to_string(),
                CHANGE.to_string(),
            ]
        );
    }

    #[test]
    fn smb_conf_backup_is_private_and_reload_failure_rolls_back() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("sh-priv-bak");
        // Pre-existing backup with overly broad permissions must be tightened to 0700 / 0600.
        let dir = r.path("/var/lib/nfua-sharing");
        let bak = dir.join(BACKUP);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&bak, CONF).unwrap();
        std::fs::set_permissions(&bak, std::fs::Permissions::from_mode(0o644)).unwrap();

        let b = bench(&r, system(true), true);
        b.call("SetFileSharing", &(true,)).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777, 0o700);
        assert_eq!(std::fs::metadata(&bak).unwrap().permissions().mode() & 0o7777, 0o600);

        // Fresh backup is also created with 0700 dir / 0600 file.
        let r2 = root("sh-priv-new");
        let b2 = bench(&r2, system(true), true);
        b2.call("SetFileSharing", &(true,)).unwrap();
        assert_eq!(std::fs::metadata(r2.path("/var/lib/nfua-sharing")).unwrap().permissions().mode() & 0o7777, 0o700);
        assert_eq!(std::fs::metadata(r2.path(&format!("/var/lib/nfua-sharing/{BACKUP}"))).unwrap().permissions().mode() & 0o7777, 0o600);

        // If `smbcontrol smbd reload-config` fails while smbd is active, SetPasswordProtected restores old config.
        let old = r2.read(INCLUDE);
        let failing_reload = MockRunner::new(|t, a| match (t, a.first().copied()) {
            (Tool::Systemctl, Some("show")) => ok(&format!(
                "Id={SMBD}\nLoadState=loaded\nActiveState=active\nUnitFileState=enabled\n\n\
                 Id={WSDD}\nLoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\n"
            )),
            (Tool::SmbControl, _) => fail("smbd rejected reload"),
            _ => ok(""),
        });
        let b3 = bench(&r2, failing_reload, false);
        assert_eq!(b3.error("SetPasswordProtected", &(false,)), "Failed");
        assert_eq!(r2.read(INCLUDE), old);
    }
}
