//! Session proxy settings (`org.gnome.system.proxy` + `~/.config/environment.d/60-nfua-proxy.conf`).

use crate::consts as K;
use crate::gate;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

pub const ENV_FILE: &str = "60-nfua-proxy.conf";
const DEFAULT_IGNORE: &[&str] = &["localhost", "127.0.0.0/8", "::1"];
const LOCAL_IGNORE: &[&str] = &["*.local"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyConfig {
    pub mode: String, // "none" | "manual" | "auto"
    pub host: String,
    pub port: u16,
    pub script: String,
    pub bypass: Vec<String>,
    pub bypass_local: bool,
    pub gsettings: bool,
    pub env_file: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            mode: "none".to_string(),
            host: String::new(),
            port: 8080,
            script: String::new(),
            bypass: Vec::new(),
            bypass_local: false,
            gsettings: false,
            env_file: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyPlan {
    pub changes: Vec<(String, String, String)>,
    pub env_file: String,
    pub env_text: Option<String>,
    pub next_sign_in: bool,
}

pub fn env_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("environment.d")
}

pub fn env_path() -> PathBuf {
    env_dir().join(ENV_FILE)
}

fn backup_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Data)
        .join("nfua")
        .join(K::ID)
        .join("backup")
}

fn use_memory_gsettings() -> bool {
    env::var("NFUA_NETWORK_GSETTINGS")
        .map(|v| v == "memory")
        .unwrap_or(false)
}

fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    if use_memory_gsettings() || gate::in_harness() {
        return None;
    }
    let out = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn gsettings_set(schema: &str, key: &str, val: &str) -> Result<(), String> {
    if use_memory_gsettings() {
        return Ok(());
    }
    if gate::in_harness() {
        return Err("inside a test harness the real proxy settings are never changed".into());
    }
    let st = Command::new("gsettings")
        .args(["set", schema, key, val])
        .status()
        .map_err(|e| e.to_string())?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("gsettings set {schema} {key} failed"))
    }
}

/// A string as a GVariant text literal for `gsettings set`: `'...'` with `\\` and `'`
/// escaped, so a value can never break out of its quotes.
fn gv_str(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('\'');
    for c in v.chars() {
        if c == '\\' || c == '\'' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

fn strip_gsettings_str(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_gsettings_strv(s: &str) -> Vec<String> {
    let t = s.trim();
    let inner = t
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or("");
    if inner.trim().is_empty() {
        return Vec::new();
    }
    inner
        .split(',')
        .map(strip_gsettings_str)
        .filter(|x| !x.is_empty())
        .collect()
}

fn read_env_file() -> (Option<String>, Vec<(String, String)>) {
    let Ok(text) = fs::read_to_string(env_path()) else {
        return (None, Vec::new());
    };
    let mut vals = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            vals.push((
                k.trim().to_string(),
                v.trim().trim_matches('"').to_string(),
            ));
        }
    }
    (Some(text), vals)
}

pub fn read() -> ProxyConfig {
    let mut cfg = ProxyConfig::default();
    if let Some(mode_raw) = gsettings_get("org.gnome.system.proxy", "mode") {
        cfg.gsettings = true;
        let m = strip_gsettings_str(&mode_raw);
        if !m.is_empty() {
            cfg.mode = m;
        }
        if let Some(u) = gsettings_get("org.gnome.system.proxy", "autoconfig-url") {
            cfg.script = strip_gsettings_str(&u);
        }
        if let Some(h) = gsettings_get("org.gnome.system.proxy.http", "host") {
            cfg.host = strip_gsettings_str(&h);
        }
        if let Some(p) = gsettings_get("org.gnome.system.proxy.http", "port") {
            if let Ok(port) = p.trim().parse::<u16>() {
                if port > 0 {
                    cfg.port = port;
                }
            }
        }
        if let Some(ign_raw) = gsettings_get("org.gnome.system.proxy", "ignore-hosts") {
            let ign = parse_gsettings_strv(&ign_raw);
            cfg.bypass_local = LOCAL_IGNORE
                .iter()
                .all(|x| ign.iter().any(|item| item == x));
            cfg.bypass = ign
                .into_iter()
                .filter(|x| {
                    !DEFAULT_IGNORE.contains(&x.as_str()) && !LOCAL_IGNORE.contains(&x.as_str())
                })
                .collect();
        }
    }
    let (text, vals) = read_env_file();
    if text.is_some() {
        cfg.env_file = true;
        if !cfg.gsettings {
            if let Some((_, hp)) = vals.iter().find(|(k, _)| k == "http_proxy") {
                if let Some(rest) = hp
                    .strip_prefix("http://")
                    .or_else(|| hp.strip_prefix("https://"))
                {
                    let hostport = rest.trim_end_matches('/');
                    if let Some((h, p)) = hostport.rsplit_once(':') {
                        if let Ok(port) = p.parse::<u16>() {
                            cfg.mode = "manual".to_string();
                            cfg.host = h.trim_matches(|c| c == '[' || c == ']').to_string();
                            cfg.port = port;
                        }
                    }
                }
            }
        }
    }
    cfg
}

fn valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let clean = host.trim_end_matches('.');
    !clean.is_empty()
        && clean.split('.').all(|lbl| {
            !lbl.is_empty()
                && lbl.len() <= 63
                && !lbl.starts_with('-')
                && !lbl.ends_with('-')
                && lbl
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_bypass_entry(b: &str) -> bool {
    if b.is_empty() {
        return true;
    }
    if let Some((ip_part, pfx)) = b.split_once('/') {
        if IpAddr::from_str(ip_part).is_ok() && pfx.parse::<u8>().is_ok() {
            return true;
        }
    }
    if IpAddr::from_str(b).is_ok() {
        return true;
    }
    let body = b.strip_prefix("*.").unwrap_or(b);
    let (host, port_opt) = match body.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (h, Some(p)),
        _ => (body, None),
    };
    if let Some(p) = port_opt {
        if p.parse::<u16>().is_err() {
            return false;
        }
    }
    !host.is_empty()
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'*' | b'-'))
}

