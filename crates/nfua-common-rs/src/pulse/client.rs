//! Pulse native protocol client over the server's Unix socket.
//!
//! [`Client`] is blocking (one request, one reply) for tools and settings apps. [`Session`] is
//! non-blocking for `poll(2)` loops: it pipelines requests in one write, reads at most
//! [`READ_BUDGET`] per wakeup (decoding after every read) and hands back typed replies and
//! subscription events. With nothing changing on the server a subscribed session costs zero
//! wakeups.

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::info::{
    parse_device, parse_list, parse_server_info, parse_sink_input, parse_source_output, ServerInfo,
    SinkInfo, SinkInputInfo, SourceInfo, SourceOutputInfo,
};
use super::wire::{
    cmd, EventKind, Facility, FrameBuf, Proplist, TagReader, TagWriter, WireError, CONTROL_CHANNEL,
    NO_INDEX, PROTOCOL_VERSION,
};
use crate::paths;

/// Size of the authentication cookie.
pub const COOKIE_LEN: usize = 256;
/// Largest cookie file read; anything bigger is not a cookie.
const COOKIE_FILE_MAX: u64 = 4096;
/// Oldest server protocol this client accepts (proplists and sink-input mute).
pub const MIN_SERVER_VERSION: u32 = 13;
/// How long the blocking parts (the whole handshake, each [`Client`] call) may take.
pub const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Most bytes one [`Session::on_readable`] takes from the socket. A server that keeps sending
/// cannot hold the caller's loop: the rest is read on the next wakeup.
pub const READ_BUDGET: usize = 512 * 1024;
/// One `read(2)`.
const CHUNK: usize = 64 * 1024;

/// What decides whether the real server may be used: the environment, the program and its
/// arguments. [`Probe::current`] describes this process; tests build their own.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub vars: Vec<(OsString, OsString)>,
    pub exe: Option<PathBuf>,
    pub args: Vec<OsString>,
}

impl Probe {
    pub fn current() -> Self {
        Self { vars: env::vars_os().collect(), exe: env::current_exe().ok(), args: env::args_os().collect() }
    }

    /// A non-empty variable.
    fn var(&self, key: &str) -> Option<&OsStr> {
        self.vars
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_os_str())
            .filter(|v| !v.is_empty())
    }

    /// A test runs this process: a cargo test binary (`target/…/deps/name-<hash>`), a libtest
    /// flag, `RUST_TEST_THREADS`, `NFUA_TEST_MODE` or the harness variables of
    /// [`paths::in_test`].
    pub fn under_test(&self) -> bool {
        if ["NFUA_TEST_MODE", "RUST_TEST_THREADS", "NFUA_HARNESS", "NFUA_HIDDEN_DISPLAY"]
            .iter()
            .any(|k| self.var(k).is_some())
        {
            return true;
        }
        let libtest_flag = self.args.iter().skip(1).any(|a| {
            let a = a.as_bytes();
            a.starts_with(b"--test-threads")
                || [&b"--nocapture"[..], b"--show-output", b"--include-ignored", b"--ignored", b"--exact"]
                    .contains(&a)
        });
        libtest_flag || self.exe.as_deref().is_some_and(is_cargo_test_binary)
    }

    /// An automated session (the rules of [`paths::in_automation`], on these variables).
    pub fn automated(&self) -> bool {
        let vars = self
            .vars
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()));
        let mut files: Vec<PathBuf> = self.var("NFUA_AUTOMATION_FILE").map(PathBuf::from).into_iter().collect();
        files.push(PathBuf::from("/usr/share/nfua/automation.txt"));
        paths::in_automation_with(vars, &files)
    }
}

/// How cargo names unit and integration test binaries: `<crate>-<16 hex digits>` in `deps/`, or
/// in `build/<pkg>/<same hash>/out/` with the newer build directory layout.
fn is_cargo_test_binary(exe: &Path) -> bool {
    let name = exe.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
    let Some((_, hash)) = name.rsplit_once('-') else {
        return false;
    };
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let mut up = exe.ancestors().skip(1).map(|p| p.file_name().unwrap_or_default());
    match up.next() {
        Some(d) if d == "deps" => true,
        Some(d) if d == "out" => up.next().is_some_and(|h| h == hash),
        _ => false,
    }
}

/// The sound server's socket for a mixer whose stand-in variable is `standin_var`.
///
/// The stand-in (`NFUA_TASKBAR_PULSE=/path/to/socket`) always wins. The real server is only
/// used when `allow_real` is set and this is not a unit test, a test harness or an automated
/// session, so tests can never touch the user's sound. Then `PULSE_SERVER` (`unix:` entries;
/// a list of only TCP servers means no local server, `None`), else
/// `$XDG_RUNTIME_DIR/pulse/native`.
pub fn server_path(standin_var: &str, allow_real: bool) -> Option<PathBuf> {
    server_path_in(standin_var, allow_real, &Probe::current())
}

/// [`server_path`] for the process described by `probe`.
pub fn server_path_in(standin_var: &str, allow_real: bool, probe: &Probe) -> Option<PathBuf> {
    if let Some(p) = probe.var(standin_var) {
        let s = p.to_string_lossy();
        return Some(PathBuf::from(s.strip_prefix("unix:").unwrap_or(&s).to_string()));
    }
    if !allow_real || cfg!(test) || probe.under_test() || probe.automated() {
        return None;
    }
    real_server_path_in(probe)
}

