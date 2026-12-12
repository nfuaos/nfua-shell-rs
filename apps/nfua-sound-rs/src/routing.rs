//! Remembered per-app output devices (`~/.config/nfua/sound/app-routing.json`).
//!
//! The file is one flat JSON object: normalized app key -> sink name. The Sound app writes it from
//! `Apps & Mixer`, the taskbar volume flyout from its output selector; this one module is compiled
//! into both (`#[path]` in the taskbar) so they always agree on keys and file format.
//!
//! Every function that talks to the sound server takes its link from the caller ([`MixerOps`]:
//! [`PactlOps`] with a `pactl` program or [`NativeOps`] with a native protocol client), so a test
//! can only ever reach the stand-in it passes in.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::pulse::{self, Proplist};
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
    key_from(|n| prop(stream, n))
}

/// [`app_key`] of a stream's native property list (the same keys `pactl` shows).
pub fn stream_key_props(props: &Proplist) -> String {
    key_from(|n| props.str(n))
}

fn key_from<'a>(get: impl Fn(&str) -> &'a str) -> String {
    let node = ["node.name", "media.name"].map(&get);
    app_key(
        get("application.process.binary"),
        get("application.name"),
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

/// A playback stream as routing sees it, whichever way it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRef {
    pub index: i64,
    /// [`app_key`] of the stream.
    pub key: String,
    /// Output it plays on now.
    pub sink: Option<i64>,
}

/// An output: index and name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkRef {
    pub index: i64,
    pub name: String,
}

/// `pactl -f json list sink-inputs` as [`StreamRef`]s.
pub fn json_streams(streams: &Value) -> Vec<StreamRef> {
    streams
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|st| {
            Some(StreamRef {
                index: st.get("index")?.as_i64()?,
                key: stream_key(st),
                sink: st.get("sink").and_then(Value::as_i64),
            })
        })
        .collect()
}

/// `pactl -f json list sinks` as [`SinkRef`]s.
pub fn json_sinks(sinks: &Value) -> Vec<SinkRef> {
    sinks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            Some(SinkRef {
                index: s.get("index")?.as_i64()?,
                name: s.get("name")?.as_str()?.to_string(),
            })
        })
        .collect()
}

/// Native sink-input records as [`StreamRef`]s.
pub fn native_streams(inputs: &[pulse::SinkInputInfo]) -> Vec<StreamRef> {
    inputs
        .iter()
        .map(|si| StreamRef {
            index: si.index as i64,
            key: stream_key_props(&si.props),
            sink: Some(si.sink as i64),
        })
        .collect()
}

/// Native sink records as [`SinkRef`]s.
pub fn native_sinks(sinks: &[pulse::SinkInfo]) -> Vec<SinkRef> {
    sinks
        .iter()
        .map(|s| SinkRef { index: s.index as i64, name: s.name.clone() })
        .collect()
}

/// Moves that put every stream on its remembered output. Streams already there and routes whose
/// sink does not exist right now (unplugged) need none. `only` limits it to one stream.
pub fn plan_refs(routes: &Routes, streams: &[StreamRef], sinks: &[SinkRef], only: Option<i64>) -> Vec<Move> {
    let mut out = Vec::new();
    for st in streams {
        if only.is_some_and(|o| o != st.index) {
            continue;
        }
        let Some(sink) = routes.get(&st.key) else {
            continue;
        };
        let Some(target) = sinks.iter().find(|s| &s.name == sink).map(|s| s.index) else {
            continue;
        };
        if st.sink != Some(target) {
            out.push(Move { index: st.index, sink: sink.clone() });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Links to the sound server
// ---------------------------------------------------------------------------

/// What routing needs from the sound server.
pub trait MixerOps {
    fn list_inputs(&mut self) -> Result<Vec<StreamRef>, String>;
    fn list_sinks(&mut self) -> Result<Vec<SinkRef>, String>;
    /// Move stream `index` to the sink named `sink` (or [`DEFAULT_SINK`]).
    fn move_input(&mut self, index: i64, sink: &str) -> Result<(), String>;
}

/// Through a `pactl` program (the real one or a test's stand-in).
pub struct PactlOps<'a>(pub &'a Path);

impl MixerOps for PactlOps<'_> {
    fn list_inputs(&mut self) -> Result<Vec<StreamRef>, String> {
        list(self.0, "sink-inputs").map(|v| json_streams(&v))
    }

    fn list_sinks(&mut self) -> Result<Vec<SinkRef>, String> {
        list(self.0, "sinks").map(|v| json_sinks(&v))
    }

    fn move_input(&mut self, index: i64, sink: &str) -> Result<(), String> {
        run(self.0, &["move-sink-input", &index.to_string(), sink]).map(|_| ())
    }
}

/// Through a native protocol connection.
pub struct NativeOps<'a>(pub &'a mut pulse::Client);

