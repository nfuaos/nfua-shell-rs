//! Remembered per-app output devices (`~/.config/nfua/sound/app-routing.json`).
//!
//! The file is one flat JSON object: normalized app key -> sink name. The Sound app writes it from
//! `Apps & Mixer`, the taskbar volume flyout from its output selector; this one module is compiled
//! into both (`#[path]` in the taskbar) so they always agree on keys and file format.
//!
//! Every function that talks to the sound server takes the `pactl` program from its caller, so a
//! test can only ever reach the stand-in it passes in.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{Map, Value};

/// `pactl`'s name for whatever output is the default one.
pub const DEFAULT_SINK: &str = "@DEFAULT_SINK@";

/// App key -> sink name.
pub type Routes = BTreeMap<String, String>;

/// Runtimes that host many different apps: their binary name says nothing about the app.
const HOST_BINARIES: &[&str] = &[
    "bash", "dotnet", "electron", "gjs", "java", "mono", "node", "perl", "python", "ruby", "sh",
    "wine", "wine64", "wine-preloader", "wine64-preloader",
];

// ---------------------------------------------------------------------------
// App keys
// ---------------------------------------------------------------------------

/// Whether `binary` is a shared runtime (interpreter, compatibility layer) and not an app itself.
pub fn is_host_binary(binary: &str) -> bool {
    let b = binary.trim().to_lowercase();
    HOST_BINARIES.contains(&b.as_str())
        || b.strip_prefix("python")
            .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// Stable key of an app across restarts: its binary's file name, or its name when the binary is
/// missing or a shared runtime. Always lower case; empty when the stream names no app at all.
pub fn app_key(binary: &str, app_name: &str, node_name: &str) -> String {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let base = binary.trim().trim_end_matches(" (deleted)");
    let bin = norm(base.rsplit('/').next().unwrap_or(base));
    if !bin.is_empty() && !is_host_binary(&bin) {
        return bin;
    }
    [norm(app_name), norm(node_name), bin]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// String property of a sink-input's JSON (`""` when missing).
pub fn prop<'a>(stream: &'a Value, name: &str) -> &'a str {
    stream
        .get("properties")
        .and_then(|p| p.get(name))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// [`app_key`] of one entry of `pactl -f json list sink-inputs`.
pub fn stream_key(stream: &Value) -> String {
    let node = ["node.name", "media.name"].map(|n| prop(stream, n));
    app_key(
        prop(stream, "application.process.binary"),
        prop(stream, "application.name"),
        if node[0].is_empty() { node[1] } else { node[0] },
    )
}

// ---------------------------------------------------------------------------
// Remembered routes file
// ---------------------------------------------------------------------------

/// `app-routing.json` next to the Sound app's settings (`NFUA_SOUND_CONFIG` moves both).
pub fn routes_path() -> PathBuf {
    env::var_os("NFUA_SOUND_CONFIG")
        .filter(|v| !v.is_empty())
        .and_then(|v| PathBuf::from(v).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join("nfua").join("sound"))
        .join("app-routing.json")
}

/// Remembered routes; a missing or unreadable file means none.
pub fn load(path: &Path) -> Routes {
    config::read(path)
        .into_iter()
        .filter_map(|(k, v)| match v {
            Value::String(s) if !k.is_empty() && !s.is_empty() => Some((k, s)),
            _ => None,
        })
        .collect()
}

/// Remember `sink` for `key`, or forget the route with `None`.
///
/// Not `config::merge_write`: it splits keys at dots, and app keys contain dots (`game.exe`).
pub fn remember(path: &Path, key: &str, sink: Option<&str>) -> io::Result<()> {
    if key.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "this stream names no app"));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(format!("{}.lock", path.display()))?;
    // SAFETY: `lock` is an open file descriptor until the end of this function.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut data: Map<String, Value> = match config::read_checked(path) {
        Ok(d) => d,
        Err(_) => {
            fs::rename(path, format!("{}.broken", path.display()))?;
            Map::new()
        }
    };
    match sink {
        Some(s) => data.insert(key.to_string(), Value::String(s.to_string())),
        None => data.remove(key),
    };
    config::atomic_write_json(path, &data)
}