/// The first local socket of a `PULSE_SERVER` list (`{machine-id}unix:/path`, `unix:/path`,
/// `/path`); TCP entries are not ours.
fn socket_from_pulse_server(list: &str) -> Option<PathBuf> {
    list.split_whitespace().find_map(|entry| {
        let entry = entry.rsplit_once('}').map_or(entry, |(_, e)| e);
        let p = entry.strip_prefix("unix:").unwrap_or(entry);
        p.starts_with('/').then(|| PathBuf::from(p))
    })
}

fn real_server_path_in(probe: &Probe) -> Option<PathBuf> {
    if let Some(list) = probe.var("PULSE_SERVER").map(|v| v.to_string_lossy().into_owned()) {
        if !list.trim().is_empty() {
            // The user named the servers; when none is local, there is none to fall back to.
            return socket_from_pulse_server(&list);
        }
    }
    let runtime = probe
        .var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        // SAFETY: `getuid` has no preconditions.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    Some(runtime.join("pulse").join("native"))
}

/// The real cookie goes only to the server this process would use anyway, never to a stand-in
/// or from a test.
fn sends_cookie(path: &Path) -> bool {
    let probe = Probe::current();
    !cfg!(test) && !probe.under_test() && real_server_path_in(&probe).is_some_and(|p| p == path)
}

/// The cookie in `path`: a regular file (no symlink, FIFO or device) of at least
/// [`COOKIE_LEN`] and at most 4 KiB.
fn read_cookie_file(path: &Path) -> Option<[u8; COOKIE_LEN]> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() < COOKIE_LEN as u64 || meta.len() > COOKIE_FILE_MAX {
        return None;
    }
    let mut out = [0u8; COOKIE_LEN];
    f.take(COOKIE_LEN as u64).read_exact(&mut out).ok()?;
    Some(out)
}

/// The 256-byte cookie (`PULSE_COOKIE`, `$XDG_CONFIG_HOME/pulse/cookie`, `~/.pulse-cookie`);
/// zeros when there is none (pipewire-pulse does not check it).
pub fn read_cookie() -> [u8; COOKIE_LEN] {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = env::var_os("PULSE_COOKIE").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(paths::xdg_base(paths::XdgKind::Config).join("pulse").join("cookie"));
    if let Some(h) = env::var_os("HOME") {
        candidates.push(PathBuf::from(h).join(".pulse-cookie"));
    }
    candidates.iter().find_map(|c| read_cookie_file(c)).unwrap_or([0u8; COOKIE_LEN])
}

/// A device or stream named by index or by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Index(u32),
    Name(String),
}

impl Target {
    fn parts(&self) -> (u32, Option<&str>) {
        match self {
            Self::Index(i) => (*i, None),
            Self::Name(n) => (NO_INDEX, Some(n.as_str())),
        }
    }
}

/// Everything a mixer asks the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    ServerInfo,
    Sinks,
    Sources,
    SinkInputs,
    SourceOutputs,
    Sink(Target),
    Source(Target),
    SinkInput(u32),
    SourceOutput(u32),
    Subscribe(u32),
    SetSinkVolume(Target, Vec<u32>),
    SetSinkMute(Target, bool),
    SetSourceVolume(Target, Vec<u32>),
    SetSourceMute(Target, bool),
    SetSinkInputVolume(u32, Vec<u32>),
    SetSinkInputMute(u32, bool),
    SetSourceOutputVolume(u32, Vec<u32>),
    SetSourceOutputMute(u32, bool),
    SetDefaultSink(String),
    SetDefaultSource(String),
    MoveSinkInput(u32, Target),
    MoveSourceOutput(u32, Target),
}

/// How the reply of a request is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Ack,
    ServerInfo,
    Sinks,
    Sources,
    SinkInputs,
    SourceOutputs,
    Sink,
    Source,
    SinkInput,
    SourceOutput,
}

impl Request {
    fn expect(&self) -> Expect {
        match self {
            Self::ServerInfo => Expect::ServerInfo,
            Self::Sinks => Expect::Sinks,
            Self::Sources => Expect::Sources,
            Self::SinkInputs => Expect::SinkInputs,
            Self::SourceOutputs => Expect::SourceOutputs,
            Self::Sink(_) => Expect::Sink,
            Self::Source(_) => Expect::Source,
            Self::SinkInput(_) => Expect::SinkInput,
            Self::SourceOutput(_) => Expect::SourceOutput,
            _ => Expect::Ack,
        }
    }

