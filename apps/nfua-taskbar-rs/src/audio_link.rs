//! The taskbar's one connection to the sound server.
//!
//! One subscribed native-protocol session replaces every `pactl` the taskbar used to run: the
//! two resident `pactl subscribe` children (microphone indicator, remembered app outputs) and
//! the processes spawned per flyout open and per slider motion. The session's socket sits in the
//! taskbar's `poll` loop; with nothing changing on the server it never wakes up.
//!
//! - Closed flyout: outputs, server, capture devices and recording streams are watched (tray
//!   volume, microphone indicator); playback streams only while a remembered route exists.
//! - Open flyout: everything, and each burst of events becomes one pipelined refresh.
//! - Sliders: at most one volume request per control in flight; motion while it is out only
//!   replaces the next value, sent when the server acknowledged the previous one.
//! - Server gone: the socket's directory is watched with inotify (the socket coming back), and a
//!   retry timer backs off from 250 ms to 8 s (a socket-activated server keeps its socket, so
//!   no file event comes). Connected, neither runs.

use std::collections::HashMap;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::pulse::{
    self, mask, EventKind, Facility, Incoming, Reply, Request, Session, Snapshot, SourceInfo,
    SourceOutputInfo, Target, Vol,
};

use crate::routing::{self, Routes};

/// Stand-in socket for tests (`NFUA_TASKBAR_PULSE=/path/to/native`).
pub const STANDIN_VAR: &str = "NFUA_TASKBAR_PULSE";
/// The client name the server shows for the taskbar.
const APP_NAME: &str = "nfua-taskbar";
const APP_ID: &str = "io.github.nfuaos.taskbar";
/// Longest wait for a refresh the flyout opens with.
const OPEN_WAIT: Duration = Duration::from_millis(60);
/// First reconnect retry; each failed one doubles it up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(8);

/// The retry after one that waited `d`.
fn next_backoff(d: Duration) -> Duration {
    (d * 2).clamp(FIRST_BACKOFF, MAX_BACKOFF)
}

/// The socket the taskbar talks to: the stand-in, else the real server outside of tests, dry
/// runs and automated sessions.
pub fn socket_path() -> Option<PathBuf> {
    pulse::server_path(STANDIN_VAR, !crate::config::is_dryrun() && !cfg!(test))
}

/// A change shown before the server confirmed it, put back over a refresh that was already on
/// its way when the change was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Optimistic {
    SinkMute(String, bool),
    SourceMute(String, bool),
    StreamMute(u32, bool),
    RecMute(u32, bool),
    DefaultSink(String),
    DefaultSource(String),
}

/// Volume controls with back-pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Control {
    Master,
    Mic,
    Stream(u32),
    Rec(u32),
}

/// What changed for the taskbar after an event or a reply.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Changes {
    /// Tray volume or mute of the default output.
    pub master: bool,
    /// Microphone-in-use / recording indicator.
    pub mic: bool,
    /// Anything the open flyout shows.
    pub mixer: bool,
    /// Connected or lost the server.
    pub link: bool,
}

impl Changes {
    fn merge(&mut self, o: Changes) {
        self.master |= o.master;
        self.mic |= o.mic;
        self.mixer |= o.mixer;
        self.link |= o.link;
    }
}

// Refresh needs.
const NEED_SERVER: u8 = 1;
const NEED_SINKS: u8 = 2;
const NEED_SOURCES: u8 = 4;
const NEED_INPUTS: u8 = 8;
const NEED_OUTPUTS: u8 = 16;
const NEED_ALL: u8 = 31;

/// Node names of the taskbar's own microphone filters: never "an app using the microphone".
pub const OWN_FILTER_PREFIXES: [&str; 2] = ["nfua_mic_gate", "nfua_mic_ns"];

/// Recording streams that are not an app listening: peak meters and the microphone filters' own
/// capture side.
pub fn is_hidden_capture(props: &pulse::Proplist) -> bool {
    let node = props.str("node.name");
    props.str("media.name") == "Peak detect"
        || OWN_FILTER_PREFIXES.iter().any(|p| node.starts_with(p))
}

/// `(any app uses a microphone, a screen recorder records, sorted app names)` from the capture
/// devices and recording streams. Monitors of outputs, paused streams, ignored apps and the
/// taskbar's own filters do not count.
pub fn mic_capture_state(
    sources: &[SourceInfo],
    outputs: &[SourceOutputInfo],
    ignore: &[String],
    ignore_overlay_loopback: bool,
) -> (bool, bool, Vec<String>) {
    let mut caps: Vec<String> = Vec::new();
    let mut rec_active = false;
    for o in outputs {
        if o.corked || is_hidden_capture(&o.props) {
            continue;
        }
        if sources.iter().any(|s| s.index == o.source && s.is_monitor_source()) {
            continue;
        }
        let app_name = o.props.str("application.name");
        let app_bin = o.props.str("application.process.binary");
        let media_name = o.props.str("media.name");
        let who = if !app_bin.is_empty() {
            app_bin
        } else if !app_name.is_empty() {
            app_name
        } else {
            "?"
        };
        if ignore.iter().any(|ig| ig == who || ig == app_name) {
            continue;
        }
        if ignore_overlay_loopback
            && (app_name == "nfua-overlay-mic"
                || media_name.contains("nfua-overlay-mic")
                || app_bin == "pw-loopback")
        {
            continue;
        }
        if ["nfua-recorder", "gpu-screen-recorder"].iter().any(|r| app_name == *r || app_bin == *r) {
            rec_active = true;
        }
        if !caps.iter().any(|c| c == who) {
            caps.push(who.to_string());
        }
    }
    caps.sort();
    (!caps.is_empty(), rec_active, caps)
}

/// The one connection, its model and the taskbar-side policies on top.
pub struct AudioLink {
    path: Option<PathBuf>,
    session: Option<Session>,
    watch: Option<FileWatcher>,
    retry_at: Option<Instant>,
    backoff: Duration,
    snap: Snapshot,
    /// A full refresh arrived since connecting.
    synced: bool,
    flyout_open: bool,
    /// Outstanding refresh requests.
    refresh_tags: Vec<u32>,
    /// Refresh needed after the current one.
    need: u8,
    /// Volume request in flight per control, and the newest value waiting behind it.
    inflight: HashMap<Control, u32>,
    queued: HashMap<Control, Request>,
    routes_path: PathBuf,
    routes_sig: Option<FileSig>,
    routes: Routes,
    /// New streams to route once the stream list is fresh.
    route_new: Vec<u32>,
    route_all: bool,
    mic_ignore: Vec<String>,
    ignore_overlay_loopback: bool,
    mic_active: bool,
    rec_active: bool,
    master: Option<(u8, bool)>,
    /// Order of everything sent: optimistic changes newer than the refresh in flight survive it.
    seq: u64,
    refresh_seq: u64,
    optimistic: Vec<(u64, Optimistic)>,
    /// Last audible volume per control (`sink:`, `source:`, `in:`, `out:`), for the balance
    /// after a drag through 0 %.
    balance: HashMap<String, Vol>,
}