pub fn check(cfg: &ProxyConfig, port_raw: Option<&str>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if !matches!(cfg.mode.as_str(), "none" | "manual" | "auto") {
        out.push((
            "mode".into(),
            "Choose no proxy, a setup script or a proxy server.".into(),
        ));
        return out;
    }
    if cfg.mode == "auto" {
        let u = cfg.script.trim();
        let ok = (u.starts_with("http://") || u.starts_with("https://") || u.starts_with("file://"))
            && u.len() > 8
            && !u.chars().any(char::is_whitespace);
        if !ok {
            out.push((
                "script".into(),
                "The script address starts with http://, https:// or file:// (for example http://proxy.example/proxy.pac).".into(),
            ));
        }
    }
    if cfg.mode == "manual" {
        let h = cfg.host.trim();
        let clean = h.trim_matches(|c| c == '[' || c == ']');
        let ok = IpAddr::from_str(clean).is_ok() || valid_hostname(h);
        if h.is_empty() {
            out.push(("host".into(), "Enter the proxy server's address.".into()));
        } else if !ok {
            out.push((
                "host".into(),
                format!("{h} is not a valid server name or IP address (no http:// in front)."),
            ));
        }
        let port_ok = if let Some(raw) = port_raw {
            raw.trim()
                .parse::<u32>()
                .map(|p| (1..=65535).contains(&p))
                .unwrap_or(false)
        } else {
            cfg.port >= 1
        };
        if !port_ok {
            out.push((
                "port".into(),
                "The port is a number from 1 to 65535.".into(),
            ));
        }
    }
    for (i, b) in cfg.bypass.iter().enumerate() {
        let b = b.trim();
        if !b.is_empty() && !valid_bypass_entry(b) {
            out.push((
                format!("bypass{i}"),
                format!("{b} is not an address, a name or a pattern like *.example.com."),
            ));
        }
    }
    out
}

fn ignore_list(cfg: &ProxyConfig) -> Vec<String> {
    let mut ign: Vec<String> = DEFAULT_IGNORE.iter().map(|s| (*s).to_string()).collect();
    if cfg.bypass_local {
        for x in LOCAL_IGNORE {
            ign.push((*x).to_string());
        }
    }
    for b in &cfg.bypass {
        let t = b.trim();
        if !t.is_empty() && !ign.iter().any(|x| x == t) {
            ign.push(t.to_string());
        }
    }
    ign
}