    /// The command payload with request tag `tag`.
    pub fn encode(&self, tag: u32) -> TagWriter {
        let c = |n| TagWriter::command(n, tag);
        match self {
            Self::ServerInfo => c(cmd::GET_SERVER_INFO),
            Self::Sinks => c(cmd::GET_SINK_INFO_LIST),
            Self::Sources => c(cmd::GET_SOURCE_INFO_LIST),
            Self::SinkInputs => c(cmd::GET_SINK_INPUT_INFO_LIST),
            Self::SourceOutputs => c(cmd::GET_SOURCE_OUTPUT_INFO_LIST),
            Self::Sink(t) | Self::Source(t) => {
                let mut w = c(if matches!(self, Self::Sink(_)) {
                    cmd::GET_SINK_INFO
                } else {
                    cmd::GET_SOURCE_INFO
                });
                let (i, n) = t.parts();
                w.u32(i).string(n);
                w
            }
            Self::SinkInput(i) => {
                let mut w = c(cmd::GET_SINK_INPUT_INFO);
                w.u32(*i);
                w
            }
            Self::SourceOutput(i) => {
                let mut w = c(cmd::GET_SOURCE_OUTPUT_INFO);
                w.u32(*i);
                w
            }
            Self::Subscribe(m) => {
                let mut w = c(cmd::SUBSCRIBE);
                w.u32(*m);
                w
            }
            Self::SetSinkVolume(t, v) | Self::SetSourceVolume(t, v) => {
                let mut w = c(if matches!(self, Self::SetSinkVolume(..)) {
                    cmd::SET_SINK_VOLUME
                } else {
                    cmd::SET_SOURCE_VOLUME
                });
                let (i, n) = t.parts();
                w.u32(i).string(n).cvolume(v);
                w
            }
            Self::SetSinkMute(t, m) | Self::SetSourceMute(t, m) => {
                let mut w = c(if matches!(self, Self::SetSinkMute(..)) {
                    cmd::SET_SINK_MUTE
                } else {
                    cmd::SET_SOURCE_MUTE
                });
                let (i, n) = t.parts();
                w.u32(i).string(n).bool(*m);
                w
            }
            Self::SetSinkInputVolume(i, v) | Self::SetSourceOutputVolume(i, v) => {
                let mut w = c(if matches!(self, Self::SetSinkInputVolume(..)) {
                    cmd::SET_SINK_INPUT_VOLUME
                } else {
                    cmd::SET_SOURCE_OUTPUT_VOLUME
                });
                w.u32(*i).cvolume(v);
                w
            }
            Self::SetSinkInputMute(i, m) | Self::SetSourceOutputMute(i, m) => {
                let mut w = c(if matches!(self, Self::SetSinkInputMute(..)) {
                    cmd::SET_SINK_INPUT_MUTE
                } else {
                    cmd::SET_SOURCE_OUTPUT_MUTE
                });
                w.u32(*i).bool(*m);
                w
            }
            Self::SetDefaultSink(n) | Self::SetDefaultSource(n) => {
                let mut w = c(if matches!(self, Self::SetDefaultSink(_)) {
                    cmd::SET_DEFAULT_SINK
                } else {
                    cmd::SET_DEFAULT_SOURCE
                });
                w.string(Some(n));
                w
            }
            Self::MoveSinkInput(i, t) | Self::MoveSourceOutput(i, t) => {
                let mut w = c(if matches!(self, Self::MoveSinkInput(..)) {
                    cmd::MOVE_SINK_INPUT
                } else {
                    cmd::MOVE_SOURCE_OUTPUT
                });
                let (ti, tn) = t.parts();
                w.u32(*i).u32(ti).string(tn);
                w
            }
        }
    }
}

/// A typed reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Ack,
    ServerInfo(Box<ServerInfo>),
    Sinks(Vec<SinkInfo>),
    Sources(Vec<SourceInfo>),
    SinkInputs(Vec<SinkInputInfo>),
    SourceOutputs(Vec<SourceOutputInfo>),
    Sink(Box<SinkInfo>),
    Source(Box<SourceInfo>),
    SinkInput(Box<SinkInputInfo>),
    SourceOutput(Box<SourceOutputInfo>),
}

fn parse_reply(expect: Expect, r: &mut TagReader<'_>, v: u32) -> Result<Reply, WireError> {
    Ok(match expect {
        Expect::Ack => Reply::Ack,
        Expect::ServerInfo => Reply::ServerInfo(Box::new(parse_server_info(r, v)?)),
        Expect::Sinks => Reply::Sinks(parse_list(r, |r| parse_device(r, v, true))?),
        Expect::Sources => Reply::Sources(parse_list(r, |r| parse_device(r, v, false))?),
        Expect::SinkInputs => Reply::SinkInputs(parse_list(r, |r| parse_sink_input(r, v))?),
        Expect::SourceOutputs => Reply::SourceOutputs(parse_list(r, |r| parse_source_output(r, v))?),
        Expect::Sink => Reply::Sink(Box::new(parse_device(r, v, true)?)),
        Expect::Source => Reply::Source(Box::new(parse_device(r, v, false)?)),
        Expect::SinkInput => Reply::SinkInput(Box::new(parse_sink_input(r, v)?)),
        Expect::SourceOutput => Reply::SourceOutput(Box::new(parse_source_output(r, v)?)),
    })
}

/// Text of a `pa_error_code_t`.
pub fn error_text(code: u32) -> &'static str {
    match code {
        1 => "access denied",
        2 => "unknown command",
        3 => "invalid argument",
        4 => "entity exists",
        5 => "no such entity",
        6 => "connection refused",
        7 => "protocol error",
        8 => "timeout",
        9 => "no authentication key",
        10 => "internal error",
        11 => "connection terminated",
        12 => "entity killed",
        13 => "invalid server",
        15 => "bad state",
        16 => "no data",
        17 => "incompatible protocol version",
        18 => "too large",
        19 => "not supported",
        23 => "not implemented",
        26 => "device or resource busy",
        _ => "unknown error",
    }
}

/// What the server sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    /// Something changed (`SUBSCRIBE_EVENT`).
    Event { facility: Facility, kind: EventKind, index: u32 },
    /// The answer to request `tag`: a reply or a `pa_error_code_t`.
    Reply { tag: u32, result: Result<Reply, u32> },
}

/// Connection state shared by [`Client`] and [`Session`].
struct Core {
    sock: UnixStream,
    version: u32,
    client_index: u32,
    next_tag: u32,
    rx: FrameBuf,
    pending: HashMap<u32, Expect>,
    out: Vec<u8>,
}

