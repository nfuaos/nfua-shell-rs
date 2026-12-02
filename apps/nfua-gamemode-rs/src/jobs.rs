//! Background jobs paused while Game Mode is on (1:1 port of `jobs.py`).
//!
//! Covers:
//! - `timers`: chosen user timers (`systemctl --user stop/start`), only active ones
//! - `search`: Search daemon background indexing over its JSON-line Unix socket
//! - `qbittorrent`: running torrents via localhost-only Web API (v5 stop/start + v4 pause/resume)
//!
//! Strictly fenced in tests (`core::test_env()`): only reaches stand-ins explicitly named via
//! `NFUA_GAMEMODE_TIMERS_OK`, `NFUA_GAMEMODE_SEARCH_SOCKET`, `NFUA_GAMEMODE_QBT_URL`.

use serde_json::{json, Map, Value};
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::core;

pub const DEFAULT_QBT: &str = "http://127.0.0.1:8080";

fn systemctl(args: &[&str]) -> (i32, String) {
    match Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => (
            o.status.code().unwrap_or(1),
            String::from_utf8_lossy(&o.stdout).to_string(),
        ),
        Err(e) => (1, e.to_string()),
    }
}

pub fn timers_allowed() -> bool {
    !core::test_env() || env::var("NFUA_GAMEMODE_TIMERS_OK").as_deref() == Ok("1")
}