// ---------------------------------------------------------------------------
// Applying routes
// ---------------------------------------------------------------------------

/// One `pactl move-sink-input`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    pub index: i64,
    pub sink: String,
}

/// Moves that put every stream on its remembered output. Streams already there and routes whose
/// sink does not exist right now (unplugged) need none. `only` limits it to one stream.
pub fn plan(routes: &Routes, streams: &Value, sinks: &Value, only: Option<i64>) -> Vec<Move> {
    let sink_index = |name: &str| {
        sinks
            .as_array()?
            .iter()
            .find(|s| s.get("name").and_then(Value::as_str) == Some(name))?
            .get("index")?
            .as_i64()
    };
    let mut out = Vec::new();
    for st in streams.as_array().into_iter().flatten() {
        let Some(index) = st.get("index").and_then(Value::as_i64) else {
            continue;
        };
        if only.is_some_and(|o| o != index) {
            continue;
        }
        let Some(sink) = routes.get(&stream_key(st)) else {
            continue;
        };
        let Some(target) = sink_index(sink) else {
            continue;
        };
        if st.get("sink").and_then(Value::as_i64) != Some(target) {
            out.push(Move { index, sink: sink.clone() });
        }
    }
    out
}

/// Run `pactl` (C locale) and return what it printed.
pub fn run(pactl: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(pactl)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("the sound server does not answer ({e})"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "the sound server refused it ({})",
            err.trim().lines().last().unwrap_or("no reason given")
        ));
    }
    Ok(out.stdout)
}

/// `pactl -f json list <what>`.
pub fn list(pactl: &Path, what: &str) -> Result<Value, String> {
    serde_json::from_slice(&run(pactl, &["-f", "json", "list", what])?)
        .map_err(|_| format!("pactl list {what} gave no JSON"))
}

/// Put running streams on their remembered outputs; returns how many were moved. A stream that
/// ended meanwhile or may not be moved is skipped.
pub fn reapply(pactl: &Path, routes: &Routes, only: Option<i64>) -> usize {
    if routes.is_empty() {
        return 0;
    }
    let (Ok(streams), Ok(sinks)) = (list(pactl, "sink-inputs"), list(pactl, "sinks")) else {
        return 0;
    };
    plan(routes, &streams, &sinks, only)
        .iter()
        .filter(|m| run(pactl, &["move-sink-input", &m.index.to_string(), &m.sink]).is_ok())
        .count()
}