impl Core {
    /// Connect and authenticate; everything, the `connect(2)` included, within [`IO_TIMEOUT`].
    fn connect(path: &Path, app_name: &str, app_id: &str) -> io::Result<Self> {
        let deadline = Instant::now() + IO_TIMEOUT;
        let sock = connect_unix(path, deadline)?;
        let mut core = Self {
            sock,
            version: PROTOCOL_VERSION,
            client_index: NO_INDEX,
            next_tag: 0,
            rx: FrameBuf::new(),
            pending: HashMap::new(),
            out: Vec::new(),
        };
        let cookie = if sends_cookie(path) { read_cookie() } else { [0u8; COOKIE_LEN] };
        // AUTH and SET_CLIENT_NAME in one write; no shm or memfd flags, control only.
        let mut auth = TagWriter::command(cmd::AUTH, 0);
        auth.u32(PROTOCOL_VERSION).arbitrary(&cookie);
        let mut props = Proplist::default();
        props.set("application.name", app_name);
        props.set("application.id", app_id);
        // SAFETY: `getpid` has no preconditions.
        props.set("application.process.id", &unsafe { libc::getpid() }.to_string());
        let mut name = TagWriter::command(cmd::SET_CLIENT_NAME, 1);
        name.proplist(&props);
        core.out = auth.into_frame();
        core.out.extend(name.into_frame());
        core.flush_by(deadline)?;
        core.next_tag = 2;

        let auth_reply = core.read_until_tag(0, deadline)?;
        let mut r = TagReader::new(&auth_reply);
        let server_version = r.u32().map_err(bad)? & 0xFFFF;
        if server_version < MIN_SERVER_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("sound server protocol {server_version} is too old"),
            ));
        }
        core.version = server_version.min(PROTOCOL_VERSION);
        let name_reply = core.read_until_tag(1, deadline)?;
        core.client_index = TagReader::new(&name_reply).u32().unwrap_or(NO_INDEX);
        core.sock.set_read_timeout(Some(IO_TIMEOUT))?;
        core.sock.set_write_timeout(Some(IO_TIMEOUT))?;
        Ok(core)
    }

    /// Blocking: the body of the reply with `tag` (events and other replies are dropped).
    fn read_until_tag(&mut self, tag: u32, deadline: Instant) -> io::Result<Vec<u8>> {
        loop {
            while let Some((ch, payload)) = self.rx.next_packet().map_err(bad)? {
                if ch != CONTROL_CHANNEL {
                    continue;
                }
                let mut r = TagReader::new(&payload);
                let (Ok(command), Ok(t)) = (r.u32(), r.u32()) else {
                    continue;
                };
                if t != tag {
                    continue;
                }
                if command == cmd::ERROR {
                    let code = r.u32().unwrap_or(0);
                    return Err(server_error(code));
                }
                if command == cmd::REPLY {
                    return Ok(payload[payload.len() - r.remaining()..].to_vec());
                }
            }
            self.sock.set_read_timeout(Some(time_left(deadline)?))?;
            if self.fill(CHUNK).map_err(timeout_kind)? == 0 {
                return Err(hung_up());
            }
        }
    }

    /// One `read(2)` of at most `limit` bytes into the frame buffer (`EINTR` retried); `Ok(0)`
    /// at the end of the stream.
    fn fill(&mut self, limit: usize) -> io::Result<usize> {
        let want = limit.min(CHUNK).min(self.rx.room());
        if want == 0 {
            // Only possible with complete packets still buffered; callers decode first.
            return Err(io::Error::new(io::ErrorKind::InvalidData, "receive buffer full"));
        }
        let mut buf = [0u8; CHUNK];
        loop {
            match self.sock.read(&mut buf[..want]) {
                Ok(n) => {
                    self.rx.extend(&buf[..n]).map_err(bad)?;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn take_tag(&mut self) -> u32 {
        let t = self.next_tag;
        // Tag `u32::MAX` marks server-originated packets; never use it for a request.
        self.next_tag = self.next_tag.wrapping_add(1) % (u32::MAX - 1);
        t
    }

    /// Queue requests (one buffer, one write) and remember how to read their replies.
    fn queue(&mut self, reqs: &[Request]) -> Vec<u32> {
        let mut tags = Vec::with_capacity(reqs.len());
        for req in reqs {
            let tag = self.take_tag();
            self.out.extend(req.encode(tag).into_frame());
            self.pending.insert(tag, req.expect());
            tags.push(tag);
        }
        tags
    }

    /// Blocking: write queued bytes, giving up at `deadline` (the socket's send timeout starts
    /// again with every `write(2)`, so it is set to what is left each time).
    fn flush_by(&mut self, deadline: Instant) -> io::Result<()> {
        while !self.out.is_empty() {
            self.sock.set_write_timeout(Some(time_left(deadline)?))?;
            match self.sock.write(&self.out) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "the sound server hung up")),
                Ok(n) => {
                    self.out.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(timeout_kind(e)),
            }
        }
        Ok(())
    }

    /// Write queued bytes; `Ok(true)` when everything went out.
    fn flush(&mut self) -> io::Result<bool> {
        while !self.out.is_empty() {
            match self.sock.write(&self.out) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "the sound server hung up")),
                Ok(n) => {
                    self.out.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Typed packets already buffered.
    fn drain_packets(&mut self, into: &mut Vec<Incoming>) -> io::Result<()> {
        while let Some((ch, payload)) = self.rx.next_packet().map_err(bad)? {
            if ch != CONTROL_CHANNEL {
                continue;
            }
            let mut r = TagReader::new(&payload);
            let (Ok(command), Ok(tag)) = (r.u32(), r.u32()) else {
                continue;
            };
            match command {
                cmd::SUBSCRIBE_EVENT => {
                    if let (Ok(t), Ok(index)) = (r.u32(), r.u32()) {
                        into.push(Incoming::Event {
                            facility: Facility::from_event(t),
                            kind: EventKind::from_event(t),
                            index,
                        });
                    }
                }
                cmd::REPLY => {
                    let Some(expect) = self.pending.remove(&tag) else {
                        continue;
                    };
                    // A reply we cannot read is reported as a protocol error for that request.
                    let result = parse_reply(expect, &mut r, self.version).map_err(|_| 7);
                    into.push(Incoming::Reply { tag, result });
                }
                cmd::ERROR if self.pending.remove(&tag).is_some() => {
                    into.push(Incoming::Reply { tag, result: Err(r.u32().unwrap_or(0)) });
                }
                // Other server-originated commands (client events, stream notices) do not
                // concern a control-only client.
                _ => {}
            }
        }
        Ok(())
    }
}

fn bad(e: WireError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

fn hung_up() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the sound server hung up")
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the sound server does not answer")
}

/// A socket timeout (`EAGAIN` on a blocking socket) as [`io::ErrorKind::TimedOut`].
fn timeout_kind(e: io::Error) -> io::Error {
    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        timed_out()
    } else {
        e
    }
}

/// Time until `deadline`, or a timeout error once it passed.
fn time_left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(timed_out())
    } else {
        Ok(left)
    }
}