#[allow(dead_code)]
pub fn list_timers() -> Vec<Value> {
    if !timers_allowed() {
        return Vec::new();
    }
    let (rc, out) = systemctl(&["list-timers", "--all", "--no-pager", "--output=json"]);
    if rc != 0 {
        return Vec::new();
    }
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&out) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|it| {
            let unit = it.get("unit")?.as_str()?;
            if !unit.ends_with(".timer") {
                return None;
            }
            Some(json!({
                "unit": unit,
                "activates": it.get("activates").and_then(Value::as_str).unwrap_or(""),
                "next": it.get("next").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect()
}

pub fn pause_timers(names: &[String]) -> Vec<String> {
    let mut stopped = Vec::new();
    if !timers_allowed() {
        return stopped;
    }
    for n in names {
        let (rc, out) = systemctl(&["is-active", n]);
        if rc == 0 && out.trim() == "active" && systemctl(&["stop", n]).0 == 0 {
            stopped.push(n.clone());
        }
    }
    stopped
}

pub fn resume_timers(names: &[String]) {
    if !timers_allowed() {
        return;
    }
    for n in names {
        let _ = systemctl(&["start", n]);
    }
}

// ------------------------------------------------------------------ Search socket

fn search_socket_path() -> Option<PathBuf> {
    if let Ok(sock) = env::var("NFUA_GAMEMODE_SEARCH_SOCKET") {
        if !sock.is_empty() {
            return Some(PathBuf::from(sock));
        }
    }
    if core::test_env() {
        return None;
    }
    let rt = nfua_common_rs::paths::runtime_dir();
    let uid = nfua_common_rs::paths::real_uid();
    for cand in [
        rt.join("nfua").join("search").join("searchd.sock"),
        rt.join(format!("nfua-searchd-{uid}.sock")),
        rt.join("nfua-search.sock"),
    ] {
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

fn search_call(req: &Value) -> Option<Value> {
    let sock = search_socket_path()?;
    let mut stream = UnixStream::connect(&sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let line = format!("{}\n", serde_json::to_string(req).ok()?);
    stream.write_all(line.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).ok()?;
    serde_json::from_str(&resp).ok()
}

pub fn pause_search() -> bool {
    let Some(st) = search_call(&json!({"id": 1, "op": "status"})) else {
        return false;
    };
    if st
        .get("indexer")
        .and_then(|i| i.get("manual_pause"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    let Some(r) = search_call(&json!({"id": 2, "op": "pause", "on": true})) else {
        return false;
    };
    r.get("ok").and_then(Value::as_bool).unwrap_or(true)
}

pub fn resume_search() {
    let _ = search_call(&json!({"id": 3, "op": "pause", "on": false}));
}

// ------------------------------------------------------------------ qBittorrent localhost HTTP

fn parse_localhost_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
        let (h, tail) = inner.split_once(']')?;
        let p = tail
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(80);
        (h.to_string(), p)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), p.parse::<u16>().ok()?)
    } else {
        (hostport.to_string(), 80)
    };
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    Some((host, port, base_path))
}

pub fn qbt_url(settings: &Value) -> String {
    if core::test_env() {
        return env::var("NFUA_GAMEMODE_QBT_URL").unwrap_or_default();
    }
    let u = settings
        .get("jobs")
        .and_then(|j| j.get("qbt_url"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_QBT);
    if parse_localhost_url(u).is_some() {
        u.to_string()
    } else {
        String::new()
    }
}

fn http_request(url: &str, path: &str, post_body: Option<&str>) -> Option<(u16, String)> {
    let (host, port, base_path) = parse_localhost_url(url)?;
    let addr = if host == "::1" {
        format!("[::1]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut stream = TcpStream::connect(&addr).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let full_path = format!("{base_path}{path}");
    let req = if let Some(body) = post_body {
        format!(
            "POST {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nReferer: {url}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    } else {
        format!(
            "GET {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nReferer: {url}\r\nConnection: close\r\n\r\n"
        )
    };
    stream.write_all(req.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let raw = String::from_utf8_lossy(&buf);
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .unwrap_or((raw.as_ref(), ""));
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()?;
    Some((status, body.to_string()))
}

pub fn pause_qbt(settings: &Value) -> Vec<String> {
    let url = qbt_url(settings);
    if url.is_empty() {
        return Vec::new();
    }
    let mut running = Vec::new();
    for flt in ["running", "resumed"] {
        if let Some((200, body)) =
            http_request(&url, &format!("/api/v2/torrents/info?filter={flt}"), None)
        {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&body) {
                running = arr
                    .iter()
                    .filter_map(|t| t.get("hash").and_then(Value::as_str).map(String::from))
                    .collect();
                break;
            }
        }
    }
    if running.is_empty() {
        return Vec::new();
    }
    let body = format!("hashes={}", running.join("%7C"));
    match http_request(&url, "/api/v2/torrents/stop", Some(&body)) {
        Some((200, _)) => running,
        Some((404, _)) => match http_request(&url, "/api/v2/torrents/pause", Some(&body)) {
            Some((200, _)) => running,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

pub fn resume_qbt(settings: &Value, hashes: &[String]) {
    let url = qbt_url(settings);
    if url.is_empty() || hashes.is_empty() {
        return;
    }
    let body = format!("hashes={}", hashes.join("%7C"));
    if let Some((404, _)) = http_request(&url, "/api/v2/torrents/start", Some(&body)) {
        let _ = http_request(&url, "/api/v2/torrents/resume", Some(&body));
    }
}

pub fn pause_all(settings: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(j) = settings.get("jobs").and_then(Value::as_object) else {
        return out;
    };
    if let Some(arr) = j.get("timers").and_then(Value::as_array) {
        let names: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if !names.is_empty() {
            let stopped = pause_timers(&names);
            if !stopped.is_empty() {
                out.insert("timers".into(), json!(stopped));
            }
        }
    }
    if j.get("search").and_then(Value::as_bool).unwrap_or(false) && pause_search() {
        out.insert("search".into(), json!(true));
    }
    if j.get("qbittorrent").and_then(Value::as_bool).unwrap_or(false) {
        let hashes = pause_qbt(settings);
        if !hashes.is_empty() {
            out.insert("qbt".into(), json!(hashes));
        }
    }
    out
}

pub fn resume_all(paused: &Map<String, Value>, settings: &Value) {
    if let Some(arr) = paused.get("timers").and_then(Value::as_array) {
        let names: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if !names.is_empty() {
            resume_timers(&names);
        }
    }
    if paused.get("search").and_then(Value::as_bool).unwrap_or(false) {
        resume_search();
    }
    if let Some(arr) = paused.get("qbt").and_then(Value::as_array) {
        let hashes: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if !hashes.is_empty() {
            resume_qbt(settings, &hashes);
        }
    }
}