/// Move every running stream of app `key` to `sink` (a sink name or [`DEFAULT_SINK`]).
pub fn move_app(pactl: &Path, key: &str, sink: &str) -> Result<usize, String> {
    let streams = list(pactl, "sink-inputs")?;
    let mut moved = 0;
    let mut failed = None;
    for st in streams.as_array().into_iter().flatten() {
        let Some(index) = st.get("index").and_then(Value::as_i64) else {
            continue;
        };
        if stream_key(st) != key {
            continue;
        }
        match run(pactl, &["move-sink-input", &index.to_string(), sink]) {
            Ok(_) => moved += 1,
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        Some(e) if moved == 0 => Err(e),
        _ => Ok(moved),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = env::temp_dir().join(format!("nfua-routing-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stream(index: i64, sink: i64, binary: &str, name: &str) -> Value {
        json!({"index": index, "sink": sink, "properties": {
            "application.process.binary": binary, "application.name": name}})
    }

    fn sinks() -> Value {
        json!([{"index": 1, "name": "speakers"}, {"index": 2, "name": "headphones"}])
    }

    fn stand_in(dir: &Path) -> PathBuf {
        fs::write(
            dir.join("streams.json"),
            json!([
                stream(10, 1, "voice-app", "Voice"),
                stream(11, 1, "browser", "Browser"),
                stream(12, 1, "browser", "Browser")
            ])
            .to_string(),
        )
        .unwrap();
        fs::write(dir.join("sinks.json"), sinks().to_string()).unwrap();
        let exe = dir.join("pactl");
        fs::write(
            &exe,
            format!(
                "#!/bin/sh\nD='{}'\ncase \"$*\" in\n  *'list sink-inputs') cat \"$D/streams.json\";;\n  *'list sinks') cat \"$D/sinks.json\";;\n  *) echo \"$*\" >> \"$D/calls\";;\nesac\n",
                dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        exe
    }

    #[test]
    fn app_keys_are_stable_and_skip_shared_runtimes() {
        assert_eq!(app_key("/opt/x/Voice-App (deleted)", "ignored", ""), "voice-app");
        assert_eq!(app_key("python3.14", "My  Player", ""), "my player");
        assert_eq!(app_key("wine64-preloader", "game.exe", ""), "game.exe");
        assert_eq!(app_key("", "", "node-1"), "node-1");
        assert_eq!(app_key("python3", "", ""), "python3");
        assert_eq!(app_key("pythonista", "x", ""), "pythonista");
        assert_eq!(app_key("", " ", ""), "");
    }

    #[test]
    fn routes_file_round_trip_keeps_dots_and_recovers_from_damage() {
        let t = Tmp::new("file");
        let f = t.0.join("sub/app-routing.json");
        assert!(load(&f).is_empty());
        remember(&f, "game.exe", Some("headphones")).unwrap();
        remember(&f, "browser", Some("speakers")).unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(raw, json!({"game.exe": "headphones", "browser": "speakers"}));
        remember(&f, "game.exe", None).unwrap();
        assert_eq!(load(&f), Routes::from([("browser".into(), "speakers".into())]));
        assert!(remember(&f, "", Some("speakers")).is_err());

        fs::write(&f, "{broken").unwrap();
        assert!(load(&f).is_empty());
        remember(&f, "browser", Some("headphones")).unwrap();
        assert_eq!(load(&f)["browser"], "headphones");
        assert!(t.0.join("sub/app-routing.json.broken").is_file());
    }

    #[test]
    fn plan_skips_missing_sinks_and_streams_already_there() {
        let streams = json!([
            stream(10, 1, "voice-app", ""),
            stream(11, 2, "voice-app", ""),
            stream(12, 1, "browser", ""),
            stream(13, 1, "other", "")
        ]);
        let routes = Routes::from([
            ("voice-app".into(), "headphones".into()),
            ("browser".into(), "unplugged".into()),
        ]);
        let want = vec![Move { index: 10, sink: "headphones".into() }];
        assert_eq!(plan(&routes, &streams, &sinks(), None), want);
        assert_eq!(plan(&routes, &streams, &sinks(), Some(10)), want);
        assert!(plan(&routes, &streams, &sinks(), Some(13)).is_empty());
        assert!(plan(&routes, &Value::Null, &Value::Null, None).is_empty());
    }

    #[test]
    fn reapply_and_move_app_call_only_the_given_pactl() {
        let t = Tmp::new("apply");
        let exe = stand_in(&t.0);
        let calls = || fs::read_to_string(t.0.join("calls")).unwrap_or_default();

        assert_eq!(reapply(&exe, &Routes::new(), None), 0);
        let gone = Routes::from([("browser".into(), "unplugged".into())]);
        assert_eq!(reapply(&exe, &gone, None), 0);
        assert_eq!(calls(), "");

        let routes = Routes::from([("voice-app".into(), "headphones".into())]);
        assert_eq!(reapply(&exe, &routes, None), 1);
        assert_eq!(move_app(&exe, "browser", DEFAULT_SINK), Ok(2));
        assert_eq!(
            calls(),
            "move-sink-input 10 headphones\nmove-sink-input 11 @DEFAULT_SINK@\nmove-sink-input 12 @DEFAULT_SINK@\n"
        );
        assert!(move_app(Path::new("/nonexistent/pactl"), "browser", "speakers").is_err());
    }
}