/// `connect(2)` that gives up at `deadline`: a server whose backlog is full is retried, never
/// waited for without limit. The stream comes back in blocking mode.
fn connect_unix(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    // SAFETY: a zeroed `sockaddr_un` is a valid value.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unusable socket path"));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    let len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: plain socket creation; the fd is owned by the stream right away.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new socket nobody else owns.
    let sock = unsafe { UnixStream::from_raw_fd(fd) };
    loop {
        // SAFETY: `addr` is a valid `sockaddr_un` of `len` bytes.
        let rc = unsafe { libc::connect(fd, std::ptr::addr_of!(addr).cast(), len) };
        if rc == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) => {
                time_left(deadline)?;
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return Err(e),
        }
    }
    sock.set_nonblocking(false)?;
    Ok(sock)
}

fn server_error(code: u32) -> io::Error {
    let kind = match code {
        1 => io::ErrorKind::PermissionDenied,
        5 => io::ErrorKind::NotFound,
        3 => io::ErrorKind::InvalidInput,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("the sound server refused it ({})", error_text(code)))
}

/// Everything the mixer shows, read with one pipelined round trip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub server: ServerInfo,
    pub sinks: Vec<SinkInfo>,
    pub sources: Vec<SourceInfo>,
    pub sink_inputs: Vec<SinkInputInfo>,
    pub source_outputs: Vec<SourceOutputInfo>,
}

impl Snapshot {
    /// The five requests of a snapshot, in [`Snapshot::absorb`] order.
    pub const REQUESTS: [Request; 5] = [
        Request::ServerInfo,
        Request::Sinks,
        Request::Sources,
        Request::SinkInputs,
        Request::SourceOutputs,
    ];

    /// Put one reply of the snapshot requests in place; `false` for any other reply.
    pub fn absorb(&mut self, reply: Reply) -> bool {
        match reply {
            Reply::ServerInfo(s) => self.server = *s,
            Reply::Sinks(v) => self.sinks = v,
            Reply::Sources(v) => self.sources = v,
            Reply::SinkInputs(v) => self.sink_inputs = v,
            Reply::SourceOutputs(v) => self.source_outputs = v,
            _ => return false,
        }
        true
    }

    pub fn default_sink(&self) -> Option<&SinkInfo> {
        self.sinks.iter().find(|s| s.name == self.server.default_sink)
    }

    pub fn default_source(&self) -> Option<&SourceInfo> {
        self.sources.iter().find(|s| s.name == self.server.default_source)
    }
}

/// Blocking client: each call waits for its reply.
pub struct Client {
    core: Core,
}

impl Client {
    pub fn connect(path: &Path, app_name: &str, app_id: &str) -> io::Result<Self> {
        Ok(Self { core: Core::connect(path, app_name, app_id)? })
    }

    /// Negotiated protocol version.
    pub fn version(&self) -> u32 {
        self.core.version
    }

    /// Several requests in one write; replies in the same order, all within [`IO_TIMEOUT`].
    pub fn call_many(&mut self, reqs: &[Request]) -> io::Result<Vec<Reply>> {
        let deadline = Instant::now() + IO_TIMEOUT;
        let tags = self.core.queue(reqs);
        let res = self.collect(&tags, deadline);
        if res.is_err() {
            // Late replies to these are dropped instead of piling up.
            for t in &tags {
                self.core.pending.remove(t);
            }
        }
        res
    }

