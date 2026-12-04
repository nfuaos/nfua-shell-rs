//! Live MPRIS D-Bus discovery, metadata, and transport control via `zbus`
//! (lazy session-bus connection: zero idle threads or D-Bus traffic while hidden),
//! plus `$NFUA_OSD_MEDIA_STUB` for deterministic tests.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const OPATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

static SESSION_CONN: Mutex<Option<Connection>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaPlayer {
    #[serde(default)]
    pub bus: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub art: String,
    #[serde(default = "default_true")]
    pub can_prev: bool,
    #[serde(default = "default_true")]
    pub can_next: bool,
    #[serde(default = "default_true")]
    pub can_play: bool,
}

fn default_true() -> bool {
    true
}

pub fn stub_dir() -> Option<PathBuf> {
    env::var("NFUA_OSD_MEDIA_STUB")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// A hung MPRIS player must not freeze the single-threaded OSD: every call times out.
const METHOD_TIMEOUT: Duration = Duration::from_millis(1500);

fn session_conn() -> Option<Connection> {
    zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(METHOD_TIMEOUT)
        .build()
        .ok()
}

fn with_session_conn<T, F>(mut f: F) -> Option<T>
where
    F: FnMut(&Connection) -> zbus::Result<T>,
{
    let mut guard = SESSION_CONN.lock().ok()?;
    if guard.is_none() {
        *guard = session_conn();
    }
    let conn = guard.as_ref()?;
    match f(conn) {
        Ok(val) => Some(val),
        Err(_) => {
            // Reconnect once if bus dropped.
            *guard = session_conn();
            let conn2 = guard.as_ref()?;
            f(conn2).ok()
        }
    }
}

fn extract_string(v: &Value<'_>) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::Value(inner) => extract_string(inner),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(extract_string)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(", "))
            }
        }
        _ => None,
    }
}

fn extract_bool(v: &Value<'_>) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Value(inner) => extract_bool(inner),
        _ => None,
    }
}

fn extract_metadata(props: &HashMap<String, OwnedValue>) -> (String, String, String) {
    let Some(md_val) = props.get("Metadata") else {
        return (String::new(), String::new(), String::new());
    };
    let val: &Value<'_> = md_val;
    let dict = match val {
        Value::Dict(d) => d,
        Value::Value(inner) => match inner.as_ref() {
            Value::Dict(d) => d,
            _ => return (String::new(), String::new(), String::new()),
        },
        _ => return (String::new(), String::new(), String::new()),
    };
    let mut title = String::new();
    let mut artist = String::new();
    let mut art = String::new();
    for (k, v) in dict.iter() {
        let Some(key) = extract_string(k) else {
            continue;
        };
        match key.as_str() {
            "xesam:title" => title = extract_string(v).unwrap_or_default(),
            "xesam:artist" => artist = extract_string(v).unwrap_or_default(),
            "mpris:artUrl" => art = extract_string(v).unwrap_or_default(),
            _ => {}
        }
    }
    (title, artist, art)
}

