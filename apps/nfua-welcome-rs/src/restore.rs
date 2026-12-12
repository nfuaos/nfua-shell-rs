//! Initial restore point helper for Welcome's completion card (`nfua-restore`).
//!
//! Mirrors `nfua_welcome/restore.py`.

use crate::safety;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const RESTORE_APP: &str = "nfua-restore";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreState {
    pub available: bool,
    pub points: Option<i64>,
    pub enabled: bool,
    pub helper_installed: bool,
    pub offer: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn now() -> RestoreState {
    let mut d = RestoreState {
        available: false,
        points: None,
        enabled: false,
        helper_installed: false,
        offer: false,
        error: None,
    };
    let Some(cmd) = safety::app_command(RESTORE_APP) else {
        d.error = Some("Restore points is not installed.".to_string());
        return d;
    };
    let cmd_s = cmd.to_string_lossy().into_owned();
    let Ok(res) = safety::run(&[&cmd_s, "--status", "--json"], 15, true) else {
        d.error = Some("Restore points did not answer.".to_string());
        return d;
    };
    if res.code != 0 {
        let err = res.stderr.trim();
        let msg = if err.is_empty() {
            format!("exit {}", res.code)
        } else {
            err.to_string()
        };
        d.error = Some(format!(
            "Restore points gave no status: {}",
            safety::clip_str(&msg, 200)
        ));
        return d;
    }
    match serde_json::from_str::<Value>(&res.stdout) {
        Ok(j) => {
            let points = j.get("points").and_then(|v| v.as_i64());
            let enabled = j
                .get("enabled")
                .and_then(|v| v.as_bool())
                .or_else(|| j.get("protection").and_then(|v| v.as_bool()))
                .unwrap_or(false);
            let helper_installed = j
                .get("helper")
                .and_then(|h| h.as_object())
                .and_then(|h| h.get("installed"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            d.available = true;
            d.points = points;
            d.enabled = enabled;
            d.helper_installed = helper_installed;
            d.offer = points == Some(0) && helper_installed;
        }
        Err(e) => {
            d.error = Some(format!("Restore points gave no status: {e}"));
        }
    }
    d
}

fn last_json(text: &str) -> Option<Value> {
    for line in text.lines().rev() {
        let s = line.trim();
        if s.starts_with('{') && s.ends_with('}') {
            if let Ok(v) = serde_json::from_str::<Value>(s) {
                return Some(v);
            }
        }
    }
    None
}

pub fn create(reason: &str) -> Value {
    if let Err(e) = safety::require() {
        return json!({ "ok": false, "error": e.0 });
    }
    let Some(cmd) = safety::app_command(RESTORE_APP) else {
        return json!({ "ok": false, "error": "Restore points is not installed." });
    };
    if let Err(e) = safety::check_program(&cmd) {
        return json!({ "ok": false, "error": e.0 });
    }
    let st = now();
    if !st.available {
        return json!({
            "ok": false,
            "error": st.error.unwrap_or_else(|| "Restore points did not answer.".to_string())
        });
    }
    if !st.helper_installed {
        return json!({ "ok": false, "error": "System protection helper is not installed yet." });
    }
    let cmd_s = cmd.to_string_lossy().into_owned();
    if !st.enabled {
        match safety::run(&[&cmd_s, "--configure", "enabled=true"], 120, false) {
            Ok(r) if r.code == 0 => {}
            Ok(r) => {
                let msg = if !r.stderr.trim().is_empty() {
                    r.stderr.trim().to_string()
                } else if !r.stdout.trim().is_empty() {
                    r.stdout.trim().to_string()
                } else {
                    "Could not enable system protection.".to_string()
                };
                return json!({ "ok": false, "error": msg });
            }
            Err(e) => return json!({ "ok": false, "error": e.0 }),
        }
    }
    let res = match safety::run(
        &[
            &cmd_s,
            "--create",
            "--type",
            "manual",
            "--reason",
            reason,
            "--json",
        ],
        600,
        false,
    ) {
        Ok(r) => r,
        Err(e) => return json!({ "ok": false, "error": e.0 }),
    };
    let j = last_json(&res.stdout);
    if res.code == 0
        && j.as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    {
        return json!({
            "ok": true,
            "id": j.as_ref().and_then(|v| v.get("id")).cloned().unwrap_or(Value::Null),
            "description": j.as_ref().and_then(|v| v.get("description")).and_then(|v| v.as_str()).unwrap_or(reason),
        });
    }
    let msg = j
        .as_ref()
        .and_then(|v| v.get("message"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let s = if !res.stderr.trim().is_empty() {
                res.stderr.trim()
            } else {
                res.stdout.trim()
            };
            if s.is_empty() {
                "Could not create restore point.".to_string()
            } else {
                s.to_string()
            }
        });
    json!({ "ok": false, "error": msg })
}