impl MixerOps for NativeOps<'_> {
    fn list_inputs(&mut self) -> Result<Vec<StreamRef>, String> {
        self.0.sink_inputs().map(|v| native_streams(&v)).map_err(|e| e.to_string())
    }

    fn list_sinks(&mut self) -> Result<Vec<SinkRef>, String> {
        self.0.sinks().map(|v| native_sinks(&v)).map_err(|e| e.to_string())
    }

    fn move_input(&mut self, index: i64, sink: &str) -> Result<(), String> {
        let index = u32::try_from(index).map_err(|_| "no such stream".to_string())?;
        self.0
            .act(pulse::Request::MoveSinkInput(index, pulse::Target::Name(sink.to_string())))
            .map_err(|e| e.to_string())
    }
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
pub fn reapply_with(ops: &mut dyn MixerOps, routes: &Routes, only: Option<i64>) -> usize {
    if routes.is_empty() {
        return 0;
    }
    let (Ok(streams), Ok(sinks)) = (ops.list_inputs(), ops.list_sinks()) else {
        return 0;
    };
    plan_refs(routes, &streams, &sinks, only)
        .iter()
        .filter(|m| ops.move_input(m.index, &m.sink).is_ok())
        .count()
}

/// [`reapply_with`] through `pactl`.
pub fn reapply(pactl: &Path, routes: &Routes, only: Option<i64>) -> usize {
    reapply_with(&mut PactlOps(pactl), routes, only)
}

/// Move every running stream of app `key` to `sink` (a sink name or [`DEFAULT_SINK`]).
pub fn move_app_with(ops: &mut dyn MixerOps, key: &str, sink: &str) -> Result<usize, String> {
    let streams = ops.list_inputs()?;
    let mut moved = 0;
    let mut failed = None;
    for st in streams.iter().filter(|st| st.key == key) {
        match ops.move_input(st.index, sink) {
            Ok(()) => moved += 1,
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        Some(e) if moved == 0 => Err(e),
        _ => Ok(moved),
    }
}

/// [`move_app_with`] through `pactl`.
pub fn move_app(pactl: &Path, key: &str, sink: &str) -> Result<usize, String> {
    move_app_with(&mut PactlOps(pactl), key, sink)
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
        let plan = |st: &Value, sk: &Value, only| plan_refs(&routes, &json_streams(st), &json_sinks(sk), only);
        assert_eq!(plan(&streams, &sinks(), None), want);
        assert_eq!(plan(&streams, &sinks(), Some(10)), want);
        assert!(plan(&streams, &sinks(), Some(13)).is_empty());
        assert!(plan(&Value::Null, &Value::Null, None).is_empty());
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

    #[test]
    fn native_ops_route_through_the_stand_in_server() {
        use nfua_common_rs::pulse::fake::{FakeServer, FakeState};
        let t = Tmp::new("native");
        let mut st = FakeState::typical();
        st.add_sink_input(10, "Voice", "voice-app", 1, 50);
        st.add_sink_input(11, "Browser", "browser", 1, 50);
        st.add_sink_input(12, "Browser", "browser", 1, 50);
        let srv = FakeServer::start(&t.0.join("native"), st).unwrap();
        let mut c = pulse::Client::connect(srv.path(), "t", "t").unwrap();
        let routes = Routes::from([("voice-app".into(), "hp".into())]);
        assert_eq!(reapply_with(&mut NativeOps(&mut c), &routes, None), 1);
        assert_eq!(reapply_with(&mut NativeOps(&mut c), &routes, None), 0, "already there");
        assert_eq!(move_app_with(&mut NativeOps(&mut c), "browser", DEFAULT_SINK), Ok(2));
        assert_eq!(
            srv.log(),
            ["move-sink-input 10 hp", "move-sink-input 11 @DEFAULT_SINK@", "move-sink-input 12 @DEFAULT_SINK@"]
        );
        assert_eq!(srv.state().sink_inputs[0].sink, 2);
        let props = Proplist::from_pairs(&[("application.process.binary", "/usr/bin/Game.exe")]);
        assert_eq!(stream_key_props(&props), "game.exe");
    }
}