pub fn env_text(cfg: &ProxyConfig) -> Option<String> {
    if cfg.mode != "manual" {
        return None;
    }
    let mut host = cfg.host.trim().to_string();
    let clean = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(IpAddr::V6(_)) = IpAddr::from_str(clean) {
        host = format!("[{clean}]");
    }
    let url = format!("http://{host}:{}/", cfg.port);
    let no: Vec<String> = ignore_list(cfg)
        .into_iter()
        .map(|x| {
            if let Some(rest) = x.strip_prefix("*.") {
                format!(".{rest}")
            } else {
                x
            }
        })
        .collect();
    let no_str = no.join(",");
    let mut lines = vec![format!(
        "# Network Settings (proxy): written by nfua-{}; edit it there. Read at sign-in.",
        K::ID
    )];
    for k in ["http_proxy", "https_proxy", "ftp_proxy"] {
        lines.push(format!("{k}={url}"));
        lines.push(format!("{}={url}", k.to_ascii_uppercase()));
    }
    lines.push(format!("no_proxy={no_str}"));
    lines.push(format!("NO_PROXY={no_str}"));
    Some(lines.join("\n") + "\n")
}

pub fn plan(cfg: &ProxyConfig) -> ProxyPlan {
    let now = read();
    let (old_text, _) = read_env_file();
    let new_text = env_text(cfg);
    let mut changes = Vec::new();
    fn mode_word(m: &str) -> &str {
        match m {
            "none" => "off",
            "manual" => "proxy server",
            "auto" => "setup script",
            other => other,
        }
    }
    if now.mode != cfg.mode {
        changes.push((
            "Proxy".into(),
            mode_word(&now.mode).into(),
            mode_word(&cfg.mode).into(),
        ));
    }
    if cfg.mode == "manual" && (now.host.as_str(), now.port) != (cfg.host.trim(), cfg.port) {
        changes.push((
            "Proxy server".into(),
            if now.host.is_empty() {
                "(none)".into()
            } else {
                format!("{}:{}", now.host, now.port)
            },
            format!("{}:{}", cfg.host.trim(), cfg.port),
        ));
    }
    if cfg.mode == "auto" && now.script != cfg.script.trim() {
        changes.push((
            "Setup script".into(),
            if now.script.is_empty() {
                "(none)".into()
            } else {
                now.script.clone()
            },
            cfg.script.trim().to_string(),
        ));
    }
    let mut old_b = now.bypass.clone();
    old_b.sort();
    let mut new_b: Vec<String> = cfg
        .bypass
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    new_b.sort();
    if old_b != new_b || now.bypass_local != cfg.bypass_local {
        changes.push((
            "Addresses without the proxy".into(),
            if now.bypass.is_empty() {
                "(none)".into()
            } else {
                now.bypass.join(", ")
            },
            if new_b.is_empty() {
                "(none)".into()
            } else {
                new_b.join(", ")
            },
        ));
    }
    let next_sign_in = old_text != new_text;
    if next_sign_in {
        changes.push((
            format!("Sign-in variables ({ENV_FILE})"),
            if old_text.is_some() {
                "present".into()
            } else {
                "none".into()
            },
            if new_text.is_some() {
                "written".into()
            } else {
                "removed".into()
            },
        ));
    }
    ProxyPlan {
        changes,
        env_file: env_path().to_string_lossy().to_string(),
        env_text: new_text,
        next_sign_in,
    }
}

pub fn write(cfg: &ProxyConfig) -> Result<PathBuf, String> {
    if let Some(why) = gate::gate() {
        return Err(why);
    }
    if gate::in_harness() && !use_memory_gsettings() {
        return Err("inside a test harness the real proxy settings are never changed".into());
    }
    let probs = check(cfg, None);
    if let Some((_, msg)) = probs.first() {
        return Err(msg.clone());
    }
    let bdir = backup_dir();
    let _ = fs::create_dir_all(&bdir);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let bpath = bdir.join(format!("proxy-{ts}.json"));
    let prev = read();
    let (prev_env, _) = read_env_file();
    let snap = serde_json::json!({
        "time": ts,
        "config": prev,
        "env": prev_env,
    });
    let _ = fs::write(&bpath, serde_json::to_string_pretty(&snap).unwrap_or_default());

    // Apply gsettings
    if !use_memory_gsettings() {
        let _ = gsettings_set("org.gnome.system.proxy", "mode", &gv_str(&cfg.mode));
        let script_val = if cfg.mode == "auto" {
            cfg.script.trim()
        } else {
            ""
        };
        let _ = gsettings_set(
            "org.gnome.system.proxy",
            "autoconfig-url",
            &gv_str(script_val),
        );
        let ign = ignore_list(cfg)
            .into_iter()
            .map(|x| gv_str(&x))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = gsettings_set("org.gnome.system.proxy", "ignore-hosts", &format!("[{ign}]"));
        let host = if cfg.mode == "manual" {
            cfg.host.trim()
        } else {
            ""
        };
        let port = if cfg.mode == "manual" { cfg.port } else { 0 };
        for sub in ["http", "https", "ftp"] {
            let s = format!("org.gnome.system.proxy.{sub}");
            let _ = gsettings_set(&s, "host", &gv_str(host));
            let _ = gsettings_set(&s, "port", &port.to_string());
        }
        let _ = gsettings_set(
            "org.gnome.system.proxy.http",
            "enabled",
            if cfg.mode == "manual" {
                "true"
            } else {
                "false"
            },
        );
    }

    apply_env(env_text(cfg).as_deref())?;
    Ok(bpath)
}

