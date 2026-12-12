//! Display manager configuration loader with seamless LightDM & AccountsService compatibility.
//!
//! Precedence (lowest -> highest):
//! 1. Built-in defaults
//! 2. `AccountsService` (`/var/lib/AccountsService/users/*`: `AutomaticLogin`, `XSession`)
//! 3. `/usr/share/lightdm/lightdm.conf.d/*.conf` (sorted lexicographically)
//! 4. `/etc/lightdm/lightdm.conf`
//! 5. `/etc/lightdm/lightdm.conf.d/*.conf` (sorted lexicographically)
//! 6. `/etc/nfua-dm/nfua-dm.conf`
//! 7. `/etc/nfua-dm/nfua-dm.conf.d/*.conf` (sorted lexicographically)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Parsed AccountsService metadata for a single user from `/var/lib/AccountsService/users/<name>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AccountsUserMeta {
    pub name: String,
    pub xsession: String,
    pub icon: String,
    pub system_account: bool,
    pub automatic_login: bool,
    pub login_time: u64,
}

/// Resolved seat & daemon configuration for `nfua-dm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DmConfig {
    pub user_session: String,
    pub greeter_session: String,
    pub greeter_command: String,
    pub greeter_user: String,
    pub autologin_user: String,
    pub autologin_user_timeout: i32,
    pub autologin_session: String,
    pub greeter_hide_users: bool,
    pub greeter_show_manual_login: bool,
    pub xserver_command: String,
    pub xserver_allow_tcp: bool,
    pub minimum_display_number: u32,
    /// Fail instead of drifting to another display when `minimum-display-number` is held by a
    /// live X server (keeps the real session pinned to `:0`).
    pub display_exact: bool,
    pub minimum_vt: u32,
    pub session_wrapper: String,
    pub pam_service: String,
    pub pam_autologin_service: String,
    pub pam_greeter_service: String,
    pub display_setup_script: String,
    pub display_stopped_script: String,
    pub sources: Vec<String>,
}

impl Default for DmConfig {
    fn default() -> Self {
        let default_xorg = if Path::new("/usr/lib/xorg/Xorg").is_file() {
            "/usr/lib/xorg/Xorg"
        } else {
            "/usr/bin/Xorg"
        };
        Self {
            user_session: "nfua-rust".to_string(),
            greeter_session: "nfua-greeter".to_string(),
            greeter_command: "/usr/bin/nfua-greeter".to_string(),
            greeter_user: "_nfua-dm".to_string(),
            autologin_user: String::new(),
            autologin_user_timeout: 0,
            autologin_session: String::new(),
            greeter_hide_users: false,
            greeter_show_manual_login: false,
            xserver_command: default_xorg.to_string(),
            xserver_allow_tcp: false,
            minimum_display_number: 0,
            display_exact: false,
            minimum_vt: 7,
            session_wrapper: "/etc/X11/Xsession".to_string(),
            pam_service: "nfua-dm".to_string(),
            pam_autologin_service: "nfua-dm-autologin".to_string(),
            pam_greeter_service: "nfua-dm-greeter".to_string(),
            display_setup_script: String::new(),
            display_stopped_script: String::new(),
            sources: Vec::new(),
        }
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn join_root(root: &Path, rel: &str) -> PathBuf {
    root.join(rel.trim_start_matches('/'))
}

/// Read all `/var/lib/AccountsService/users/*` records under `root`.
pub fn load_accounts_service(root: &Path) -> BTreeMap<String, AccountsUserMeta> {
    let mut out = BTreeMap::new();
    let dir = join_root(root, "var/lib/AccountsService/users");
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let meta = parse_accounts_user(&name, &content);
        out.insert(name, meta);
    }
    out
}

/// Parse a single AccountsService INI file (`[User]`).
pub fn parse_accounts_user(name: &str, content: &str) -> AccountsUserMeta {
    let mut meta = AccountsUserMeta {
        name: name.to_string(),
        ..Default::default()
    };
    let mut in_user = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let sec = trimmed[1..trimmed.len() - 1].trim();
            in_user = sec.eq_ignore_ascii_case("User");
            continue;
        }
        if !in_user {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "XSession" | "Session" => {
                if !val.is_empty() {
                    meta.xsession = val.to_string();
                }
            }
            "Icon" => meta.icon = val.to_string(),
            "SystemAccount" => {
                if let Some(b) = parse_bool(val) {
                    meta.system_account = b;
                }
            }
            "AutomaticLogin" => {
                if let Some(b) = parse_bool(val) {
                    meta.automatic_login = b;
                }
            }
            "LoginTime" => {
                if let Ok(t) = val.parse::<u64>() {
                    meta.login_time = t;
                }
            }
            _ => {}
        }
    }
    meta
}