    fn collect(&mut self, tags: &[u32], deadline: Instant) -> io::Result<Vec<Reply>> {
        if let Err(e) = self.core.flush_by(deadline) {
            // Part of a frame may have gone out: the stream cannot be used any more.
            self.core.out.clear();
            let _ = self.core.sock.shutdown(std::net::Shutdown::Both);
            return Err(e);
        }
        let mut got: HashMap<u32, Result<Reply, u32>> = HashMap::new();
        loop {
            let mut inc = Vec::new();
            self.core.drain_packets(&mut inc)?;
            for i in inc {
                if let Incoming::Reply { tag, result } = i {
                    got.insert(tag, result);
                }
            }
            if tags.iter().all(|t| got.contains_key(t)) {
                break;
            }
            self.core.sock.set_read_timeout(Some(time_left(deadline)?))?;
            if self.core.fill(CHUNK).map_err(timeout_kind)? == 0 {
                return Err(hung_up());
            }
        }
        tags.iter()
            .map(|t| got.remove(t).unwrap_or(Err(7)).map_err(server_error))
            .collect()
    }

    pub fn call(&mut self, req: Request) -> io::Result<Reply> {
        Ok(self.call_many(std::slice::from_ref(&req))?.remove(0))
    }

    pub fn snapshot(&mut self) -> io::Result<Snapshot> {
        let mut s = Snapshot::default();
        for r in self.call_many(&Snapshot::REQUESTS)? {
            s.absorb(r);
        }
        Ok(s)
    }

