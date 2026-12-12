//! Automatic sign-in (LightDM config inspection, 1:1 with `nfua-accounts/autologin.py`).
//!
//! Reads `$NFUA_ACCOUNTS_LIGHTDM_DIR` (tests) or `/etc/lightdm`:
//! `lightdm.conf.d/*.conf` in sorted name order, then `lightdm.conf` (last wins).

use crate::accounts::State;
use nfua_common_rs::i18n;
use serde::Serialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const SEATS: &[&str] = &["Seat:*", "SeatDefaults"];

#[derive(Debug, Clone, Default, Serialize)]
pub struct EffectiveAutologin {
    pub user: String,
    pub session: String,
    pub from: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutologinStatus {
    pub effective_user: String,
    pub effective_session: String,
    pub from: Option<String>,
    pub blockers: Vec<String>,
    pub migration_command: String,
    pub accountsservice_user: Option<String>,
    pub takes_effect: &'static str,
}

pub fn lightdm_dir() -> PathBuf {
    env::var("NFUA_ACCOUNTS_LIGHTDM_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/lightdm"))
}

fn read_seat_items_with_section(path: &Path) -> Vec<(String, String, String)> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut section = String::new();
    let mut out = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if !SEATS.contains(&section.as_str()) {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push((section.clone(), k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
}

fn read_seat_items(path: &Path) -> Vec<(String, String)> {
    read_seat_items_with_section(path)
        .into_iter()
        .map(|(_, k, v)| (k, v))
        .collect()
}

pub fn files() -> Vec<PathBuf> {
    let d = lightdm_dir();
    let conf_d = d.join("lightdm.conf.d");
    let mut conf_files = Vec::new();
    if let Ok(rd) = fs::read_dir(&conf_d) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("conf") {
                conf_files.push(p);
            }
        }
    }
    conf_files.sort();
    conf_files.push(d.join("lightdm.conf"));
    conf_files
}

pub fn effective() -> EffectiveAutologin {
    let mut res = EffectiveAutologin::default();
    for path in files() {
        for (k, v) in read_seat_items(&path) {
            if k == "autologin-user" {
                res.user = v;
                res.from = Some(path.to_string_lossy().into_owned());
            } else if k == "autologin-session" {
                res.session = v;
            }
        }
    }
    res
}

pub fn blockers() -> Vec<String> {
    let all = files();
    let (conf_d_only, main_conf) = if all.len() > 1 {
        (&all[..all.len() - 1], all.last())
    } else {
        (&[][..], all.last())
    };
    let mut out = Vec::new();
    for path in conf_d_only {
        if read_seat_items(path)
            .iter()
            .any(|(k, v)| k == "autologin-user" && !v.is_empty())
        {
            out.push(path.to_string_lossy().into_owned());
        }
    }
    // AccountsService only clears `[SeatDefaults]` in `/etc/lightdm/lightdm.conf`;
    // an `autologin-user=` under `[Seat:*]` in `lightdm.conf` survives SetAutomaticLogin(false)
    // and keeps LightDM auto-logging in unless explicitly cleared.
    if let Some(main_path) = main_conf {
        if read_seat_items_with_section(main_path)
            .iter()
            .any(|(sec, k, v)| sec == "Seat:*" && k == "autologin-user" && !v.is_empty())
        {
            out.push(main_path.to_string_lossy().into_owned());
        }
    }
    out
}

/// Detect whether `home/.local/share/keyrings/login.keyring` is stored in plaintext INI format
/// (unencrypted / blank-password keyring) rather than GNOME Keyring's encrypted binary format.
pub fn has_plaintext_login_keyring(home: &Path) -> bool {
    let keyring = home.join(".local/share/keyrings/login.keyring");
    let Ok(bytes) = fs::read(&keyring) else {
        return false;
    };
    if bytes.starts_with(b"GnomeKeyring\n\r\0\n") {
        return false;
    }
    let prefix = std::str::from_utf8(&bytes[..bytes.len().min(256)]).unwrap_or("");
    prefix.trim_start().starts_with("[keyring]")
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_.-:@".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn migration_command() -> String {
    let paths = blockers();
    if paths.is_empty() {
        return String::new();
    }
    let quoted: Vec<String> = paths.iter().map(|p| sh_quote(p)).collect();
    format!("sudo sed -i 's/^autologin-/#autologin-/' {}", quoted.join(" "))
}

pub fn status(state: Option<&State>) -> AutologinStatus {
    let eff = effective();
    let accountsservice_user = state.map(|st| {
        st.users
            .iter()
            .find(|u| u.autologin)
            .map(|u| u.name.clone())
            .unwrap_or_default()
    });
    AutologinStatus {
        effective_user: eff.user,
        effective_session: eff.session,
        from: eff.from,
        blockers: blockers(),
        migration_command: migration_command(),
        accountsservice_user,
        takes_effect: "the next time the PC starts",
    }
}

pub fn can_turn_off() -> Result<(), String> {
    let b = blockers();
    if !b.is_empty() {
        if i18n::active_locale() == "en" {
            return Err(format!(
                "Automatic sign-in is also set in {}, which AccountsService does not change. Run this \
                 once in a terminal, then try again:\n{}",
                b.join(", "),
                migration_command()
            ));
        }
        return Err(format!(
            "{}: {}\n{}",
            i18n::tr("Automatic Sign-in"),
            b.join(", "),
            migration_command()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_autologin_parser_and_blockers() {
        let dir = env::temp_dir().join(format!("nfua-rust-lab-autologin-{}", std::process::id()));
        let conf_d = dir.join("lightdm.conf.d");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&conf_d).unwrap();
        fs::write(
            conf_d.join("50-local.conf"),
            "[Seat:*]\nautologin-user=alice\nautologin-session=xfce\n",
        )
        .unwrap();
        fs::write(dir.join("lightdm.conf"), "[SeatDefaults]\nautologin-user=bob\n").unwrap();

        env::set_var("NFUA_ACCOUNTS_LIGHTDM_DIR", &dir);
        let eff = effective();
        assert_eq!(eff.user, "bob");
        assert_eq!(eff.session, "xfce");
        assert_eq!(blockers().len(), 1);
        assert!(can_turn_off().is_err());
        assert!(migration_command().contains("50-local.conf"));

        // `[Seat:*]` in `lightdm.conf` itself MUST also be detected as a blocker.
        let _ = fs::remove_file(conf_d.join("50-local.conf"));
        fs::write(
            dir.join("lightdm.conf"),
            "[Seat:*]\nautologin-user=bob\n[SeatDefaults]\nautologin-user=\n",
        )
        .unwrap();
        let b2 = blockers();
        assert_eq!(b2.len(), 1);
        assert!(b2[0].ends_with("lightdm.conf"));
        assert!(can_turn_off().is_err());

        // Plaintext vs encrypted login.keyring detection.
        let kdir = dir.join("home/.local/share/keyrings");
        fs::create_dir_all(&kdir).unwrap();
        fs::write(kdir.join("login.keyring"), "[keyring]\ndisplay-name=Login\n").unwrap();
        assert!(has_plaintext_login_keyring(&dir.join("home")));
        fs::write(kdir.join("login.keyring"), b"GnomeKeyring\n\r\0\n\x00\x00").unwrap();
        assert!(!has_plaintext_login_keyring(&dir.join("home")));

        env::remove_var("NFUA_ACCOUNTS_LIGHTDM_DIR");
        let _ = fs::remove_dir_all(&dir);
    }
}