fn sorted_conf_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("conf"))
        .collect();
    files.sort();
    files
}

fn is_seat_section(sec: &str) -> bool {
    sec.eq_ignore_ascii_case("Seat:*")
        || sec.eq_ignore_ascii_case("SeatDefaults")
        || sec.eq_ignore_ascii_case("Seat:seat0")
}

fn is_daemon_section(sec: &str) -> bool {
    sec.eq_ignore_ascii_case("LightDM") || sec.eq_ignore_ascii_case("NfuaDM")
}

impl DmConfig {
    /// Load configuration from `root` (normally `"/"`, or a temp dir in tests).
    pub fn load_from_root(root: &Path) -> Self {
        let mut cfg = Self::default();

        // 1. AccountsService base fallback (lowest precedence among external sources)
        let accounts = load_accounts_service(root);
        for meta in accounts.values() {
            if meta.automatic_login && !meta.system_account && cfg.autologin_user.is_empty() {
                cfg.autologin_user = meta.name.clone();
                if !meta.xsession.is_empty() {
                    cfg.autologin_session = meta.xsession.clone();
                }
                cfg.sources.push(format!(
                    "{}",
                    join_root(root, &format!("var/lib/AccountsService/users/{}", meta.name))
                        .display()
                ));
            }
        }

        // 2. /usr/share/lightdm/lightdm.conf.d/*.conf
        for p in sorted_conf_files(&join_root(root, "usr/share/lightdm/lightdm.conf.d")) {
            cfg.apply_file(&p);
        }

        // 3. /etc/lightdm/lightdm.conf
        cfg.apply_file(&join_root(root, "etc/lightdm/lightdm.conf"));

        // 4. /etc/lightdm/lightdm.conf.d/*.conf
        for p in sorted_conf_files(&join_root(root, "etc/lightdm/lightdm.conf.d")) {
            cfg.apply_file(&p);
        }

        // 5. /etc/nfua-dm/nfua-dm.conf
        cfg.apply_file(&join_root(root, "etc/nfua-dm/nfua-dm.conf"));

        // 6. /etc/nfua-dm/nfua-dm.conf.d/*.conf
        for p in sorted_conf_files(&join_root(root, "etc/nfua-dm/nfua-dm.conf.d")) {
            cfg.apply_file(&p);
        }

        // Resolve PAM service fallback if custom `/etc/pam.d/nfua-dm*` is not yet installed.
        if cfg.pam_service == "nfua-dm"
            && !join_root(root, "etc/pam.d/nfua-dm").is_file()
            && join_root(root, "etc/pam.d/lightdm").is_file()
        {
            cfg.pam_service = "lightdm".to_string();
        }
        if cfg.pam_autologin_service == "nfua-dm-autologin"
            && !join_root(root, "etc/pam.d/nfua-dm-autologin").is_file()
            && join_root(root, "etc/pam.d/lightdm-autologin").is_file()
        {
            cfg.pam_autologin_service = "lightdm-autologin".to_string();
        }
        if cfg.pam_greeter_service == "nfua-dm-greeter"
            && !join_root(root, "etc/pam.d/nfua-dm-greeter").is_file()
            && join_root(root, "etc/pam.d/lightdm-greeter").is_file()
        {
            cfg.pam_greeter_service = "lightdm-greeter".to_string();
        }

        cfg
    }

    /// Apply a single INI file on top of `self` if readable.
    pub fn apply_file(&mut self, path: &Path) {
        let Ok(content) = fs::read_to_string(path) else {
            return;
        };
        self.apply_ini(&content);
        self.sources.push(path.to_string_lossy().into_owned());
    }