    pub fn server_info(&mut self) -> io::Result<ServerInfo> {
        match self.call(Request::ServerInfo)? {
            Reply::ServerInfo(s) => Ok(*s),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    pub fn sinks(&mut self) -> io::Result<Vec<SinkInfo>> {
        match self.call(Request::Sinks)? {
            Reply::Sinks(s) => Ok(s),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    pub fn sink_inputs(&mut self) -> io::Result<Vec<SinkInputInfo>> {
        match self.call(Request::SinkInputs)? {
            Reply::SinkInputs(s) => Ok(s),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    /// A request answered with a bare acknowledgement.
    pub fn act(&mut self, req: Request) -> io::Result<()> {
        self.call(req).map(|_| ())
    }
}

/// Non-blocking client for a `poll(2)` loop.
pub struct Session {
    core: Core,
    mask: u32,
}

impl Session {
    /// Connect (blocking handshake, at most [`IO_TIMEOUT`] in all), subscribe to `mask` and
    /// switch to non-blocking mode.
    pub fn connect(path: &Path, app_name: &str, app_id: &str, mask: u32) -> io::Result<Self> {
        let core = Core::connect(path, app_name, app_id)?;
        core.sock.set_nonblocking(true)?;
        let mut s = Self { core, mask: 0 };
        s.set_mask(mask)?;
        Ok(s)
    }

    pub fn fd(&self) -> RawFd {
        self.core.sock.as_raw_fd()
    }

    pub fn version(&self) -> u32 {
        self.core.version
    }

    pub fn mask(&self) -> u32 {
        self.mask
    }

    /// Subscribe to another set of facilities (nothing is sent when it is the same).
    pub fn set_mask(&mut self, mask: u32) -> io::Result<()> {
        if mask == self.mask {
            return Ok(());
        }
        self.mask = mask;
        self.send(Request::Subscribe(mask)).map(|_| ())
    }

    /// Queue and send one request; returns its tag.
    pub fn send(&mut self, req: Request) -> io::Result<u32> {
        let tag = self.core.queue(std::slice::from_ref(&req))[0];
        self.core.flush()?;
        Ok(tag)
    }

    /// Queue several requests and send them with a single write; returns their tags.
    pub fn send_all(&mut self, reqs: &[Request]) -> io::Result<Vec<u32>> {
        let tags = self.core.queue(reqs);
        self.core.flush()?;
        Ok(tags)
    }

    /// Bytes still waiting for the socket (poll for `POLLOUT` while this is true).
    pub fn wants_write(&self) -> bool {
        !self.core.out.is_empty()
    }

    /// Continue an interrupted write.
    pub fn on_writable(&mut self) -> io::Result<()> {
        self.core.flush().map(|_| ())
    }

    /// Requests still waiting for their reply.
    pub fn in_flight(&self) -> usize {
        self.core.pending.len()
    }

    /// Read what the server sent, decoding after every read, up to [`READ_BUDGET`] bytes (or
    /// `EAGAIN`), so a burst of events is handled in one go but a flood cannot hold the loop:
    /// what is left stays in the socket and wakes `poll` again. `Err` when the server is gone.
    pub fn on_readable(&mut self) -> io::Result<Vec<Incoming>> {
        self.read_within(READ_BUDGET)
    }

    fn read_within(&mut self, budget: usize) -> io::Result<Vec<Incoming>> {
        let mut out = Vec::new();
        // Packets that came in with the handshake or a blocking wait.
        self.core.drain_packets(&mut out)?;
        let mut budget = budget;
        while budget > 0 {
            match self.core.fill(budget) {
                Ok(0) => {
                    return if out.is_empty() { Err(hung_up()) } else { Ok(out) };
                }
                Ok(n) => {
                    budget -= n;
                    self.core.drain_packets(&mut out)?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Block (at most `timeout`) until the reply of `tag` arrived; other packets that came in
    /// meanwhile are returned too, in order.
    pub fn wait_for(&mut self, tag: u32, timeout: Duration) -> io::Result<Vec<Incoming>> {
        let deadline = Instant::now() + timeout;
        let mut all = Vec::new();
        loop {
            let got = self.on_readable()?;
            let done = got.iter().any(|i| matches!(i, Incoming::Reply { tag: t, .. } if *t == tag));
            all.extend(got);
            if done {
                return Ok(all);
            }
            let left = time_left(deadline)?;
            let mut pfd = libc::pollfd { fd: self.fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tests_never_reach_the_real_server() {
        assert_eq!(server_path("NFUA_PULSE_TEST_UNSET_VAR", true), None);
    }

    fn probe(vars: &[(&str, &str)], exe: &str, args: &[&str]) -> Probe {
        Probe {
            vars: vars.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect(),
            exe: Some(PathBuf::from(exe)),
            args: args.iter().map(OsString::from).collect(),
        }
    }

    #[test]
    fn pulse_server_entries() {
        let parse = socket_from_pulse_server;
        assert_eq!(parse("tcp:host unix:/a/b"), Some(PathBuf::from("/a/b")));
        assert_eq!(parse("{abc}unix:/x"), Some(PathBuf::from("/x")));
        assert_eq!(parse("/y"), Some(PathBuf::from("/y")));
        assert_eq!(parse("tcp:host"), None);
        assert_eq!(parse("unix:relative"), None);

        // Only TCP servers named: no silent fall back to the local socket.
        let p = probe(&[("PULSE_SERVER", "tcp:host:4713"), ("XDG_RUNTIME_DIR", "/rt")], "/usr/bin/x", &[]);
        assert_eq!(real_server_path_in(&p), None);
        let p = probe(&[("PULSE_SERVER", "  "), ("XDG_RUNTIME_DIR", "/rt")], "/usr/bin/x", &[]);
        assert_eq!(real_server_path_in(&p), Some(PathBuf::from("/rt/pulse/native")));
        let p = probe(&[("PULSE_SERVER", "tcp:h {m}unix:/s")], "/usr/bin/x", &[]);
        assert_eq!(real_server_path_in(&p), Some(PathBuf::from("/s")));
    }

    #[test]
    fn test_harnesses_are_recognised() {
        assert!(Probe::current().under_test(), "this very test binary");
        let app = "/usr/libexec/nfua/nfua-shell-bin";
        assert!(!probe(&[], app, &["nfua-taskbar"]).under_test());
        assert!(probe(&[], "/w/target/debug/deps/nfua_taskbar_rs-0123456789abcdef", &[]).under_test());
        assert!(probe(&[], "/w/target/release/deps/integration_taskbar-fedcba9876543210 (deleted)", &[]).under_test());
        let new_layout = "/w/target/debug/build/nfua-common-rs/74e7fdebc4e045d4/out/nfua_common_rs-74e7fdebc4e045d4";
        assert!(probe(&[], new_layout, &[]).under_test());
        assert!(!probe(&[], "/w/target/debug/build/x/0000000000000000/out/x-74e7fdebc4e045d4", &[]).under_test());
        assert!(!probe(&[], "/w/target/debug/deps/libfoo-12.so", &[]).under_test());
        assert!(!probe(&[], "/opt/deps-tool/x-0123456789abcdef", &[]).under_test());
        assert!(probe(&[], app, &["x", "--test-threads=1"]).under_test());
        assert!(probe(&[], app, &["x", "--nocapture"]).under_test());
        assert!(probe(&[("RUST_TEST_THREADS", "1")], app, &[]).under_test());
        assert!(probe(&[("NFUA_TEST_MODE", "1")], app, &[]).under_test());
        assert!(probe(&[("NFUA_HARNESS", "1")], app, &[]).under_test());
        assert!(!probe(&[("NFUA_TEST_MODE", "")], app, &[]).under_test());
        // The stand-in always wins, even in a test.
        let p = probe(&[("NFUA_X_PULSE", "unix:/tmp/s")], app, &[]);
        assert_eq!(server_path_in("NFUA_X_PULSE", false, &p), Some(PathBuf::from("/tmp/s")));
    }

    #[test]
    fn stand_ins_never_get_the_real_cookie() {
        assert!(!sends_cookie(Path::new("/tmp/stand-in/native")));
        if let Some(real) = real_server_path_in(&Probe::current()) {
            assert!(!sends_cookie(&real), "not from a test either");
        }
    }

    #[test]
    fn cookie_files_are_bounded_regular_files() {
        let d = super::super::fake::TestDir::new("cookie").unwrap();
        let good = d.path().join("cookie");
        std::fs::write(&good, [7u8; COOKIE_LEN]).unwrap();
        assert_eq!(read_cookie_file(&good), Some([7u8; COOKIE_LEN]));
        let short = d.path().join("short");
        std::fs::write(&short, [1u8; 10]).unwrap();
        assert_eq!(read_cookie_file(&short), None);
        let big = d.path().join("big");
        std::fs::write(&big, vec![1u8; 8192]).unwrap();
        assert_eq!(read_cookie_file(&big), None);
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert_eq!(read_cookie_file(&link), None, "no symlinks");
        assert_eq!(read_cookie_file(Path::new("/dev/zero")), None, "no devices");
        let fifo = d.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let t = Instant::now();
        assert_eq!(read_cookie_file(&fifo), None, "no FIFOs, and no hang on one");
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    /// A listener that completes the handshake, then runs `then` on the connection.
    fn raw_server(
        d: &super::super::fake::TestDir,
        then: impl FnOnce(UnixStream) + Send + 'static,
    ) -> (PathBuf, std::thread::JoinHandle<()>) {
        let path = d.path().join("native");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut rx = FrameBuf::new();
            let mut buf = [0u8; 4096];
            let mut seen = 0;
            while seen < 2 {
                let n = c.read(&mut buf).unwrap();
                rx.extend(&buf[..n]).unwrap();
                while let Some((_, p)) = rx.next_packet().unwrap() {
                    let mut r = TagReader::new(&p);
                    let (_, tag) = (r.u32().unwrap(), r.u32().unwrap());
                    let mut w = TagWriter::command(cmd::REPLY, tag);
                    w.u32(if tag == 0 { PROTOCOL_VERSION } else { 1 });
                    c.write_all(&w.into_frame()).unwrap();
                    seen += 1;
                }
            }
            then(c);
        });
        (path, h)
    }

    #[test]
    fn a_flooding_server_cannot_hold_the_loop() {
        let d = super::super::fake::TestDir::new("flood").unwrap();
        let mut ev = TagWriter::command(cmd::SUBSCRIBE_EVENT, u32::MAX);
        ev.u32(0x10).u32(1);
        let frame = ev.into_frame();
        let flen = frame.len();
        let total = 2000;
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (path, h) = raw_server(&d, move |mut c| {
            c.write_all(&frame.repeat(total)).unwrap();
            let _ = wait.recv();
        });
        let mut s = Session::connect(&path, "t", "t", 0).unwrap();
        let budget = 4096;
        let mut seen = 0;
        let mut calls = 0;
        while seen < total {
            let mut pfd = libc::pollfd { fd: s.fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            assert_eq!(unsafe { libc::poll(&mut pfd, 1, 2000) }, 1, "the rest wakes poll again");
            let got = s.read_within(budget).unwrap();
            assert!(got.len() <= budget / flen + 1, "{} events in one call", got.len());
            assert!(s.core.rx.pending() < flen, "everything read was decoded");
            seen += got.len();
            calls += 1;
        }
        assert_eq!(seen, total);
        assert!(calls >= total * flen / (budget + flen), "{calls} calls");
        done.send(()).unwrap();
        drop(s);
        h.join().unwrap();
    }

    #[test]
    fn an_oversized_frame_is_refused_before_it_is_buffered() {
        let d = super::super::fake::TestDir::new("huge").unwrap();
        let (path, h) = raw_server(&d, |mut c| {
            let mut hdr = vec![0u8; crate::pulse::wire::HEADER_LEN];
            hdr[..4].copy_from_slice(&u32::MAX.to_be_bytes());
            let _ = c.write_all(&hdr);
            let _ = c.write_all(&[0u8; 4096]);
            std::thread::sleep(Duration::from_millis(300));
        });
        let mut s = Session::connect(&path, "t", "t", 0).unwrap();
        let err = s.wait_for(999, Duration::from_secs(2)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        h.join().unwrap();
    }

    #[test]
    fn a_dribbling_server_cannot_stretch_the_handshake() {
        let d = super::super::fake::TestDir::new("dribble").unwrap();
        let path = d.path().join("native");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            // A frame header announcing a reply, then one byte every 100 ms: each read is quick,
            // the whole never ends.
            let _ = c.write_all(&[0, 0, 1, 0]);
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(100));
                if c.write_all(&[0]).is_err() {
                    break;
                }
            }
        });
        let t = Instant::now();
        let err = Client::connect(&path, "t", "t").err().expect("must give up");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < IO_TIMEOUT + Duration::from_millis(500), "{:?}", t.elapsed());
        h.join().unwrap();
    }

    #[test]
    fn a_stuck_call_times_out_and_forgets_its_tags() {
        let d = super::super::fake::TestDir::new("stuck").unwrap();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (path, h) = raw_server(&d, move |c| {
            // Never reads again: the client's write fills the socket buffer.
            let _ = wait.recv();
            drop(c);
        });
        let mut c = Client::connect(&path, "t", "t").unwrap();
        let many = vec![Request::SetSinkVolume(Target::Name("x".repeat(200)), vec![1; 32]); 20_000];
        let t = Instant::now();
        let err = c.call_many(&many).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < IO_TIMEOUT + Duration::from_millis(500));
        assert!(c.core.pending.is_empty(), "no tags left behind");
        assert!(c.core.out.is_empty());
        assert!(c.call(Request::ServerInfo).is_err(), "a half-written stream is closed");
        done.send(()).unwrap();
        h.join().unwrap();
    }

    #[test]
    fn request_encodings_match_the_wire_layout() {
        let p = Request::MoveSinkInput(10, Target::Name("hp".into())).encode(3);
        let mut r = TagReader::new(p.payload());
        assert_eq!(r.u32(), Ok(cmd::MOVE_SINK_INPUT));
        assert_eq!(r.u32(), Ok(3));
        assert_eq!(r.u32(), Ok(10));
        assert_eq!(r.u32(), Ok(NO_INDEX));
        assert_eq!(r.string(), Ok(Some("hp".into())));
        assert!(r.eof());

        let p = Request::SetSinkInputVolume(4, vec![1, 2]).encode(9);
        let mut r = TagReader::new(p.payload());
        assert_eq!(r.u32(), Ok(cmd::SET_SINK_INPUT_VOLUME));
        assert_eq!(r.u32(), Ok(9));
        assert_eq!(r.u32(), Ok(4));
        assert_eq!(r.cvolume(), Ok(vec![1, 2]));
        assert!(r.eof());

        let p = Request::Sink(Target::Index(5)).encode(1);
        let mut r = TagReader::new(p.payload());
        assert_eq!(r.u32(), Ok(cmd::GET_SINK_INFO));
        r.u32().unwrap();
        assert_eq!(r.u32(), Ok(5));
        assert_eq!(r.string(), Ok(None));
        assert!(r.eof());
    }
}
