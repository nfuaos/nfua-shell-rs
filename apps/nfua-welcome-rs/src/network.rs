//! Optional Step 0: Internet / Wi-Fi check and quick-connect through NetworkManager (`nmcli`).
//!
//! Mirrors `nfua_welcome/network.py`.

use crate::safety;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const NETWORK_APP: &str = "nfua-network";

const TECH_MARKERS: &[&str] = &[
    "802-11-",
    "802-1x",
    "nmcli",
    "dbus",
    "gdbus",
    ".psk",
    "property ",
    "usage:",
    " --",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiNetwork {
    pub in_use: bool,
    pub ssid: String,
    pub signal: i32,
    pub security: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkState {
    pub available: bool,
    pub online: Option<bool>,
    pub state: String,
    pub connectivity: String,
    pub wifi_available: bool,
    pub wifi_enabled: bool,
    pub networks: Vec<WifiNetwork>,
    pub network_app: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn is_secured_security(security: &str) -> bool {
    let sec = security.trim();
    !sec.is_empty() && !matches!(sec.to_ascii_lowercase().as_str(), "open" | "--" | "none")
}

pub fn translate_error(err: &str, ssid: &str) -> String {
    let target = if ssid.is_empty() {
        "this Wi-Fi network"
    } else {
        ssid
    };
    let raw = err.trim();
    if raw.is_empty() {
        return format!("Could not connect to {target}.");
    }
    let low = raw.to_ascii_lowercase();
    if low.contains("networkmanager is not running") {
        return "NetworkManager is not running.".to_string();
    }
    if low.contains("no network with ssid") || low.contains("could not be found") {
        return format!(
            "Could not find Wi-Fi network {target}. Make sure it is in range and try Refresh."
        );
    }
    if low.contains("wifi is disabled")
        || low.contains("wi-fi is disabled")
        || low.contains("radio is disabled")
    {
        return "Wi-Fi is turned off. Open Network Settings to turn it on.".to_string();
    }
    if low.contains("no wi-fi device")
        || low.contains("no wifi device")
        || low.contains("device is not managed")
        || low.contains("is not available")
    {
        return "No Wi-Fi adapter is available right now.".to_string();
    }
    if low.contains("ip configuration") {
        return format!(
            "Connected to {target}, but could not get an IP address. Check your router or try Network Settings."
        );
    }
    let auth_keys = [
        "802-11-wireless-security",
        "802-1x",
        "secrets were required",
        "no secrets",
        "wrong password",
        "incorrect password",
        "bad password",
        "invalid password",
        "authentication failed",
        "4-way handshake",
        "pre-shared key",
        "psk",
    ];
    if auth_keys.iter().any(|k| low.contains(k)) {
        return format!(
            "Incorrect Wi-Fi password for {target} (or a password is required). Check the password and try again."
        );
    }
    if low.contains("not authorized")
        || low.contains("permission denied")
        || low.contains("insufficient privileges")
    {
        return format!(
            "Permission was denied while connecting to {target}. Try Network Settings."
        );
    }
    if low.contains("timeout") || low.contains("timed out") || low.contains("no answer after") {
        return format!(
            "Connecting to {target} timed out. Check the signal or password and try again."
        );
    }
    if low.contains("connection activation failed") {
        return format!(
            "Could not connect to {target}. Check the password or open Network Settings."
        );
    }
    let first = raw.lines().next().unwrap_or("").trim();
    let clean = first
        .strip_prefix("Error:")
        .or_else(|| first.strip_prefix("error:"))
        .unwrap_or(first)
        .trim();
    let clean_low = clean.to_ascii_lowercase();
    if clean.is_empty() || TECH_MARKERS.iter().any(|m| clean_low.contains(m)) {
        return format!("Could not connect to {target}.");
    }
    clean.to_string()
}

pub fn split_terse(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut esc = false;
    for ch in line.chars() {
        if esc {
            cur.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == ':' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    out.push(cur);
    out
}

pub fn parse_networks(text: &str) -> Vec<WifiNetwork> {
    let mut best: HashMap<String, WifiNetwork> = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parts = split_terse(line);
        if parts.len() < 4 {
            continue;
        }
        let in_use = parts[0].trim() == "*";
        let ssid = parts[1].trim().to_string();
        if ssid.is_empty() {
            continue;
        }
        let signal: i32 = parts[2].trim().parse().unwrap_or(0);
        let security = {
            let s = parts[3].trim();
            if s.is_empty() {
                "Open".to_string()
            } else {
                s.to_string()
            }
        };
        let replace = match best.get(&ssid) {
            None => true,
            Some(prev) => {
                (in_use && !prev.in_use) || (in_use == prev.in_use && signal > prev.signal)
            }
        };
        if replace {
            best.insert(
                ssid.clone(),
                WifiNetwork {
                    in_use,
                    ssid,
                    signal,
                    security,
                },
            );
        }
    }
    let mut rows: Vec<WifiNetwork> = best.into_values().collect();
    rows.sort_by(|a, b| {
        b.in_use
            .cmp(&a.in_use)
            .then_with(|| b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.to_ascii_lowercase().cmp(&b.ssid.to_ascii_lowercase()))
    });
    rows
}

pub fn now(rescan: bool) -> NetworkState {
    let mut d = NetworkState {
        available: false,
        online: None,
        state: "unknown".to_string(),
        connectivity: "unknown".to_string(),
        wifi_available: false,
        wifi_enabled: false,
        networks: Vec::new(),
        network_app: safety::app_command(NETWORK_APP).is_some(),
        error: None,
    };
    let Ok(r) = safety::run(&["nmcli", "-t", "-f", "STATE,CONNECTIVITY", "general"], 10, true)
    else {
        d.error = Some("NetworkManager did not answer".to_string());
        return d;
    };
    if r.code != 0 {
        let msg = r.stderr.trim();
        let clean = msg
            .strip_prefix("Error:")
            .or_else(|| msg.strip_prefix("error:"))
            .unwrap_or(msg)
            .trim();
        d.error = Some(if clean.is_empty() {
            "NetworkManager did not answer".to_string()
        } else {
            clean.to_string()
        });
        return d;
    }
    let line = r
        .stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let parts = split_terse(line);
    let state = parts
        .first()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    let conn = parts
        .get(1)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    d.available = true;
    d.online = Some(conn == "full" || (conn == "unknown" && state == "connected"));
    d.state = state;
    d.connectivity = conn;

    if let Ok(rr) = safety::run(&["nmcli", "-t", "-f", "WIFI", "general"], 10, true) {
        if rr.code == 0 {
            d.wifi_enabled = rr.stdout.trim().eq_ignore_ascii_case("enabled");
        }
    }
    if let Ok(rd) = safety::run(&["nmcli", "-t", "-f", "DEVICE,TYPE,STATE", "device"], 10, true) {
        if rd.code == 0 {
            for dl in rd.stdout.lines() {
                let dp = split_terse(dl);
                if dp
                    .get(1)
                    .map(|s| s.trim().eq_ignore_ascii_case("wifi"))
                    .unwrap_or(false)
                {
                    d.wifi_available = true;
                    break;
                }
            }
        }
    }
    if d.wifi_available && d.wifi_enabled {
        if rescan {
            let _ = safety::run(&["nmcli", "dev", "wifi", "rescan"], 15, true);
        }
        if let Ok(rw) = safety::run(
            &[
                "nmcli",
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY",
                "dev",
                "wifi",
                "list",
            ],
            15,
            true,
        ) {
            if rw.code == 0 {
                d.networks = parse_networks(&rw.stdout);
            }
        }
    }
    d
}

/// The `nmcli` command for a Wi-Fi connect plus what goes on its stdin. A password is never
/// put on the command line (any local user can read `/proc/<pid>/cmdline`): `--ask` makes
/// nmcli read it at its own "Password:" prompt, which takes the line from the stdin pipe.
pub fn connect_command<'a>(ssid: &'a str, password: Option<&str>) -> (Vec<&'a str>, Option<String>) {
    match password.filter(|p| !p.is_empty()) {
        Some(pw) => (
            vec!["nmcli", "--ask", "dev", "wifi", "connect", ssid],
            Some(format!("{pw}\n")),
        ),
        None => (vec!["nmcli", "dev", "wifi", "connect", ssid], None),
    }
}

pub fn connect(ssid: &str, password: Option<&str>) -> Result<Value, String> {
    safety::require().map_err(|e| e.0)?;
    if ssid.is_empty() || ssid.contains('\0') || ssid.contains('\n') || ssid.contains('\r') {
        return Err("invalid network name".to_string());
    }
    let pw = password.filter(|p| !p.is_empty());
    if let Some(pw) = pw {
        if pw.contains('\0') || pw.contains('\n') || pw.contains('\r') {
            return Err("invalid password".to_string());
        }
    }
    let (argv, input) = connect_command(ssid, pw);
    let res = safety::run_with_input(&argv, input.as_deref().map(str::as_bytes), 30, false)
        .map_err(|e| e.0)?;
    if res.code != 0 {
        Ok(json!({
            "ok": false,
            "ssid": ssid,
            "error": translate_error(&res.stderr, ssid),
        }))
    } else {
        Ok(json!({ "ok": true, "ssid": ssid }))
    }
}

pub fn open_settings() -> Value {
    if let Err(e) = safety::require() {
        return json!({ "ok": false, "argv": Value::Null, "error": e.0 });
    }
    let Some(cmd) = safety::app_command(NETWORK_APP) else {
        return json!({ "ok": false, "argv": Value::Null, "error": "Network Settings is not installed." });
    };
    let argv = vec![
        cmd.to_string_lossy().into_owned(),
        "--page".to_string(),
        "wifi".to_string(),
    ];
    match safety::spawn_detached(&argv) {
        Ok(()) => json!({ "ok": true, "argv": argv }),
        Err(e) => json!({ "ok": false, "argv": argv, "error": e }),
    }
}
