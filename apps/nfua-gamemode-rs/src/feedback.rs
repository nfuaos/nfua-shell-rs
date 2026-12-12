//! On-screen feedback when Game Mode turns on or off (1:1 port of `feedback.py`).
//!
//! Prefers `nfua-osd text <title> --sub <sub> --icon nfua-gamemode` when probed
//! to support `text --help`, else falls back to a transient `notify-send`.

use nfua_common_rs::i18n;
use serde_json::Value;
use std::collections::BTreeSet;
use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::{core, topo};

fn find_osd_cmd() -> Option<String> {
    let mut cands = Vec::new();
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let p = dir.join("nfua-osd");
            if p.is_file() {
                cands.push(p);
            }
        }
    }
    let local = nfua_common_rs::paths::home_dir()
        .join(".local")
        .join("bin")
        .join("nfua-osd");
    if local.is_file() {
        cands.push(local);
    }
    let usr = PathBuf::from("/usr/bin/nfua-osd");
    if usr.is_file() {
        cands.push(usr);
    }
    for cand in cands {
        let ok = Command::new(&cand)
            .args(["text", "--help"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

pub fn summary(r: &Value) -> String {
    if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
        let mut parts = Vec::new();
        if let Some(apps) = r.get("apps").and_then(Value::as_array) {
            if !apps.is_empty() {
                let sfx = if apps.len() == 1 { "" } else { "s" };
                parts.push(format!("{} app{sfx} frozen", apps.len()));
            }
        }
        if let Some(lowered) = r.get("lowered").and_then(Value::as_array) {
            if !lowered.is_empty() {
                parts.push(format!("{} lowered", lowered.len()));
            }
        }
        let st = core::read_state();
        if st.get("split").and_then(Value::as_bool).unwrap_or(false) {
            let gcpus: BTreeSet<usize> = st
                .get("game_cpus")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_u64)
                        .map(|n| n as usize)
                        .collect()
                })
                .unwrap_or_default();
            parts.push(format!("game on CPUs {}", topo::span(&gcpus)));
        }
        if parts.is_empty() {
            i18n::tr("nothing to free up").to_string()
        } else {
            parts.join(" · ")
        }
    } else {
        r.get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| i18n::tr_dyn(s).into_owned())
            .unwrap_or_else(|| i18n::tr("everything runs normally again").to_string())
    }
}

pub fn show(r: &Value, settings: Option<&Value>) -> &'static str {
    let owned_settings;
    let s = match settings {
        Some(v) => v,
        None => {
            owned_settings = core::read_settings();
            &owned_settings
        }
    };
    let osd_on = s.get("osd").and_then(Value::as_bool).unwrap_or(true);
    let dry_run = r.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let ok = r.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !osd_on || dry_run || !ok {
        return "";
    }
    let title = if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
        i18n::tr("Game Mode on")
    } else {
        i18n::tr("Game Mode off")
    };
    let sub = summary(r);
    if let Some(cmd) = find_osd_cmd() {
        let sent = Command::new(&cmd)
            .args(["text", title, "--sub", &sub, "--icon", core::APP])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|st| st.success())
            .unwrap_or(false);
        if sent {
            return "osd";
        }
    }
    let app_flag = format!("--app-name={}", i18n::tr("Game Mode"));
    let sent = Command::new("notify-send")
        .args([
            &app_flag,
            &format!("--icon={}", core::APP),
            "--expire-time=2500",
            "--hint=int:transient:1",
            title,
            &sub,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if sent { "notification" } else { "" }
}