impl AudioLink {
    /// Connect when a server is allowed and reachable; otherwise wait for it quietly.
    pub fn start(mic_ignore: Vec<String>) -> Self {
        Self::with_paths(socket_path(), routing::routes_path(), mic_ignore)
    }

    /// A link to the server at `path` (none: never connect) with remembered routes in
    /// `routes_path`.
    pub fn with_paths(path: Option<PathBuf>, routes_path: PathBuf, mic_ignore: Vec<String>) -> Self {
        let mut link = Self {
            path,
            session: None,
            watch: None,
            retry_at: None,
            backoff: FIRST_BACKOFF,
            snap: Snapshot::default(),
            synced: false,
            flyout_open: false,
            refresh_tags: Vec::new(),
            need: 0,
            inflight: HashMap::new(),
            queued: HashMap::new(),
            routes: routing::load(&routes_path),
            routes_sig: config::signature(&routes_path),
            routes_path,
            route_new: Vec::new(),
            route_all: false,
            mic_ignore,
            ignore_overlay_loopback: false,
            mic_active: false,
            rec_active: false,
            master: None,
            seq: 0,
            refresh_seq: 0,
            optimistic: Vec::new(),
            balance: HashMap::new(),
        };
        link.try_connect();
        link
    }

    /// The server's socket (the stand-in in tests), if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn connected(&self) -> bool {
        self.session.is_some()
    }

    /// The latest model.
    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    pub fn routes(&self) -> &Routes {
        &self.routes
    }

    /// Default output level (0–100 shown, may be boosted above) and mute, once known.
    pub fn master(&self) -> Option<(u8, bool)> {
        self.master
    }

    /// `(microphone in use, screen recording)`.
    pub fn mic_state(&self) -> (bool, bool) {
        (self.mic_active, self.rec_active)
    }

    /// No volume request is waiting for the server.
    pub fn settled(&self) -> bool {
        self.inflight.is_empty() && self.queued.is_empty()
    }

    /// Socket to poll (`-1` while disconnected) and its events.
    pub fn session_fd(&self) -> (RawFd, i16) {
        match &self.session {
            Some(s) => (
                s.fd(),
                libc::POLLIN | if s.wants_write() { libc::POLLOUT } else { 0 },
            ),
            None => (-1, 0),
        }
    }

    /// The inotify descriptor watching for the server's socket while disconnected.
    pub fn watch_fd(&self) -> RawFd {
        if self.session.is_some() {
            return -1;
        }
        self.watch.as_ref().map_or(-1, FileWatcher::as_raw_fd)
    }

    /// Milliseconds until the next reconnect attempt (`None` while connected).
    pub fn retry_timeout_ms(&self) -> Option<i32> {
        let at = self.retry_at?;
        Some(at.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32)
    }

    fn base_mask(&self) -> u32 {
        let mut m = mask::SINK | mask::SERVER | mask::SOURCE | mask::SOURCE_OUTPUT;
        if !self.routes.is_empty() {
            m |= mask::SINK_INPUT;
        }
        if self.flyout_open {
            m |= mask::SINK_INPUT | mask::CARD;
        }
        m
    }

    fn try_connect(&mut self) -> Changes {
        let Some(path) = self.path.clone() else {
            return Changes::default();
        };
        match Session::connect(&path, APP_NAME, APP_ID, self.base_mask()) {
            Ok(s) => {
                self.session = Some(s);
                self.watch = None;
                self.retry_at = None;
                self.backoff = FIRST_BACKOFF;
                self.synced = false;
                self.inflight.clear();
                self.queued.clear();
                self.refresh_tags.clear();
                self.need = NEED_ALL;
                self.route_all = true;
                self.request_refresh();
                Changes { link: true, ..Default::default() }
            }
            Err(_) => {
                self.arm_reconnect(&path);
                Changes::default()
            }
        }
    }

    /// Wait for the server: the watch sees a socket that is created again, the timer covers one
    /// that never went away (socket activation) or refused for a moment.
    fn arm_reconnect(&mut self, path: &Path) {
        if self.watch.is_none() {
            // The watch needs the directory; the server's own runtime directory is private.
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                let _ = DirBuilder::new().recursive(true).mode(0o700).create(dir);
            }
            self.watch = FileWatcher::new(&[path.to_path_buf()]).ok();
        }
        self.retry_at = Some(Instant::now() + self.backoff);
        self.backoff = next_backoff(self.backoff);
    }

    fn lose(&mut self) -> Changes {
        self.session = None;
        self.synced = false;
        self.refresh_tags.clear();
        self.inflight.clear();
        self.queued.clear();
        self.optimistic.clear();
        let had = self.master.take().is_some();
        let mic = self.mic_active || self.rec_active;
        self.mic_active = false;
        self.rec_active = false;
        if let Some(p) = self.path.clone() {
            self.arm_reconnect(&p);
        }
        Changes { link: true, master: had, mic, mixer: self.flyout_open }
    }

    /// The watched directory changed: the socket may be back.
    pub fn on_watch_ready(&mut self) -> Changes {
        if let Some(w) = self.watch.as_mut() {
            w.drain_changes();
        }
        if self.session.is_none() && self.path.as_ref().is_some_and(|p| p.exists()) {
            return self.try_connect();
        }
        Changes::default()
    }

    /// Reconnect attempt when the back-off timer is due.
    pub fn on_tick(&mut self) -> Changes {
        if self.session.is_none() && self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.retry_at = None;
            return self.try_connect();
        }
        Changes::default()
    }

    /// The session's socket is readable or writable.
    pub fn on_session_ready(&mut self, revents: i16) -> Changes {
        let Some(s) = self.session.as_mut() else {
            return Changes::default();
        };
        if revents & libc::POLLOUT != 0 && s.on_writable().is_err() {
            return self.lose();
        }
        if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            return Changes::default();
        }
        match s.on_readable() {
            Ok(incoming) => self.absorb(incoming),
            Err(_) => self.lose(),
        }
    }

    fn absorb(&mut self, incoming: Vec<Incoming>) -> Changes {
        let mut ch = Changes::default();
        for inc in incoming {
            match inc {
                Incoming::Event { facility, kind, index } => self.on_event(facility, kind, index),
                Incoming::Reply { tag, result } => ch.merge(self.on_reply(tag, result)),
            }
        }
        if self.refresh_tags.is_empty() && self.need != 0 {
            self.request_refresh();
        }
        ch
    }

    fn on_event(&mut self, facility: Facility, kind: EventKind, index: u32) {
        if self.flyout_open {
            // One pipelined refresh for the whole burst; routes as with the flyout closed.
            self.need = NEED_ALL;
            match facility {
                Facility::SinkInput if kind == EventKind::New => self.route_new.push(index),
                Facility::Server if !self.routes.is_empty() => self.route_all = true,
                Facility::Sink if kind == EventKind::New && !self.routes.is_empty() => self.route_all = true,
                _ => {}
            }
            return;
        }
        match facility {
            Facility::Server => {
                self.need |= NEED_SERVER | NEED_SINKS | NEED_SOURCES;
                if !self.routes.is_empty() {
                    self.need |= NEED_INPUTS;
                    self.route_all = true;
                }
            }
            Facility::Sink => {
                self.need |= NEED_SINKS;
                if kind == EventKind::New && !self.routes.is_empty() {
                    self.need |= NEED_INPUTS;
                    self.route_all = true;
                }
            }
            Facility::Source | Facility::SourceOutput => self.need |= NEED_SOURCES | NEED_OUTPUTS,
            // Changes of running streams are left alone, so moving one by hand elsewhere sticks.
            Facility::SinkInput if kind == EventKind::New && !self.routes.is_empty() => {
                self.need |= NEED_INPUTS | NEED_SINKS;
                self.route_new.push(index);
            }
            _ => {}
        }
    }

    fn request_refresh(&mut self) {
        let need = std::mem::take(&mut self.need);
        if need == 0 {
            return;
        }
        let mut reqs = Vec::new();
        for (bit, req) in [
            (NEED_SERVER, Request::ServerInfo),
            (NEED_SINKS, Request::Sinks),
            (NEED_SOURCES, Request::Sources),
            (NEED_INPUTS, Request::SinkInputs),
            (NEED_OUTPUTS, Request::SourceOutputs),
        ] {
            if need & bit != 0 {
                reqs.push(req);
            }
        }
        let Some(s) = self.session.as_mut() else { return };
        match s.send_all(&reqs) {
            Ok(tags) => {
                self.refresh_tags.extend(tags);
                self.seq += 1;
                self.refresh_seq = self.seq;
            }
            Err(_) => self.need = need,
        }
    }

    fn on_reply(&mut self, tag: u32, result: Result<Reply, u32>) -> Changes {
        if let Some(pos) = self.refresh_tags.iter().position(|&t| t == tag) {
            self.refresh_tags.swap_remove(pos);
            if let Ok(r) = result {
                self.snap.absorb(r);
            }
            if self.refresh_tags.is_empty() {
                self.synced = true;
                return self.after_refresh();
            }
            return Changes::default();
        }
        let ctl = self.inflight.iter().find(|(_, &t)| t == tag).map(|(c, _)| *c);
        if let Some(c) = ctl {
            self.inflight.remove(&c);
            if let Some(next) = self.queued.remove(&c) {
                self.send_volume(c, next);
            }
        }
        Changes::default()
    }

    /// Derived state after a refresh completed.
    fn after_refresh(&mut self) -> Changes {
        let mut ch = Changes { mixer: self.flyout_open, ..Default::default() };
        // Changes sent after this refresh went out are not in it yet.
        let done = self.refresh_seq;
        self.optimistic.retain(|(s, _)| *s > done);
        for (_, o) in self.optimistic.clone() {
            self.apply_optimistic(&o);
        }
        self.prune_balance();
        let master = self.snap.default_sink().map(|s| {
            let pct = Vol(s.volume.clone()).pct().min(255) as u8;
            (pct, s.mute)
        });
        // While a master drag is out, the server's echo is older than the thumb.
        if master != self.master && !self.inflight.contains_key(&Control::Master) {
            self.master = master;
            ch.master = true;
        }
        let (mic, rec, _) = mic_capture_state(
            &self.snap.sources,
            &self.snap.source_outputs,
            &self.mic_ignore,
            self.ignore_overlay_loopback,
        );
        if (mic, rec) != (self.mic_active, self.rec_active) {
            self.mic_active = mic;
            self.rec_active = rec;
            ch.mic = true;
        }
        self.apply_routes();
        ch
    }

    fn apply_optimistic(&mut self, o: &Optimistic) {
        let snap = &mut self.snap;
        match o {
            Optimistic::SinkMute(n, m) => {
                if let Some(d) = snap.sinks.iter_mut().find(|d| &d.name == n) {
                    d.mute = *m;
                }
            }
            Optimistic::SourceMute(n, m) => {
                if let Some(d) = snap.sources.iter_mut().find(|d| &d.name == n) {
                    d.mute = *m;
                }
            }
            Optimistic::StreamMute(i, m) => {
                if let Some(d) = snap.sink_inputs.iter_mut().find(|d| d.index == *i) {
                    d.mute = *m;
                }
            }
            Optimistic::RecMute(i, m) => {
                if let Some(d) = snap.source_outputs.iter_mut().find(|d| d.index == *i) {
                    d.mute = *m;
                }
            }
            Optimistic::DefaultSink(n) => snap.server.default_sink.clone_from(n),
            Optimistic::DefaultSource(n) => snap.server.default_source.clone_from(n),
        }
    }

    /// Remember a change just sent until a refresh sent after it arrives.
    fn optimistic(&mut self, o: Optimistic) {
        if self.session.is_none() {
            return;
        }
        self.seq += 1;
        self.optimistic.retain(|(_, old)| !same_target(old, &o));
        self.optimistic.push((self.seq, o));
    }

    /// `cur` at `pct`, keeping its balance. The balance is remembered and scaled from directly
    /// while `cur` is only this link's own scaled copy of it, so a drag through 0 % (or down to
    /// a few percent, where rounding eats the ratio) gives it back unchanged.
    fn scale_kept(&mut self, key: String, cur: &Vol, pct: u16) -> Vol {
        let own_copy = self.balance.get(&key).is_some_and(|b| {
            b.0.len() == cur.0.len() && (cur.max() == 0 || b.scaled_to(cur.pct()) == *cur)
        });
        if !own_copy && cur.max() > 0 {
            // Set elsewhere (or first seen): that is the balance now.
            self.balance.insert(key.clone(), cur.clone());
        }
        match self.balance.get(&key) {
            Some(b) if b.0.len() == cur.0.len() => b.scaled_to(pct),
            _ => cur.scaled_to(pct),
        }
    }

    /// Forget balances of devices and streams that are gone.
    fn prune_balance(&mut self) {
        let snap = &self.snap;
        self.balance.retain(|k, _| match k.split_once(':') {
            Some(("sink", n)) => snap.sinks.iter().any(|d| d.name == n),
            Some(("source", n)) => snap.sources.iter().any(|d| d.name == n),
            Some(("in", i)) => snap.sink_inputs.iter().any(|d| d.index.to_string() == i),
            Some(("out", i)) => snap.source_outputs.iter().any(|d| d.index.to_string() == i),
            _ => false,
        });
    }

    fn apply_routes(&mut self) {
        // A stream or output announced after this refresh went out is not in it yet: keep the
        // request for the refresh that follows.
        if self.need & (NEED_INPUTS | NEED_SINKS) != 0 {
            return;
        }
        let all = std::mem::take(&mut self.route_all);
        let new = std::mem::take(&mut self.route_new);
        if self.routes.is_empty() || (!all && new.is_empty()) {
            return;
        }
        let streams = routing::native_streams(&self.snap.sink_inputs);
        let sinks = routing::native_sinks(&self.snap.sinks);
        let mut moves = Vec::new();
        if all {
            moves = routing::plan_refs(&self.routes, &streams, &sinks, None);
        } else {
            for i in new {
                moves.extend(routing::plan_refs(&self.routes, &streams, &sinks, Some(i as i64)));
            }
        }
        let reqs: Vec<Request> = moves
            .into_iter()
            .filter_map(|m| {
                Some(Request::MoveSinkInput(u32::try_from(m.index).ok()?, Target::Name(m.sink)))
            })
            .collect();
        if let Some(s) = self.session.as_mut() {
            let _ = s.send_all(&reqs);
        }
    }

    /// The flyout opened or closed: widen or narrow the subscription. Opening waits (briefly)
    /// for a fresh model so the flyout shows the server's state, not a stale cache.
    pub fn set_flyout_open(&mut self, open: bool) {
        if self.flyout_open == open {
            return;
        }
        self.flyout_open = open;
        let m = self.base_mask();
        let Some(s) = self.session.as_mut() else { return };
        if s.set_mask(m).is_err() {
            self.lose();
            return;
        }
        if open {
            self.need = NEED_ALL;
            self.wait_refresh(OPEN_WAIT);
        }
    }

    /// Ask for a full refresh and wait for it (at most `timeout`).
    pub fn wait_refresh(&mut self, timeout: Duration) -> Changes {
        self.need |= NEED_ALL;
        if self.refresh_tags.is_empty() {
            self.request_refresh();
        }
        let mut ch = Changes::default();
        let deadline = Instant::now() + timeout;
        while !self.refresh_tags.is_empty() {
            let Some(s) = self.session.as_mut() else { break };
            let last = *self.refresh_tags.last().unwrap_or(&0);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match s.wait_for(last, left) {
                Ok(inc) => ch.merge(self.absorb(inc)),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                Err(_) => {
                    ch.merge(self.lose());
                    break;
                }
            }
        }
        ch
    }

    /// Re-read `app-routing.json` when it changed; widen the subscription when routes appear.
    pub fn sync_routes(&mut self) {
        let sig = config::signature(&self.routes_path);
        if sig == self.routes_sig {
            return;
        }
        self.routes_sig = sig;
        self.routes = routing::load(&self.routes_path);
        let m = self.base_mask();
        if let Some(s) = self.session.as_mut() {
            let _ = s.set_mask(m);
        }
        if !self.routes.is_empty() {
            self.need |= NEED_INPUTS | NEED_SINKS;
            self.route_all = true;
            if self.refresh_tags.is_empty() {
                self.request_refresh();
            }
        }
    }

    pub fn update_mic_policy(&mut self, ignore: Vec<String>, ignore_overlay_loopback: bool) {
        if ignore != self.mic_ignore || ignore_overlay_loopback != self.ignore_overlay_loopback {
            self.mic_ignore = ignore;
            self.ignore_overlay_loopback = ignore_overlay_loopback;
            self.need |= NEED_SOURCES | NEED_OUTPUTS;
            if self.refresh_tags.is_empty() {
                self.request_refresh();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Actions
    // -----------------------------------------------------------------------

    fn send(&mut self, req: Request) {
        let failed = match self.session.as_mut() {
            Some(s) => s.send(req).is_err(),
            None => false,
        };
        if failed {
            self.lose();
        }
    }

    fn send_volume(&mut self, c: Control, req: Request) {
        if self.inflight.contains_key(&c) {
            self.queued.insert(c, req);
            return;
        }
        let Some(s) = self.session.as_mut() else { return };
        match s.send(req) {
            Ok(tag) => {
                self.inflight.insert(c, tag);
            }
            Err(_) => {
                self.lose();
            }
        }
    }

    fn sink_vol(&self, name: &str) -> Vol {
        Vol(self.snap.sinks.iter().find(|s| s.name == name).map(|s| s.volume.clone()).unwrap_or_default())
    }

    /// Default output to `pct` percent, keeping its balance; unmutes it (a volume change means
    /// the user wants to hear it).
    pub fn set_master(&mut self, pct: u16, unmute: bool) {
        let def = self.snap.server.default_sink.clone();
        let cur = self.sink_vol(&def);
        let vol = self.scale_kept(format!("sink:{def}"), &cur, pct).0;
        let target = Target::Name(if def.is_empty() { "@DEFAULT_SINK@".into() } else { def.clone() });
        if let Some(s) = self.snap.sinks.iter_mut().find(|s| s.name == def) {
            s.volume = vol.clone();
            if unmute {
                s.mute = false;
            }
        }
        self.master = Some((pct.min(255) as u8, if unmute { false } else { self.master.is_some_and(|m| m.1) }));
        if unmute {
            self.send(Request::SetSinkMute(target.clone(), false));
            self.optimistic(Optimistic::SinkMute(def, false));
        }
        self.send_volume(Control::Master, Request::SetSinkVolume(target, vol));
    }

    pub fn set_master_mute(&mut self, muted: bool) {
        let def = self.snap.server.default_sink.clone();
        if let Some(s) = self.snap.sinks.iter_mut().find(|s| s.name == def) {
            s.mute = muted;
        }
        if let Some(m) = self.master.as_mut() {
            m.1 = muted;
        }
        let target = Target::Name(if def.is_empty() { "@DEFAULT_SINK@".into() } else { def.clone() });
        self.send(Request::SetSinkMute(target, muted));
        self.optimistic(Optimistic::SinkMute(def, muted));
    }

    pub fn set_default_sink(&mut self, name: &str) {
        self.snap.server.default_sink = name.to_string();
        self.send(Request::SetDefaultSink(name.to_string()));
        self.optimistic(Optimistic::DefaultSink(name.to_string()));
    }

    pub fn set_default_source(&mut self, name: &str) {
        self.snap.server.default_source = name.to_string();
        self.send(Request::SetDefaultSource(name.to_string()));
        self.optimistic(Optimistic::DefaultSource(name.to_string()));
    }

    pub fn move_stream(&mut self, index: u32, sink: &str) {
        self.send(Request::MoveSinkInput(index, Target::Name(sink.to_string())));
    }

    pub fn move_rec(&mut self, index: u32, source: &str) {
        self.send(Request::MoveSourceOutput(index, Target::Name(source.to_string())));
    }

    pub fn set_stream(&mut self, index: u32, pct: u16, unmute: bool) {
        let Some(cur) = self.snap.sink_inputs.iter().find(|s| s.index == index).map(|s| Vol(s.volume.clone())) else {
            return;
        };
        let vol = self.scale_kept(format!("in:{index}"), &cur, pct).0;
        let Some(si) = self.snap.sink_inputs.iter_mut().find(|s| s.index == index) else {
            return;
        };
        si.volume = vol.clone();
        let was_muted = si.mute;
        if unmute {
            si.mute = false;
        }
        if unmute && was_muted {
            self.send(Request::SetSinkInputMute(index, false));
            self.optimistic(Optimistic::StreamMute(index, false));
        }
        self.send_volume(Control::Stream(index), Request::SetSinkInputVolume(index, vol));
    }

    pub fn set_stream_mute(&mut self, index: u32, muted: bool) {
        if let Some(si) = self.snap.sink_inputs.iter_mut().find(|s| s.index == index) {
            si.mute = muted;
        }
        self.send(Request::SetSinkInputMute(index, muted));
        self.optimistic(Optimistic::StreamMute(index, muted));
    }

    pub fn set_mic(&mut self, pct: u16, unmute: bool) {
        let def = self.snap.server.default_source.clone();
        let Some(cur) = self.snap.sources.iter().find(|s| s.name == def).map(|s| Vol(s.volume.clone())) else {
            return;
        };
        let vol = self.scale_kept(format!("source:{def}"), &cur, pct).0;
        let Some(src) = self.snap.sources.iter_mut().find(|s| s.name == def) else {
            return;
        };
        src.volume = vol.clone();
        let was_muted = src.mute;
        if unmute {
            src.mute = false;
        }
        let target = Target::Name(def.clone());
        if unmute && was_muted {
            self.send(Request::SetSourceMute(target.clone(), false));
            self.optimistic(Optimistic::SourceMute(def, false));
        }
        self.send_volume(Control::Mic, Request::SetSourceVolume(target, vol));
    }

    pub fn set_mic_mute(&mut self, muted: bool) {
        let def = self.snap.server.default_source.clone();
        if let Some(src) = self.snap.sources.iter_mut().find(|s| s.name == def) {
            src.mute = muted;
        }
        let target = Target::Name(if def.is_empty() { "@DEFAULT_SOURCE@".into() } else { def.clone() });
        self.send(Request::SetSourceMute(target, muted));
        self.optimistic(Optimistic::SourceMute(def, muted));
    }

    pub fn set_rec(&mut self, index: u32, pct: u16, unmute: bool) {
        let Some(cur) = self.snap.source_outputs.iter().find(|s| s.index == index).map(|s| Vol(s.volume.clone())) else {
            return;
        };
        let vol = self.scale_kept(format!("out:{index}"), &cur, pct).0;
        let Some(so) = self.snap.source_outputs.iter_mut().find(|s| s.index == index) else {
            return;
        };
        so.volume = vol.clone();
        let was_muted = so.mute;
        if unmute {
            so.mute = false;
        }
        if unmute && was_muted {
            self.send(Request::SetSourceOutputMute(index, false));
            self.optimistic(Optimistic::RecMute(index, false));
        }
        self.send_volume(Control::Rec(index), Request::SetSourceOutputVolume(index, vol));
    }

    pub fn set_rec_mute(&mut self, index: u32, muted: bool) {
        if let Some(so) = self.snap.source_outputs.iter_mut().find(|s| s.index == index) {
            so.mute = muted;
        }
        self.send(Request::SetSourceOutputMute(index, muted));
        self.optimistic(Optimistic::RecMute(index, muted));
    }

    /// Remember `sink` for app `key` (or forget it with `None`) and move its running streams.
    pub fn route_app(&mut self, key: &str, sink: Option<&str>) {
        if let Err(e) = routing::remember(&self.routes_path, key, sink) {
            eprintln!("nfua-taskbar: the output of {key} was not saved: {e}");
        }
        let target = sink.unwrap_or(routing::DEFAULT_SINK).to_string();
        let idx: Vec<u32> = self
            .snap
            .sink_inputs
            .iter()
            .filter(|si| routing::stream_key_props(&si.props) == key)
            .map(|si| si.index)
            .collect();
        for i in idx {
            self.move_stream(i, &target);
        }
        self.sync_routes();
    }
}

/// Both changes set the same thing (the newer one replaces the older).
fn same_target(a: &Optimistic, b: &Optimistic) -> bool {
    use Optimistic::*;
    match (a, b) {
        (SinkMute(x, _), SinkMute(y, _)) | (SourceMute(x, _), SourceMute(y, _)) => x == y,
        (StreamMute(x, _), StreamMute(y, _)) | (RecMute(x, _), RecMute(y, _)) => x == y,
        (DefaultSink(_), DefaultSink(_)) | (DefaultSource(_), DefaultSource(_)) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::pulse::fake::{FakeServer, FakeState, TestDir};

    /// A private temp directory (`.path()`), removed at the end of the test.
    fn dir(tag: &str) -> TestDir {
        TestDir::new(&format!("tb-link-{tag}")).unwrap()
    }

    impl AudioLink {
        fn with_path(path: Option<PathBuf>, mic_ignore: Vec<String>) -> Self {
            let routes = path.as_ref().map_or_else(
                || std::env::temp_dir().join("nfua-tb-link-none/app-routing.json"),
                |p| p.with_file_name("app-routing.json"),
            );
            Self::with_paths(path, routes, mic_ignore)
        }
    }

    /// Pump the link until `ok` (each step polls its socket like the taskbar loop does).
    fn pump(link: &mut AudioLink, mut ok: impl FnMut(&AudioLink) -> bool) -> Changes {
        let mut all = Changes::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ok(link) {
            assert!(Instant::now() < deadline, "timed out");
            let (fd, ev) = link.session_fd();
            let wfd = link.watch_fd();
            let mut fds = [
                libc::pollfd { fd, events: ev, revents: 0 },
                libc::pollfd { fd: wfd, events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: two valid pollfds (negative fds are ignored by poll).
            unsafe { libc::poll(fds.as_mut_ptr(), 2, 50) };
            if fds[0].revents != 0 {
                all.merge(link.on_session_ready(fds[0].revents));
            }
            if fds[1].revents != 0 {
                all.merge(link.on_watch_ready());
            }
            all.merge(link.on_tick());
        }
        all
    }

    fn quiet(link: &AudioLink, ms: i32) -> bool {
        let (fd, ev) = link.session_fd();
        let mut p = libc::pollfd { fd, events: ev, revents: 0 };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, ms) == 0 }
    }

    #[test]
    fn unit_tests_never_reach_the_real_server() {
        if std::env::var_os(STANDIN_VAR).is_none() {
            assert_eq!(socket_path(), None);
        }
    }

    #[test]
    fn tray_follows_external_changes_and_idles_silently() {
        let d = dir("tray");
        let srv = FakeServer::start(&d.path().join("native"), FakeState::typical()).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        assert!(link.connected());
        pump(&mut link, |l| l.master().is_some());
        assert_eq!(link.master(), Some((60, false)));
        // Closed flyout without routes: no stream events subscribed.
        assert!(srv.log().contains(&"subscribe 0x8b".to_string()), "{:?}", srv.log());
        assert!(quiet(&link, 100), "idle link must not wake up");

        // Another app changes the default output: the tray follows.
        let mut other = pulse::Client::connect(srv.path(), "o", "o").unwrap();
        other.act(Request::SetSinkVolume(Target::Name("spk".into()), Vol::flat(2, 25).0)).unwrap();
        let ch = pump(&mut link, |l| l.master() == Some((25, false)));
        assert!(ch.master);
        other.act(Request::SetSinkMute(Target::Name("spk".into()), true)).unwrap();
        pump(&mut link, |l| l.master() == Some((25, true)));
        other.act(Request::SetDefaultSink("hp".into())).unwrap();
        pump(&mut link, |l| l.master() == Some((40, false)));
        // A stream change is not even delivered while the flyout is closed.
        srv.state().add_sink_input(10, "Player", "player", 1, 50);
        other.act(Request::SetSinkInputMute(10, true)).unwrap();
        assert!(quiet(&link, 100));
    }

    #[test]
    fn set_master_unmutes_and_keeps_balance() {
        let d = dir("master");
        let mut st = FakeState::typical();
        st.sinks[0].mute = true;
        st.sinks[0].volume = vec![0x10000, 0x8000];
        let srv = FakeServer::start(&d.path().join("native"), st).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        pump(&mut link, |l| l.master().is_some());
        srv.clear_log();
        link.set_master(50, true);
        pump(&mut link, |l| l.settled());
        assert_eq!(srv.log(), ["set-sink-mute spk 0", "set-sink-volume spk 50%"]);
        let s = &srv.state().sinks[0];
        assert!(!s.mute);
        assert_eq!(s.volume, vec![0x8000, 0x4000], "balance kept");
    }

    #[test]
    fn slider_drag_has_one_request_in_flight() {
        let d = dir("drag");
        let srv = FakeServer::start(&d.path().join("native"), FakeState::typical()).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        pump(&mut link, |l| l.master().is_some());
        srv.clear_log();
        for pct in [61, 62, 63, 64, 65, 66, 67, 68, 69, 70] {
            link.set_master(pct, false);
        }
        pump(&mut link, |l| l.settled());
        let log = srv.log();
        assert!(log.len() <= 2, "motion events must coalesce: {log:?}");
        assert_eq!(log.last().map(String::as_str), Some("set-sink-volume spk 70%"));
        assert_eq!(link.master(), Some((70, false)));
    }

    #[test]
    fn routes_follow_new_streams_and_reconnect_after_restart() {
        let d = dir("routes");
        let routes = d.path().join("cfg/app-routing.json");
        routing::remember(&routes, "voice-app", Some("hp")).unwrap();
        let sock = d.path().join("run/native");
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let mut st = FakeState::typical();
        st.add_sink_input(10, "Voice", "voice-app", 1, 50);
        let srv = FakeServer::start(&sock, st).unwrap();
        let mut link = AudioLink::with_paths(Some(sock.clone()), routes, vec![]);
        assert_eq!(link.routes().get("voice-app").map(String::as_str), Some("hp"));
        // Connect: every stream goes to its remembered output.
        pump(&mut link, |_| srv.log().iter().any(|l| l == "move-sink-input 10 hp"));
        // A new stream of the same app.
        srv.state().add_sink_input(11, "Voice", "voice-app", 1, 50);
        srv.push_event(0x02, 11);
        pump(&mut link, |_| srv.log().iter().any(|l| l == "move-sink-input 11 hp"));

        // The server goes away and comes back: the link reconnects on its own.
        let st = srv.state().clone();
        drop(srv);
        pump(&mut link, |l| !l.connected());
        assert!(link.watch_fd() >= 0, "waits with inotify");
        assert!(link.retry_timeout_ms().is_some(), "and a retry timer");
        let srv = FakeServer::start(&sock, st).unwrap();
        let ch = pump(&mut link, |l| l.connected() && l.master().is_some());
        assert!(ch.link);
        assert_eq!((link.watch_fd(), link.retry_timeout_ms()), (-1, None), "connected: no wakeups");
        drop(srv);
    }

    #[test]
    fn reconnect_backoff_doubles_to_a_cap() {
        let mut d = Duration::ZERO;
        let mut seen = Vec::new();
        for _ in 0..8 {
            d = if d.is_zero() { FIRST_BACKOFF } else { next_backoff(d) };
            seen.push(d.as_millis());
        }
        assert_eq!(seen, [250, 500, 1000, 2000, 4000, 8000, 8000, 8000]);
    }

    #[test]
    fn reconnects_when_the_socket_never_goes_away() {
        // A socket-activated server restarting: the socket file stays, so the directory watch
        // sees nothing, and for a moment connections are closed at once.
        let d = dir("activated");
        let srv = FakeServer::start(&d.path().join("native"), FakeState::typical()).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        pump(&mut link, |l| l.master().is_some());
        srv.refuse(true);
        srv.drop_clients();
        pump(&mut link, |l| !l.connected());
        assert!(link.retry_timeout_ms().is_some_and(|ms| ms <= 250), "first retry soon");
        // Refused retries back off.
        let t = Instant::now();
        pump(&mut link, |l| t.elapsed() > Duration::from_millis(900) || l.connected());
        assert!(!link.connected());
        assert!(link.backoff > Duration::from_millis(500), "{:?}", link.backoff);
        srv.refuse(false);
        let ch = pump(&mut link, |l| l.connected() && l.master().is_some());
        assert!(ch.link);
        assert_eq!((link.watch_fd(), link.retry_timeout_ms()), (-1, None), "connected: no wakeups");
        assert_eq!(link.backoff, FIRST_BACKOFF);
    }

    #[test]
    fn the_socket_directory_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("perm");
        let sock = d.path().join("rt/pulse/native");
        let link = AudioLink::with_path(Some(sock.clone()), vec![]);
        assert!(!link.connected());
        for p in [d.path().join("rt"), d.path().join("rt/pulse")] {
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", p.display());
        }
    }

    #[test]
    fn a_stream_announced_during_a_refresh_still_gets_its_route() {
        let d = dir("race");
        let routes = d.path().join("cfg/app-routing.json");
        routing::remember(&routes, "voice-app", Some("hp")).unwrap();
        let srv = FakeServer::start(&d.path().join("native"), FakeState::typical()).unwrap();
        let mut link = AudioLink::with_paths(Some(srv.path().to_path_buf()), routes, vec![]);
        pump(&mut link, |l| l.synced && l.refresh_tags.is_empty());
        // A refresh of the outputs goes out, then a stream starts and its event is read before
        // that refresh's reply, which cannot list it.
        link.need = NEED_SINKS;
        link.request_refresh();
        srv.state().add_sink_input(11, "Voice", "voice-app", 1, 50);
        link.on_event(Facility::SinkInput, EventKind::New, 11);
        pump(&mut link, |_| srv.log().iter().any(|l| l == "move-sink-input 11 hp"));
    }

    #[test]
    fn a_new_output_is_routed_to_with_the_flyout_open() {
        let d = dir("newsink");
        let routes = d.path().join("cfg/app-routing.json");
        routing::remember(&routes, "voice-app", Some("usb")).unwrap();
        let mut st = FakeState::typical();
        st.add_sink_input(10, "Voice", "voice-app", 1, 50);
        let srv = FakeServer::start(&d.path().join("native"), st).unwrap();
        let mut link = AudioLink::with_paths(Some(srv.path().to_path_buf()), routes, vec![]);
        pump(&mut link, |l| l.synced && l.refresh_tags.is_empty());
        link.set_flyout_open(true);
        assert!(!srv.log().iter().any(|l| l.starts_with("move-sink-input")));
        // The remembered headset is plugged in while the flyout is open.
        srv.state().add_sink(5, "usb", "USB Headset", 50);
        srv.push_event(0x00, 5);
        pump(&mut link, |_| srv.log().iter().any(|l| l == "move-sink-input 10 usb"));
    }

    #[test]
    fn optimistic_changes_survive_a_refresh_already_on_its_way() {
        let d = dir("optimistic");
        let srv = FakeServer::start(&d.path().join("native"), FakeState::typical()).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        pump(&mut link, |l| l.master() == Some((60, false)) && l.refresh_tags.is_empty());
        // This refresh was sent before the clicks below, so it still shows the old state.
        link.need = NEED_SERVER | NEED_SINKS | NEED_SOURCES;
        link.request_refresh();
        link.set_master_mute(true);
        link.set_mic_mute(true);
        let mut flips = 0;
        pump(&mut link, |l| {
            if l.master().is_some_and(|m| !m.1) || !l.snapshot().default_source().is_some_and(|s| s.mute) {
                flips += 1;
            }
            l.refresh_tags.is_empty() && l.optimistic.is_empty()
        });
        assert_eq!(flips, 0, "never shown unmuted again");
        assert!(srv.state().sinks[0].mute && srv.state().sources[0].mute);

        link.need = NEED_SERVER;
        link.request_refresh();
        link.set_default_sink("hp");
        let mut flips = 0;
        pump(&mut link, |l| {
            if l.snapshot().server.default_sink != "hp" {
                flips += 1;
            }
            l.refresh_tags.is_empty() && l.optimistic.is_empty()
        });
        assert_eq!(flips, 0);
        assert_eq!(link.master(), Some((40, false)));
    }

    #[test]
    fn balance_survives_a_drag_through_zero() {
        let d = dir("balance");
        let mut st = FakeState::typical();
        st.sinks[0].volume = vec![0x10000, 0x8000];
        st.add_sink_input(10, "Player", "player", 1, 0);
        st.sink_inputs[0].volume = vec![0x4000, 0x10000];
        let srv = FakeServer::start(&d.path().join("native"), st).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        pump(&mut link, |l| l.master().is_some());
        link.set_flyout_open(true);
        for pct in [40, 10, 0] {
            link.set_master(pct, false);
            link.set_stream(10, pct, false);
        }
        pump(&mut link, |l| l.settled());
        assert_eq!(srv.state().sinks[0].volume, vec![0, 0]);
        // The server's echo of the silence arrives before the drag goes up again.
        pump(&mut link, |l| l.snapshot().sinks[0].volume == [0, 0] && l.refresh_tags.is_empty());
        link.set_master(50, false);
        link.set_stream(10, 100, false);
        pump(&mut link, |l| l.settled());
        assert_eq!(srv.state().sinks[0].volume, vec![0x8000, 0x4000], "balance kept");
        assert_eq!(srv.state().sink_inputs[0].volume, vec![0x4000, 0x10000]);
    }

    #[test]
    fn a_test_binary_never_resolves_the_real_socket_without_session_markers() {
        use nfua_common_rs::pulse::client::{server_path_in, Probe};
        let rt = dir("rt");
        // No automation or harness variables at all: only what a plain shell might have.
        let vars = vec![("XDG_RUNTIME_DIR".into(), rt.path().as_os_str().to_owned()), ("HOME".into(), "/nonexistent".into())];
        let me = Probe { vars: vars.clone(), exe: std::env::current_exe().ok(), args: vec!["t".into()] };
        assert!(me.under_test(), "{:?}", me.exe);
        assert_eq!(server_path_in(STANDIN_VAR, true, &me), None);
        assert!(Probe::current().under_test());
        // The same environment in the installed program does use the server.
        let app = Probe {
            vars,
            exe: Some("/usr/libexec/nfua/nfua-shell-bin".into()),
            args: vec!["nfua-taskbar".into()],
        };
        assert_eq!(server_path_in(STANDIN_VAR, true, &app), Some(rt.path().join("pulse/native")));
    }

    #[test]
    fn microphone_indicator_ignores_monitors_paused_and_own_filters() {
        let d = dir("mic");
        let mut st = FakeState::typical();
        st.add_source_output(20, "Meter", "meter", 4, 100);
        let srv = FakeServer::start(&d.path().join("native"), st).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec!["ignored-app".into()]);
        pump(&mut link, |l| l.master().is_some());
        assert_eq!(link.mic_state(), (false, false), "monitor capture is not a microphone");

        let mut gate = pulse::SourceOutputInfo { index: 21, source: 3, ..Default::default() };
        gate.props.set("node.name", "nfua_mic_gate.capture");
        srv.state().source_outputs.push(gate);
        srv.state().add_source_output(22, "Ignored", "ignored-app", 3, 100);
        srv.push_event(0x03, 21);
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(200) {
            pump(&mut link, |_| true);
            let _ = link.on_session_ready(libc::POLLIN);
        }
        assert_eq!(link.mic_state(), (false, false));

        srv.state().add_source_output(23, "nfua-recorder", "nfua-recorder", 3, 100);
        srv.push_event(0x03, 23);
        pump(&mut link, |l| l.mic_state() == (true, true));
    }

    #[test]
    fn opening_the_flyout_reads_everything_at_once() {
        let d = dir("open");
        let mut st = FakeState::typical();
        st.add_sink_input(10, "Player", "player", 1, 80);
        st.add_source_output(20, "Rec", "rec", 3, 100);
        let srv = FakeServer::start(&d.path().join("native"), st).unwrap();
        let mut link = AudioLink::with_path(Some(srv.path().to_path_buf()), vec![]);
        pump(&mut link, |l| l.master().is_some());
        let t = Instant::now();
        link.set_flyout_open(true);
        let took = t.elapsed();
        assert_eq!(link.snapshot().sink_inputs.len(), 1);
        assert_eq!(link.snapshot().source_outputs.len(), 1);
        assert!(took < Duration::from_millis(50), "{took:?}");
        // Open: stream changes are delivered and refresh the model.
        let mut other = pulse::Client::connect(srv.path(), "o", "o").unwrap();
        other.act(Request::SetSinkInputVolume(10, Vol::flat(2, 30).0)).unwrap();
        let ch = pump(&mut link, |l| Vol(l.snapshot().sink_inputs[0].volume.clone()).pct() == 30);
        assert!(ch.mixer);
        link.set_flyout_open(false);
        pump(&mut link, |_| srv.log().iter().filter(|l| l.starts_with("subscribe")).count() >= 3);
        assert_eq!(srv.log().iter().rfind(|l| l.starts_with("subscribe")).unwrap(), "subscribe 0x8b");
    }

    /// Against an isolated pipewire-pulse (never the user's): `NFUA_PULSE_CONFORMANCE` names its
    /// socket. The tray follows a volume set by another client, a new stream of a routed app is
    /// moved to its remembered output.
    #[test]
    #[ignore]
    fn conformance_with_isolated_pipewire_pulse() {
        let Some(sock) = std::env::var_os("NFUA_PULSE_CONFORMANCE").map(PathBuf::from) else { return };
        let d = dir("conf");
        let routes = d.path().join("app-routing.json");
        let mut probe = pulse::Client::connect(&sock, "probe", "probe").unwrap();
        let snap = probe.snapshot().unwrap();
        let other_sink = snap.sinks.iter().find(|s| s.name != snap.server.default_sink).unwrap().name.clone();
        routing::remember(&routes, "pacat", Some(&other_sink)).unwrap();
        let mut link = AudioLink::with_paths(Some(sock.clone()), routes, vec![]);
        pump(&mut link, |l| l.master().is_some());
        let def = snap.server.default_sink.clone();
        probe.act(Request::SetSinkVolume(Target::Name(def), Vol::flat(2, 33).0)).unwrap();
        pump(&mut link, |l| l.master().map(|m| m.0) == Some(33));
        // A new stream of the routed app (pacat) lands on its remembered output.
        let mut child = std::process::Command::new("pacat")
            .args(["--playback", "/dev/zero"])
            .env("PULSE_SERVER", format!("unix:{}", sock.display()))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let target = snap.sinks.iter().find(|s| s.name == other_sink).unwrap().index;
        pump(&mut link, |_| {
            probe.sink_inputs().unwrap().iter().any(|si| si.props.get("application.process.binary") == Some("pacat") && si.sink == target)
        });
        eprintln!("conformance: master {:?}, pacat routed to {other_sink}", link.master());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn missing_server_waits_with_a_watch_and_a_retry() {
        let d = dir("missing");
        let mut link = AudioLink::with_path(Some(d.path().join("native")), vec![]);
        assert!(!link.connected());
        assert!(link.watch_fd() >= 0);
        assert!(link.retry_timeout_ms().is_some_and(|ms| ms <= 250));
        assert_eq!(link.master(), None);
        // Actions without a server do nothing and do not panic.
        link.set_master(10, true);
        link.set_mic_mute(true);
        link.route_app("x", None);
        let srv = FakeServer::start(&d.path().join("native"), FakeState::typical()).unwrap();
        pump(&mut link, |l| l.connected() && l.master().is_some());
        drop(srv);
        let none = AudioLink::with_path(None, vec![]);
        assert!(!none.connected() && none.watch_fd() < 0 && none.retry_timeout_ms().is_none());
    }
}