    /// Parse INI lines from `[Seat:*]`, `[SeatDefaults]`, `[Seat:seat0]`, `[LightDM]`, `[NfuaDM]`.
    pub fn apply_ini(&mut self, content: &str) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Sec {
            None,
            Seat,
            Daemon,
        }
        let mut sec = Sec::None;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                let name = trimmed[1..trimmed.len() - 1].trim();
                sec = if is_seat_section(name) {
                    Sec::Seat
                } else if is_daemon_section(name) {
                    Sec::Daemon
                } else {
                    Sec::None
                };
                continue;
            }
            if sec == Sec::None {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "user-session" => {
                    if !val.is_empty() {
                        self.user_session = val.to_string();
                    }
                }
                "greeter-session" => {
                    if !val.is_empty() {
                        self.greeter_session = val.to_string();
                    }
                }
                "greeter-command" => {
                    if !val.is_empty() {
                        self.greeter_command = val.to_string();
                    }
                }
                "greeter-user" => {
                    if !val.is_empty() {
                        self.greeter_user = val.to_string();
                    }
                }
                "autologin-user" => {
                    // Explicit empty value clears an earlier autologin-user setting.
                    self.autologin_user = val.to_string();
                }
                "autologin-user-timeout" => {
                    if let Ok(n) = val.parse::<i32>() {
                        self.autologin_user_timeout = n.clamp(0, 600);
                    }
                }
                "autologin-session" => {
                    self.autologin_session = val.to_string();
                }
                "greeter-hide-users" => {
                    if let Some(b) = parse_bool(val) {
                        self.greeter_hide_users = b;
                    }
                }
                "greeter-show-manual-login" => {
                    if let Some(b) = parse_bool(val) {
                        self.greeter_show_manual_login = b;
                    }
                }
                "xserver-command" => {
                    if !val.is_empty() {
                        self.xserver_command = val.to_string();
                    }
                }
                "xserver-allow-tcp" => {
                    if let Some(b) = parse_bool(val) {
                        self.xserver_allow_tcp = b;
                    }
                }
                "minimum-display-number" => {
                    if let Ok(n) = val.parse::<u32>() {
                        self.minimum_display_number = n.min(999);
                    }
                }
                "display-exact" => {
                    if let Some(b) = parse_bool(val) {
                        self.display_exact = b;
                    }
                }
                "minimum-vt" => {
                    if let Ok(n) = val.parse::<u32>() {
                        self.minimum_vt = n.clamp(1, 63);
                    }
                }
                "session-wrapper" => {
                    if !val.is_empty() {
                        self.session_wrapper = val.to_string();
                    }
                }
                "pam-service" => {
                    if !val.is_empty() {
                        self.pam_service = val.to_string();
                    }
                }
                "pam-autologin-service" => {
                    if !val.is_empty() {
                        self.pam_autologin_service = val.to_string();
                    }
                }
                "pam-greeter-service" => {
                    if !val.is_empty() {
                        self.pam_greeter_service = val.to_string();
                    }
                }
                "display-setup-script" => self.display_setup_script = val.to_string(),
                "display-stopped-script" => self.display_stopped_script = val.to_string(),
                _ => {}
            }
        }
    }

    /// Format configuration for `--show-config`.
    pub fn format_show_config(&self) -> String {
        let mut out = String::new();
        out.push_str("[NfuaDM]\n");
        out.push_str(&format!("greeter-user={}\n", self.greeter_user));
        out.push_str(&format!(
            "minimum-display-number={}\n",
            self.minimum_display_number
        ));
        out.push_str(&format!("display-exact={}\n", self.display_exact));
        out.push_str(&format!("minimum-vt={}\n", self.minimum_vt));
        out.push_str("\n[Seat:*]\n");
        out.push_str(&format!("user-session={}\n", self.user_session));
        out.push_str(&format!("greeter-session={}\n", self.greeter_session));
        out.push_str(&format!("greeter-command={}\n", self.greeter_command));
        out.push_str(&format!("autologin-user={}\n", self.autologin_user));
        out.push_str(&format!(
            "autologin-user-timeout={}\n",
            self.autologin_user_timeout
        ));
        out.push_str(&format!("autologin-session={}\n", self.autologin_session));
        out.push_str(&format!("greeter-hide-users={}\n", self.greeter_hide_users));
        out.push_str(&format!(
            "greeter-show-manual-login={}\n",
            self.greeter_show_manual_login
        ));
        out.push_str(&format!("xserver-command={}\n", self.xserver_command));
        out.push_str(&format!("xserver-allow-tcp={}\n", self.xserver_allow_tcp));
        out.push_str(&format!("session-wrapper={}\n", self.session_wrapper));
        out.push_str(&format!("pam-service={}\n", self.pam_service));
        out.push_str(&format!(
            "pam-autologin-service={}\n",
            self.pam_autologin_service
        ));
        out.push_str(&format!("pam-greeter-service={}\n", self.pam_greeter_service));
        if !self.sources.is_empty() {
            out.push_str("\nSources:\n");
            for s in &self.sources {
                out.push_str(&format!("  {s}\n"));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    fn mk_tmp(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("nfua-dm-cfg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_config_precedence_nfua_over_lightdm_over_accounts() {
        let root = mk_tmp("prec");
        fs::create_dir_all(root.join("var/lib/AccountsService/users")).unwrap();
        fs::create_dir_all(root.join("usr/share/lightdm/lightdm.conf.d")).unwrap();
        fs::create_dir_all(root.join("etc/lightdm/lightdm.conf.d")).unwrap();
        fs::create_dir_all(root.join("etc/nfua-dm/nfua-dm.conf.d")).unwrap();

        // Layer 1: AccountsService
        fs::write(
            root.join("var/lib/AccountsService/users/alice"),
            "[User]\nAutomaticLogin=true\nXSession=other-desktop\nIcon=/home/alice/.face\nLoginTime=1700000000\n",
        )
        .unwrap();

        let c1 = DmConfig::load_from_root(&root);
        assert_eq!(c1.autologin_user, "alice");
        assert_eq!(c1.autologin_session, "other-desktop");

        // Layer 2: /etc/lightdm/lightdm.conf overrides AccountsService
        fs::write(
            root.join("etc/lightdm/lightdm.conf"),
            "[LightDM]\nminimum-vt=8\n[SeatDefaults]\nautologin-user=bob\nuser-session=other-desktop\ngreeter-hide-users=true\n",
        )
        .unwrap();
        let c2 = DmConfig::load_from_root(&root);
        assert_eq!(c2.autologin_user, "bob");
        assert_eq!(c2.user_session, "other-desktop");
        assert!(c2.greeter_hide_users);
        assert_eq!(c2.minimum_vt, 8);

        // Layer 3: /etc/lightdm/lightdm.conf.d/*.conf overrides lightdm.conf
        fs::write(
            root.join("etc/lightdm/lightdm.conf.d/50-local.conf"),
            "[Seat:*]\nuser-session=nfua-rust\ngreeter-hide-users=false\nautologin-user=carol\nautologin-user-timeout=5\n",
        )
        .unwrap();
        let c3 = DmConfig::load_from_root(&root);
        assert_eq!(c3.user_session, "nfua-rust");
        assert!(!c3.greeter_hide_users);
        assert_eq!(c3.autologin_user, "carol");
        assert_eq!(c3.autologin_user_timeout, 5);

        // Layer 4: /etc/nfua-dm/nfua-dm.conf overrides lightdm.conf.d
        fs::write(
            root.join("etc/nfua-dm/nfua-dm.conf"),
            "[Seat:*]\nautologin-user=dave\nautologin-session=nfua-rust\ngreeter-show-manual-login=true\nxserver-command=/usr/lib/xorg/Xorg -keeptty\nminimum-vt=9\n",
        )
        .unwrap();
        let c4 = DmConfig::load_from_root(&root);
        assert_eq!(c4.autologin_user, "dave");
        assert_eq!(c4.autologin_session, "nfua-rust");
        assert!(c4.greeter_show_manual_login);
        assert_eq!(c4.xserver_command, "/usr/lib/xorg/Xorg -keeptty");
        assert_eq!(c4.minimum_vt, 9);

        // Layer 5: /etc/nfua-dm/nfua-dm.conf.d/99-override.conf overrides nfua-dm.conf (including clearing autologin)
        fs::write(
            root.join("etc/nfua-dm/nfua-dm.conf.d/99-override.conf"),
            "[Seat:*]\nautologin-user=\nminimum-vt=7\n",
        )
        .unwrap();
        let c5 = DmConfig::load_from_root(&root);
        assert_eq!(c5.autologin_user, "");
        assert_eq!(c5.minimum_vt, 7);

        let _ = fs::remove_dir_all(&root);
    }
}