fn fallback_player_name(bus: &str) -> String {
    let tail = bus.strip_prefix(PREFIX).unwrap_or(bus);
    let first = tail.split('.').next().unwrap_or(tail);
    let mut chars = first.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Enumerate active MPRIS players. When `everyone` is `false`, skips stopped players
/// and players without a title (matching `nfua-osd/media.py`).
pub fn players(everyone: bool) -> Vec<MediaPlayer> {
    if let Some(dir) = stub_dir() {
        let Ok(raw) = fs::read_to_string(dir.join("media.json")) else {
            return Vec::new();
        };
        let Ok(list) = serde_json::from_str::<Vec<MediaPlayer>>(&raw) else {
            return Vec::new();
        };
        return list
            .into_iter()
            .filter(|p| everyone || (p.status != "Stopped" && !p.title.is_empty()))
            .collect();
    }

    with_session_conn(|conn| {
        let reply = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )?;
        let names: Vec<String> = reply.body().deserialize()?;
        let mut out = Vec::new();

        for bus in names {
            if !bus.starts_with(PREFIX) {
                continue;
            }
            let Ok(props_msg) = conn.call_method(
                Some(bus.as_str()),
                OPATH,
                Some(PROPS_IFACE),
                "GetAll",
                &(PLAYER_IFACE,),
            ) else {
                continue;
            };
            let Ok(props) = props_msg.body().deserialize::<HashMap<String, OwnedValue>>() else {
                continue;
            };

            let status = props
                .get("PlaybackStatus")
                .and_then(|v| extract_string(v))
                .unwrap_or_else(|| "Stopped".into());
            let (title, artist, art) = extract_metadata(&props);
            if !everyone && (status == "Stopped" || title.is_empty()) {
                continue;
            }

            let ident = conn
                .call_method(
                    Some(bus.as_str()),
                    OPATH,
                    Some(PROPS_IFACE),
                    "Get",
                    &(ROOT_IFACE, "Identity"),
                )
                .ok()
                .and_then(|m| m.body().deserialize::<OwnedValue>().ok())
                .and_then(|v| extract_string(&v))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fallback_player_name(&bus));

            let can_prev = props
                .get("CanGoPrevious")
                .and_then(|v| extract_bool(v))
                .unwrap_or(false);
            let can_next = props
                .get("CanGoNext")
                .and_then(|v| extract_bool(v))
                .unwrap_or(false);
            let can_play = props
                .get("CanPlay")
                .and_then(|v| extract_bool(v))
                .unwrap_or(false)
                || props
                    .get("CanPause")
                    .and_then(|v| extract_bool(v))
                    .unwrap_or(false);

            out.push(MediaPlayer {
                bus,
                name: ident,
                status,
                title,
                artist,
                art,
                can_prev,
                can_next,
                can_play,
            });
        }

        Ok(out)
    })
    .unwrap_or_default()
}

/// Return the currently Playing (else Paused) player with a title, if any.
pub fn current() -> Option<MediaPlayer> {
    let mut eligible: Vec<MediaPlayer> = players(false)
        .into_iter()
        .filter(|p| matches!(p.status.as_str(), "Playing" | "Paused") && !p.title.is_empty())
        .collect();
    eligible.sort_by_key(|p| p.status != "Playing");
    eligible.into_iter().next()
}

/// Return the target player for media keys: `current()`, else any MPRIS player on the bus.
pub fn target() -> Option<MediaPlayer> {
    current().or_else(|| players(true).into_iter().next())
}

/// Send an MPRIS player command (`PlayPause`, `Previous`, `Next`, `Stop`, `Pause`, `Play`).
pub fn command(bus: &str, what: &str) -> bool {
    if !matches!(
        what,
        "PlayPause" | "Previous" | "Next" | "Stop" | "Pause" | "Play"
    ) {
        return false;
    }
    if let Some(dir) = stub_dir() {
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("actions.log"))
        {
            let _ = writeln!(f, "00:00:00 {what} {bus}");
            return true;
        }
        return false;
    }
    if !bus.starts_with(PREFIX) {
        return false;
    }
    with_session_conn(|conn| {
        conn.call_method(Some(bus), OPATH, Some(PLAYER_IFACE), what, &())?;
        Ok(())
    })
    .is_some()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve a `file://` artwork URL (with percent-decoding) to a local file path.
pub fn art_path(url: &str) -> Option<PathBuf> {
    let stripped = url.strip_prefix("file://")?;
    let decoded = percent_decode(stripped);
    let p = Path::new(&decoded);
    if p.is_file() {
        Some(p.to_path_buf())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_percent_decode_and_fallback_name() {
        assert_eq!(percent_decode("/tmp/my%20cover.png"), "/tmp/my cover.png");
        assert_eq!(
            fallback_player_name("org.mpris.MediaPlayer2.mpv.instance123"),
            "Mpv"
        );
    }
}
