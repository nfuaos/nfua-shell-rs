//! Automatic sign-in (LightDM config inspection, 1:1 with `nfua-accounts/autologin.py`).
//!
//! Reads `$NFUA_ACCOUNTS_LIGHTDM_DIR` (tests) or `/etc/lightdm`:
//! `lightdm.conf.d/*.conf` in sorted name order, then `lightdm.conf` (last wins).

use crate::accounts::State;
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

fn read_seat_items(path: &Path) -> Vec<(String, String)> {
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
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    out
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
    let conf_d_only = if all.len() > 1 {
        &all[..all.len() - 1]
    } else {
        &[]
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
    out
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
        return Err(format!(
            "Automatic sign-in is also set in {}, which AccountsService does not change. Run this \
             once in a terminal, then try again:\n{}",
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
        env::remove_var("NFUA_ACCOUNTS_LIGHTDM_DIR");
        let _ = fs::remove_dir_all(&dir);
    }
}