fn apply_env(text: Option<&str>) -> Result<(), String> {
    let p = env_path();
    match text {
        None => {
            let _ = fs::remove_file(&p);
            Ok(())
        }
        Some(body) => {
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let tmp = p.with_extension("conf.tmp");
            fs::write(&tmp, body).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &p).map_err(|e| e.to_string())
        }
    }
}

pub fn backups() -> Vec<(PathBuf, u64)> {
    let d = backup_dir();
    let Ok(rd) = fs::read_dir(&d) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            if name.starts_with("proxy-") && name.ends_with(".json") {
                let mtime = ent
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                out.push((p, mtime));
            }
        }
    }
    out.sort_by_key(|item| std::cmp::Reverse(item.1));
    out
}

pub fn undo(path: &Path) -> Result<(), String> {
    if let Some(why) = gate::gate() {
        return Err(why);
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let val: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if let Some(cfg_v) = val.get("config") {
        if let Ok(cfg) = serde_json::from_value::<ProxyConfig>(cfg_v.clone()) {
            let _ = write(&cfg)?;
        }
    }
    apply_env(val.get("env").and_then(|v| v.as_str()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gv_str_never_breaks_out_of_quotes() {
        assert_eq!(gv_str("manual"), "'manual'");
        assert_eq!(gv_str(""), "''");
        assert_eq!(gv_str("http://x/a'b"), r"'http://x/a\'b'");
        assert_eq!(gv_str(r"c:\p"), r"'c:\\p'");
        // A crafted script URL stays one string literal.
        let v = gv_str("http://x/'] + ['y");
        assert!(v.starts_with('\'') && v.ends_with('\''));
        assert_eq!(v.matches("\\'").count(), 2);
    }

    #[test]
    fn test_proxy_check_rejects_malformed_input() {
        let manual = |host: &str| ProxyConfig {
            mode: "manual".into(),
            host: host.into(),
            port: 8080,
            ..Default::default()
        };
        assert!(!check(&manual("bad host"), Some("8080")).is_empty());
        assert!(!check(&manual("x'y"), Some("8080")).is_empty());
        assert!(!check(&manual(&"a".repeat(300)), Some("8080")).is_empty());
        assert!(!check(&manual("proxy.example"), Some("0")).is_empty());
        assert!(!check(&manual("proxy.example"), Some("99999")).is_empty());
        assert!(!check(&manual("proxy.example"), Some("")).is_empty());
        let bogus = ProxyConfig {
            mode: "../../etc".into(),
            ..Default::default()
        };
        assert_eq!(check(&bogus, None).len(), 1);
        let auto = ProxyConfig {
            mode: "auto".into(),
            script: "javascript:alert(1)".into(),
            ..Default::default()
        };
        assert!(!check(&auto, None).is_empty());
        let mut bp = manual("proxy.example");
        bp.bypass = vec!["ok.example".into(), "x;rm -rf".into()];
        assert_eq!(check(&bp, Some("8080")).len(), 1);
    }

    #[test]
    fn test_proxy_check_and_env_text() {
        let mut cfg = ProxyConfig {
            mode: "manual".into(),
            host: "proxy.example".into(),
            port: 3128,
            bypass: vec!["*.intra.example".into(), "192.0.2.0/24".into()],
            bypass_local: true,
            ..Default::default()
        };
        assert!(check(&cfg, Some("3128")).is_empty());
        let txt = env_text(&cfg).unwrap();
        assert!(txt.contains("http_proxy=http://proxy.example:3128/"));
        assert!(txt.contains("NO_PROXY="));
        assert!(txt.contains(".intra.example"));

        cfg.mode = "auto".into();
        cfg.script = "not-a-url".into();
        assert!(!check(&cfg, None).is_empty());
        cfg.script = "http://proxy.example/proxy.pac".into();
        assert!(check(&cfg, None).is_empty());
    }
}
