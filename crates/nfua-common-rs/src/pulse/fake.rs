//! A small stand-in sound server for tests: speaks enough of the Pulse native protocol for the
//! mixers, keeps an in-memory model, logs every request in `pactl`-like words and sends
//! subscription events for what changed. Tests point a mixer at it through its stand-in
//! variable (`NFUA_TASKBAR_PULSE`, `NFUA_SOUND_PULSE`), never at the real server.

use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use super::info::{
    put_device, put_server_info, put_sink_input, put_source_output, ServerInfo, SinkInfo,
    SinkInputInfo, SourceInfo, SourceOutputInfo,
};
use super::model::{pct_of, Vol};
use super::wire::{cmd, FrameBuf, Proplist, SampleSpec, TagReader, TagWriter, NO_INDEX, VOLUME_NORM};

/// A private (0700) directory with an unpredictable name under the temp dir, removed on drop.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new(tag: &str) -> io::Result<Self> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let tag: String = tag.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        let tmpl = std::env::temp_dir().join(format!("nfua-pulse-{tag}-XXXXXX"));
        let mut raw = std::ffi::CString::new(tmpl.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?
            .into_bytes_with_nul();
        // SAFETY: `raw` is a writable NUL-terminated template ending in `XXXXXX`.
        if unsafe { libc::mkdtemp(raw.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        raw.pop();
        Ok(Self(PathBuf::from(std::ffi::OsString::from_vec(raw))))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The server's model.
#[derive(Debug, Clone, Default)]
pub struct FakeState {
    pub server: ServerInfo,
    pub sinks: Vec<SinkInfo>,
    pub sources: Vec<SourceInfo>,
    pub sink_inputs: Vec<SinkInputInfo>,
    pub source_outputs: Vec<SourceOutputInfo>,
    /// Every request after the handshake, e.g. `set-sink-volume spk 50%`.
    pub log: Vec<String>,
}

fn stereo() -> (SampleSpec, Vec<u8>) {
    (SampleSpec { format: 5, channels: 2, rate: 48000 }, vec![1, 2])
}

impl FakeState {
    /// Two outputs (`spk` default, `hp`), their monitors and one microphone (`mic`, default).
    pub fn typical() -> Self {
        let mut s = Self {
            server: ServerInfo {
                package_name: "stand-in".into(),
                package_version: "15.0.0".into(),
                default_sink: "spk".into(),
                default_source: "mic".into(),
                sample_spec: stereo().0,
                channel_map: stereo().1,
                ..Default::default()
            },
            ..Default::default()
        };
        s.add_sink(1, "spk", "Speakers", 60);
        s.add_sink(2, "hp", "Headphones", 40);
        s.add_source(3, "mic", "USB Microphone", 100, None);
        s.add_source(4, "spk.monitor", "Monitor of Speakers", 100, Some(1));
        s
    }

    pub fn add_sink(&mut self, index: u32, name: &str, desc: &str, pct: u16) {
        let (spec, map) = stereo();
        self.sinks.push(SinkInfo {
            index,
            name: name.into(),
            description: desc.into(),
            sample_spec: spec,
            channel_map: map,
            volume: Vol::flat(2, pct).0,
            monitor_index: NO_INDEX,
            monitor_name: format!("{name}.monitor"),
            base_volume: VOLUME_NORM,
            props: Proplist::from_pairs(&[("media.class", "Audio/Sink"), ("node.name", name)]),
            ..Default::default()
        });
    }

    pub fn add_source(&mut self, index: u32, name: &str, desc: &str, pct: u16, monitor_of: Option<u32>) {
        let (spec, map) = stereo();
        self.sources.push(SourceInfo {
            index,
            name: name.into(),
            description: desc.into(),
            sample_spec: spec,
            channel_map: map,
            volume: Vol::flat(2, pct).0,
            monitor_index: monitor_of.unwrap_or(NO_INDEX),
            base_volume: VOLUME_NORM,
            props: Proplist::from_pairs(&[(
                "device.class",
                if monitor_of.is_some() { "monitor" } else { "sound" },
            )]),
            ..Default::default()
        });
    }

    /// A playback stream of `app` (binary name `bin`) on sink `sink`.
    pub fn add_sink_input(&mut self, index: u32, app: &str, bin: &str, sink: u32, pct: u16) {
        let (spec, map) = stereo();
        self.sink_inputs.push(SinkInputInfo {
            index,
            name: "playback".into(),
            sink,
            sample_spec: spec,
            channel_map: map,
            volume: Vol::flat(2, pct).0,
            has_volume: true,
            volume_writable: true,
            props: Proplist::from_pairs(&[
                ("application.name", app),
                ("application.process.binary", bin),
                ("media.name", "playback"),
            ]),
            ..Default::default()
        });
    }

    /// A recording stream of `app` on source `source`.
    pub fn add_source_output(&mut self, index: u32, app: &str, bin: &str, source: u32, pct: u16) {
        let (spec, map) = stereo();
        self.source_outputs.push(SourceOutputInfo {
            index,
            name: "capture".into(),
            source,
            sample_spec: spec,
            channel_map: map,
            volume: Vol::flat(2, pct).0,
            has_volume: true,
            volume_writable: true,
            props: Proplist::from_pairs(&[
                ("application.name", app),
                ("application.process.binary", bin),
                ("media.name", "capture"),
            ]),
            ..Default::default()
        });
    }

    fn sink_mut(&mut self, idx: u32, name: Option<&str>) -> Option<&mut SinkInfo> {
        let name = resolve_default(name, &self.server.default_sink);
        self.sinks
            .iter_mut()
            .find(|s| if idx != NO_INDEX { s.index == idx } else { Some(s.name.as_str()) == name.as_deref() })
    }

    fn source_mut(&mut self, idx: u32, name: Option<&str>) -> Option<&mut SourceInfo> {
        let name = resolve_default(name, &self.server.default_source);
        self.sources
            .iter_mut()
            .find(|s| if idx != NO_INDEX { s.index == idx } else { Some(s.name.as_str()) == name.as_deref() })
    }
}

fn resolve_default(name: Option<&str>, default: &str) -> Option<String> {
    name.map(|n| if n.starts_with("@DEFAULT_") { default.to_string() } else { n.to_string() })
}

struct Peer {
    mask: Arc<AtomicU32>,
    out: UnixStream,
}

struct Shared {
    state: Mutex<FakeState>,
    peers: Mutex<Vec<Peer>>,
    stop: AtomicBool,
    /// Hang up on new clients right away (a server starting up, the socket already in place).
    refuse: AtomicBool,
}

/// A running stand-in server; stops and removes its socket on drop.
pub struct FakeServer {
    path: PathBuf,
    shared: Arc<Shared>,
    /// The listening socket, shut down on drop to wake `accept`.
    listener: UnixListener,
    accept: Option<JoinHandle<()>>,
}

impl FakeServer {
    /// Listen on `path` with `state`.
    pub fn start(path: &Path, state: FakeState) -> io::Result<Self> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        let wake = listener.try_clone()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            peers: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
        });
        let sh = Arc::clone(&shared);
        let accept = thread::Builder::new().name("fake-pulse".into()).spawn(move || {
            for conn in listener.incoming() {
                if sh.stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                if sh.refuse.load(Ordering::SeqCst) {
                    let _ = conn.shutdown(std::net::Shutdown::Both);
                    continue;
                }
                let sh2 = Arc::clone(&sh);
                let _ = thread::Builder::new()
                    .name("fake-pulse-conn".into())
                    .spawn(move || serve(conn, &sh2));
            }
        })?;
        Ok(Self { path: path.to_path_buf(), shared, listener: wake, accept: Some(accept) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The model, to read or change it.
    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The request log so far.
    pub fn log(&self) -> Vec<String> {
        self.state().log.clone()
    }

    pub fn clear_log(&self) {
        self.state().log.clear();
    }

    /// Send a subscription event (`facility | kind` as on the wire) to every subscribed client.
    pub fn push_event(&self, t: u32, index: u32) {
        broadcast(&self.shared, t, index);
    }

    /// Connected clients.
    pub fn clients(&self) -> usize {
        self.shared.peers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Close new connections at once (`true`) or serve them again; the socket stays in place,
    /// as with a socket-activated server that is restarting.
    pub fn refuse(&self, on: bool) {
        self.shared.refuse.store(on, Ordering::SeqCst);
    }

    /// Hang up on every client, as a restarting server does.
    pub fn drop_clients(&self) {
        let mut peers = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
        for p in peers.drain(..) {
            let _ = p.out.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.drop_clients();
        // Wake `accept` (works even when the socket file is already gone).
        // SAFETY: shutting down our own listening socket.
        unsafe { libc::shutdown(std::os::unix::io::AsRawFd::as_raw_fd(&self.listener), libc::SHUT_RDWR) };
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Facility bit of an event type for the subscription mask.
fn mask_bit(t: u32) -> u32 {
    1 << (t & 0x0F)
}

fn broadcast(sh: &Shared, t: u32, index: u32) {
    let mut w = TagWriter::command(cmd::SUBSCRIBE_EVENT, u32::MAX);
    w.u32(t).u32(index);
    let frame = w.into_frame();
    let mut peers = sh.peers.lock().unwrap_or_else(|e| e.into_inner());
    peers.retain_mut(|p| {
        if p.mask.load(Ordering::SeqCst) & mask_bit(t) == 0 {
            return true;
        }
        p.out.write_all(&frame).is_ok()
    });
}

const EV_CHANGE: u32 = 0x10;
const FAC_SINK: u32 = 0;
const FAC_SOURCE: u32 = 1;
const FAC_SINK_INPUT: u32 = 2;
const FAC_SOURCE_OUTPUT: u32 = 3;
const FAC_SERVER: u32 = 7;

fn serve(mut conn: UnixStream, sh: &Arc<Shared>) {
    let mask = Arc::new(AtomicU32::new(0));
    if let Ok(out) = conn.try_clone() {
        sh.peers.lock().unwrap_or_else(|e| e.into_inner()).push(Peer { mask: Arc::clone(&mask), out });
    }
    let mut rx = FrameBuf::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match conn.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if rx.extend(&buf[..n]).is_err() {
            return;
        }
        while let Ok(Some((_, payload))) = rx.next_packet() {
            let mut r = TagReader::new(&payload);
            let (Ok(command), Ok(tag)) = (r.u32(), r.u32()) else { return };
            let (reply, events) = handle(sh, &mask, command, tag, &mut r);
            // Replies are written under the peers lock so they never interleave with events.
            {
                let _peers = sh.peers.lock().unwrap_or_else(|e| e.into_inner());
                if conn.write_all(&reply).is_err() {
                    return;
                }
            }
            for (t, i) in events {
                broadcast(sh, t, i);
            }
        }
    }
}

fn ack(tag: u32) -> TagWriter {
    TagWriter::command(cmd::REPLY, tag)
}

fn error(tag: u32, code: u32) -> Vec<u8> {
    let mut w = TagWriter::command(cmd::ERROR, tag);
    w.u32(code);
    w.into_frame()
}

fn pct_str(v: &[u32]) -> String {
    format!("{}%", pct_of(v.iter().copied().max().unwrap_or(0)))
}

fn who(idx: u32, name: &Option<String>) -> String {
    name.clone().unwrap_or_else(|| idx.to_string())
}

/// One request: the reply frame and the events it causes.
fn handle(
    sh: &Shared,
    mask: &AtomicU32,
    command: u32,
    tag: u32,
    r: &mut TagReader<'_>,
) -> (Vec<u8>, Vec<(u32, u32)>) {
    let mut st = sh.state.lock().unwrap_or_else(|e| e.into_inner());
    let mut events = Vec::new();
    macro_rules! tryw {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(_) => return (error(tag, 7), events),
            }
        };
    }
    let reply = match command {
        cmd::AUTH => {
            let mut w = ack(tag);
            w.u32(35);
            w
        }
        cmd::SET_CLIENT_NAME => {
            let mut w = ack(tag);
            w.u32(7);
            w
        }
        cmd::GET_SERVER_INFO => {
            let mut w = ack(tag);
            put_server_info(&mut w, &st.server);
            w
        }
        cmd::GET_SINK_INFO_LIST | cmd::GET_SOURCE_INFO_LIST => {
            let mut w = ack(tag);
            let list = if command == cmd::GET_SINK_INFO_LIST { &st.sinks } else { &st.sources };
            for d in list {
                put_device(&mut w, d);
            }
            w
        }
        cmd::GET_SINK_INPUT_INFO_LIST => {
            let mut w = ack(tag);
            for s in &st.sink_inputs {
                put_sink_input(&mut w, s);
            }
            w
        }
        cmd::GET_SOURCE_OUTPUT_INFO_LIST => {
            let mut w = ack(tag);
            for s in &st.source_outputs {
                put_source_output(&mut w, s);
            }
            w
        }
        cmd::GET_SINK_INFO | cmd::GET_SOURCE_INFO => {
            let idx = tryw!(r.u32());
            let name = tryw!(r.string());
            let found = if command == cmd::GET_SINK_INFO {
                st.sink_mut(idx, name.as_deref()).cloned()
            } else {
                st.source_mut(idx, name.as_deref()).cloned()
            };
            match found {
                Some(d) => {
                    let mut w = ack(tag);
                    put_device(&mut w, &d);
                    w
                }
                None => return (error(tag, 5), events),
            }
        }
        cmd::SUBSCRIBE => {
            let m = tryw!(r.u32());
            mask.store(m, Ordering::SeqCst);
            st.log.push(format!("subscribe {m:#x}"));
            ack(tag)
        }
        cmd::SET_SINK_VOLUME | cmd::SET_SOURCE_VOLUME => {
            let idx = tryw!(r.u32());
            let name = tryw!(r.string());
            let vol = tryw!(r.cvolume());
            let sink = command == cmd::SET_SINK_VOLUME;
            let found = if sink { st.sink_mut(idx, name.as_deref()) } else { st.source_mut(idx, name.as_deref()) };
            let Some(d) = found else { return (error(tag, 5), events) };
            d.volume = vol.clone();
            let i = d.index;
            let verb = if sink { "set-sink-volume" } else { "set-source-volume" };
            st.log.push(format!("{verb} {} {}", who(idx, &name), pct_str(&vol)));
            events.push((EV_CHANGE | if sink { FAC_SINK } else { FAC_SOURCE }, i));
            ack(tag)
        }
        cmd::SET_SINK_MUTE | cmd::SET_SOURCE_MUTE => {
            let idx = tryw!(r.u32());
            let name = tryw!(r.string());
            let m = tryw!(r.bool());
            let sink = command == cmd::SET_SINK_MUTE;
            let found = if sink { st.sink_mut(idx, name.as_deref()) } else { st.source_mut(idx, name.as_deref()) };
            let Some(d) = found else { return (error(tag, 5), events) };
            d.mute = m;
            let i = d.index;
            let verb = if sink { "set-sink-mute" } else { "set-source-mute" };
            st.log.push(format!("{verb} {} {}", who(idx, &name), u8::from(m)));
            events.push((EV_CHANGE | if sink { FAC_SINK } else { FAC_SOURCE }, i));
            ack(tag)
        }
        cmd::SET_SINK_INPUT_VOLUME | cmd::SET_SOURCE_OUTPUT_VOLUME => {
            let idx = tryw!(r.u32());
            let vol = tryw!(r.cvolume());
            let input = command == cmd::SET_SINK_INPUT_VOLUME;
            let slot = if input {
                st.sink_inputs.iter_mut().find(|s| s.index == idx).map(|s| &mut s.volume)
            } else {
                st.source_outputs.iter_mut().find(|s| s.index == idx).map(|s| &mut s.volume)
            };
            let Some(v) = slot else { return (error(tag, 5), events) };
            *v = vol.clone();
            let verb = if input { "set-sink-input-volume" } else { "set-source-output-volume" };
            st.log.push(format!("{verb} {idx} {}", pct_str(&vol)));
            events.push((EV_CHANGE | if input { FAC_SINK_INPUT } else { FAC_SOURCE_OUTPUT }, idx));
            ack(tag)
        }
        cmd::SET_SINK_INPUT_MUTE | cmd::SET_SOURCE_OUTPUT_MUTE => {
            let idx = tryw!(r.u32());
            let m = tryw!(r.bool());
            let input = command == cmd::SET_SINK_INPUT_MUTE;
            let slot = if input {
                st.sink_inputs.iter_mut().find(|s| s.index == idx).map(|s| &mut s.mute)
            } else {
                st.source_outputs.iter_mut().find(|s| s.index == idx).map(|s| &mut s.mute)
            };
            let Some(v) = slot else { return (error(tag, 5), events) };
            *v = m;
            let verb = if input { "set-sink-input-mute" } else { "set-source-output-mute" };
            st.log.push(format!("{verb} {idx} {}", u8::from(m)));
            events.push((EV_CHANGE | if input { FAC_SINK_INPUT } else { FAC_SOURCE_OUTPUT }, idx));
            ack(tag)
        }
        cmd::SET_DEFAULT_SINK | cmd::SET_DEFAULT_SOURCE => {
            let name = tryw!(r.string()).unwrap_or_default();
            let sink = command == cmd::SET_DEFAULT_SINK;
            let known = if sink {
                st.sinks.iter().any(|s| s.name == name)
            } else {
                st.sources.iter().any(|s| s.name == name)
            };
            if !known {
                return (error(tag, 5), events);
            }
            if sink {
                st.server.default_sink = name.clone();
            } else {
                st.server.default_source = name.clone();
            }
            let verb = if sink { "set-default-sink" } else { "set-default-source" };
            st.log.push(format!("{verb} {name}"));
            events.push((EV_CHANGE | FAC_SERVER, NO_INDEX));
            ack(tag)
        }
        cmd::MOVE_SINK_INPUT | cmd::MOVE_SOURCE_OUTPUT => {
            let idx = tryw!(r.u32());
            let tidx = tryw!(r.u32());
            let tname = tryw!(r.string());
            let input = command == cmd::MOVE_SINK_INPUT;
            let target = if input {
                let n = resolve_default(tname.as_deref(), &st.server.default_sink);
                st.sinks
                    .iter()
                    .find(|s| if tidx != NO_INDEX { s.index == tidx } else { Some(&s.name) == n.as_ref() })
                    .map(|s| s.index)
            } else {
                let n = resolve_default(tname.as_deref(), &st.server.default_source);
                st.sources
                    .iter()
                    .find(|s| if tidx != NO_INDEX { s.index == tidx } else { Some(&s.name) == n.as_ref() })
                    .map(|s| s.index)
            };
            let Some(target) = target else { return (error(tag, 5), events) };
            let slot = if input {
                st.sink_inputs.iter_mut().find(|s| s.index == idx).map(|s| &mut s.sink)
            } else {
                st.source_outputs.iter_mut().find(|s| s.index == idx).map(|s| &mut s.source)
            };
            let Some(v) = slot else { return (error(tag, 5), events) };
            *v = target;
            let verb = if input { "move-sink-input" } else { "move-source-output" };
            st.log.push(format!("{verb} {idx} {}", who(tidx, &tname)));
            events.push((EV_CHANGE | if input { FAC_SINK_INPUT } else { FAC_SOURCE_OUTPUT }, idx));
            ack(tag)
        }
        _ => return (error(tag, 2), events),
    };
    (reply.into_frame(), events)
}
