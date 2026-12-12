//! The daemon's event loop: one `epoll`, no timers. The Alt+Z bar's input grab and its watchdog
//! live on their own thread ([`InputOwner`]), so nothing this loop waits on can hold a grab.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use nfua_capture_proto::config::{self, CaptureConfig};
use nfua_capture_proto::ctl::{self, CtlMap};
use nfua_capture_proto::game::{self, GameHints};
use nfua_capture_proto::menu::{self, Card, MenuGeom};
use nfua_capture_proto::msg::{Hello, Msg};
use nfua_capture_proto::sock;

use crate::input::{Action, InputNote, InputOwner};
use crate::worker::{self, Note, Req, Worker};

const TOAST_NS: u64 = 3_200_000_000;
const TOAST_ERR_NS: u64 = 4_500_000_000;

pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

struct Layer {
    sock: OwnedFd,
    hello: Hello,
    ctl: Arc<CtlMap>,
    ui: OwnedFd,
    worker: Option<Worker>,
    game: String,
    capability: Option<Result<String, String>>,
}

enum Peer {
    New(OwnedFd),
    Layer(Box<Layer>),
}

struct Menu {
    pid: u32,
    /// Matches the input thread's `Closed` notes to this bar (not to an older one).
    gen: u64,
    geom: MenuGeom,
    cursor: (i32, i32),
    hover: usize,
}

pub struct Daemon {
    ep: OwnedFd,
    listener: OwnedFd,
    notify: OwnedFd,
    notes_tx: Sender<Note>,
    notes_rx: Receiver<Note>,
    peers: HashMap<RawFd, Peer>,
    cfg: CaptureConfig,
    cfg_path: PathBuf,
    home: PathBuf,
    replay_on: bool,
    record_pid: Option<u32>,
    menu: Option<Menu>,
    menu_gen: u64,
    /// Started at the first bar open.
    input: Option<InputOwner>,
    /// Games asked to connect at start (`status` reports it: a client that just started us
    /// waits until they have).
    announced: usize,
    pub running: bool,
}

fn ep_add(ep: &OwnedFd, fd: RawFd) {
    let mut ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: fd as u64 };
    unsafe { libc::epoll_ctl(ep.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
}

fn ep_del(ep: &OwnedFd, fd: RawFd) {
    unsafe { libc::epoll_ctl(ep.as_raw_fd(), libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) };
}

impl Daemon {
    pub fn new(name: &[u8]) -> std::io::Result<Daemon> {
        Self::with_paths(name, config::default_path(), config::home_dir())
    }

    /// [`Self::new`] with the settings file and home folder given (tests).
    pub fn with_paths(name: &[u8], cfg_path: PathBuf, home: PathBuf) -> std::io::Result<Daemon> {
        let listener = sock::listen(name)?;
        let ep = unsafe { OwnedFd::from_raw_fd(libc::epoll_create1(libc::EPOLL_CLOEXEC)) };
        let notify = sock::eventfd()?;
        ep_add(&ep, listener.as_raw_fd());
        ep_add(&ep, notify.as_raw_fd());
        let (notes_tx, notes_rx) = mpsc::channel();
        Ok(Daemon {
            ep,
            listener,
            notify,
            notes_tx,
            notes_rx,
            peers: HashMap::new(),
            cfg: CaptureConfig::load(&cfg_path),
            cfg_path,
            home,
            replay_on: false,
            record_pid: None,
            menu: None,
            menu_gen: 0,
            input: None,
            announced: 0,
            running: true,
        })
    }

    /// One `epoll_wait` round (blocks with no timeout).
    pub fn run_once(&mut self) {
        let mut evs = [libc::epoll_event { events: 0, u64: 0 }; 32];
        let n = unsafe { libc::epoll_wait(self.ep.as_raw_fd(), evs.as_mut_ptr(), evs.len() as i32, -1) };
        let now = monotonic_ns();
        for e in evs.iter().take(n.max(0) as usize) {
            let fd = e.u64 as RawFd;
            if fd == self.listener.as_raw_fd() {
                self.accept();
            } else if fd == self.notify.as_raw_fd() {
                sock::drain(fd);
                self.drain_notes(now);
            } else if self.input.as_ref().is_some_and(|i| i.notify_fd() == fd) {
                self.on_input_notes(now);
            } else if self.peers.contains_key(&fd) {
                self.on_peer(fd, now);
            }
        }
    }

    fn accept(&mut self) {
        while let Ok(Some(s)) = sock::accept(&self.listener) {
            if !sock::peer_is_self_uid(&s) {
                continue; // dropped: other users never talk to us
            }
            let fd = s.as_raw_fd();
            ep_add(&self.ep, fd);
            self.peers.insert(fd, Peer::New(s));
        }
    }

    fn drop_peer(&mut self, fd: RawFd) {
        ep_del(&self.ep, fd);
        if let Some(Peer::Layer(l)) = self.peers.remove(&fd) {
            if self.menu.as_ref().is_some_and(|m| m.pid == l.hello.pid) {
                // Its game is gone: release now, keys held or not, before anything else (dropping
                // the layer below stops its encoder).
                self.menu = None;
                if let Some(i) = self.input.as_ref() {
                    i.force_release();
                }
                self.apply(monotonic_ns());
            }
            if self.record_pid == Some(l.hello.pid) {
                self.record_pid = None;
            }
        }
    }

    fn on_peer(&mut self, fd: RawFd, now: u64) {
        loop {
            let r = match self.peers.get(&fd) {
                Some(Peer::New(s)) => sock::recv_msg(s),
                Some(Peer::Layer(l)) => sock::recv_msg(&l.sock),
                None => return,
            };
            match r {
                Ok(Some((m, fds))) => self.on_msg(fd, m, fds, now),
                Ok(None) => return,
                Err(_) => {
                    self.drop_peer(fd);
                    return;
                }
            }
            if !self.peers.contains_key(&fd) {
                return;
            }
        }
    }

    fn on_msg(&mut self, fd: RawFd, m: Msg, fds: Vec<OwnedFd>, now: u64) {
        match m {
            Msg::Hello(h) => {
                let Some(Peer::New(s)) = self.peers.remove(&fd) else { return };
                if h.proto_ver != nfua_capture_proto::PROTO_VERSION {
                    ep_del(&self.ep, fd);
                    return;
                }
                match self.welcome(s, h) {
                    Some(l) => {
                        self.peers.insert(fd, Peer::Layer(Box::new(l)));
                        self.apply(now);
                    }
                    None => ep_del(&self.ep, fd),
                }
            }
            Msg::RingCreated(info) => {
                if let Some(Peer::Layer(l)) = self.peers.get(&fd) {
                    if let Some(w) = l.worker.as_ref() {
                        w.send(Req::Ring(info, fds));
                    }
                }
            }
            Msg::RingDestroyed { gen } => {
                if let Some(Peer::Layer(l)) = self.peers.get(&fd) {
                    if let Some(w) = l.worker.as_ref() {
                        w.send(Req::RingGone(gen));
                    }
                    let _ = sock::send_msg(&l.sock, &Msg::RingAck { gen }, &[]);
                }
            }
            Msg::Command(c) => {
                let reply = self.command(&c, now);
                if let Some(Peer::New(s)) = self.peers.get(&fd) {
                    let _ = sock::send_msg(s, &Msg::Reply(reply), &[]);
                }
                self.drop_peer(fd);
            }
            _ => {}
        }
    }

    fn welcome(&mut self, s: OwnedFd, h: Hello) -> Option<Layer> {
        let (page_fd, page) = CtlMap::create().ok()?;
        let door = sock::eventfd().ok()?;
        let ui = sock::eventfd().ok()?;
        sock::send_msg(&s, &Msg::Welcome, &[page_fd.as_raw_fd(), door.as_raw_fd(), ui.as_raw_fd()]).ok()?;
        let libs = game::steam_libraries(&self.home);
        let game = game::game_name(&GameHints { steam_app_id: h.steam_app_id, exe: &h.exe, comm: &h.comm, libraries: &libs });
        let ctl = Arc::new(page);
        ctl.ui.replay_secs.store(self.cfg.replay_secs, Ordering::Relaxed);
        let worker = worker::spawn(worker::Spawn {
            pid: h.pid,
            device: crate::vk::DeviceMatch { device_uuid: h.device_uuid, driver_uuid: h.driver_uuid },
            game: game.clone(),
            ctl: ctl.clone(),
            doorbell: door,
            cfg: self.cfg.clone(),
            home: self.home.clone(),
            notes: self.notes_tx.clone(),
            notify_fd: self.notify.as_raw_fd(),
            layer_ui: ui.try_clone().ok()?,
        })
        .ok();
        Some(Layer { sock: s, hello: h, ctl, ui, worker, game, capability: None })
    }

    fn layers(&self) -> impl Iterator<Item = &Layer> {
        self.peers.values().filter_map(|p| match p {
            Peer::Layer(l) => Some(l.as_ref()),
            _ => None,
        })
    }

    /// The game being played: the layer that presented most recently.
    fn active(&self) -> Option<&Layer> {
        self.layers().max_by_key(|l| l.ctl.stats.last_present_ns.load(Ordering::Relaxed))
    }

    fn active_pid(&self) -> Option<u32> {
        self.active().map(|l| l.hello.pid)
    }

    fn layer_by_pid(&self, pid: u32) -> Option<&Layer> {
        self.layers().find(|l| l.hello.pid == pid)
    }

    /// Push the current wishes (capture, menu, flags) into every game's control page.
    fn apply(&mut self, _now: u64) {
        let fps = self.cfg.fps.max(1) as u64;
        let menu_pid = self.menu.as_ref().map(|m| m.pid);
        for l in self.layers() {
            let rec = self.record_pid == Some(l.hello.pid);
            let mut work = l.ctl.present_work.load(Ordering::Acquire) & ctl::WORK_SHOT;
            if self.replay_on || rec {
                work |= ctl::WORK_CAPTURE;
            }
            if menu_pid == Some(l.hello.pid) {
                work |= ctl::WORK_MENU;
            }
            l.ctl.capture_period_ns.store(1_000_000_000 / fps, Ordering::Relaxed);
            let mut flags = 0;
            if self.replay_on {
                flags |= ctl::UI_REPLAY_ON;
            }
            if rec {
                flags |= ctl::UI_RECORD_ON;
            }
            if self.cfg.mic_muted {
                flags |= ctl::UI_MIC_MUTED;
            }
            if hud_visible_for(l.hello.pid) {
                flags |= ctl::UI_HUD_ON;
            }
            if matches!(l.capability, Some(Err(_))) {
                flags |= ctl::UI_CAPTURE_OFF;
            }
            l.ctl.ui.flags.store(flags, Ordering::Relaxed);
            l.ctl.ui.replay_secs.store(self.cfg.replay_secs, Ordering::Relaxed);
            l.ctl.present_work.store(work, Ordering::Release);
            l.ctl.ui.seq.fetch_add(1, Ordering::Release);
            if let Some(w) = l.worker.as_ref() {
                w.send(Req::Replay(self.replay_on));
                w.send(Req::Record(rec));
            }
            sock::ring(l.ui.as_raw_fd());
        }
    }

    /// Hand the current settings to every worker (mic mute, audio, replay length...).
    fn push_config(&self) {
        for l in self.layers() {
            if let Some(w) = l.worker.as_ref() {
                w.send(Req::Config(Box::new(self.cfg.clone())));
            }
        }
    }

    fn toast(&self, pid: Option<u32>, text: &str, err: bool) {
        let Some(l) = pid.and_then(|p| self.layer_by_pid(p)).or_else(|| self.active()) else {
            eprintln!("nfua-capture-d: {text}");
            return;
        };
        l.ctl.set_toast(text, monotonic_ns() + if err { TOAST_ERR_NS } else { TOAST_NS });
        l.ctl.present_work.fetch_or(ctl::WORK_TOAST, Ordering::AcqRel);
        sock::ring(l.ui.as_raw_fd());
    }

    fn drain_notes(&mut self, now: u64) {
        while let Ok(n) = self.notes_rx.try_recv() {
            match n {
                Note::Saved(p) => {
                    let name = p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                    self.toast(None, &format!("Saved {name}"), false);
                }
                Note::Shot(p) => {
                    let name = p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                    self.toast(None, &format!("Screenshot {name}"), false);
                }
                Note::Toast(t) => self.toast(None, &t, false),
                Note::Error(e) => self.toast(None, &e, true),
                Note::RecordFailed { pid, why } => {
                    self.toast(Some(pid), &why, true);
                    // Not recording after all: the bar and the next Record press show that.
                    if self.record_pid == Some(pid) {
                        self.record_pid = None;
                        self.apply(now);
                    }
                }
                Note::Capability(c) => {
                    // Attribute to the active layer that has none yet.
                    let pid = self.layers().find(|l| l.capability.is_none()).map(|l| l.hello.pid);
                    for p in self.peers.values_mut() {
                        if let Peer::Layer(l) = p {
                            if Some(l.hello.pid) == pid {
                                l.capability = Some(c.clone());
                            }
                        }
                    }
                    if let Err(e) = &c {
                        self.toast(pid, &format!("Capture unavailable: {e}"), true);
                    }
                    self.apply(now);
                }
            }
        }
    }

    // ----- Alt+Z bar ---------------------------------------------------------------------

    fn open_menu(&mut self, now: u64) -> String {
        let Some(l) = self.active() else { return "ERR no game with the NFUA layer is running".into() };
        let pid = l.hello.pid;
        let ctl = l.ctl.clone();
        let (sw, sh) = (l.hello.swap_w, l.hello.swap_h);
        let geom = menu::geom(sw, sh);
        let hover = Card::Replay.index();
        let cursor = geom.centre(Card::Replay);
        l.ctl.ui.hover.store(hover as u32, Ordering::Relaxed);
        l.ctl.ui.cursor_xy.store(menu::pack_xy(cursor.0, cursor.1), Ordering::Relaxed);
        if self.input.is_none() {
            match InputOwner::spawn_evdev() {
                Ok(i) => {
                    ep_add(&self.ep, i.notify_fd());
                    self.input = Some(i);
                }
                Err(e) => return format!("ERR cannot start the input thread ({e})"),
            }
        }
        self.menu_gen += 1;
        let gen = self.menu_gen;
        self.menu = Some(Menu { pid, gen, geom, cursor, hover });
        let devs = self.input.as_ref().and_then(|i| i.open(ctl, gen));
        self.apply(now);
        match devs {
            Some(0) | None => "OK menu open (no input devices accessible: use nfua-capture-ctl menu next/prev/activate)".into(),
            Some(n) => format!("OK menu open ({n} input devices)"),
        }
    }

    fn close_menu(&mut self, now: u64) {
        if self.menu.take().is_none() {
            return;
        }
        if let Some(i) = self.input.as_ref() {
            i.close();
        }
        self.apply(now);
    }

    /// Bar input, or the input thread closed the bar itself (Esc, watchdog, idle, hard cap).
    fn on_input_notes(&mut self, now: u64) {
        let notes = self.input.as_ref().map(|i| i.notes()).unwrap_or_default();
        for n in notes {
            match n {
                InputNote::Action(a) => self.menu_action(a, now),
                InputNote::Closed { gen } => {
                    if self.menu.as_ref().is_some_and(|m| m.gen == gen) {
                        self.menu = None;
                        self.apply(now);
                    }
                }
            }
        }
    }

    fn set_hover(&mut self, i: usize, move_cursor: bool) {
        let Some(m) = self.menu.as_mut() else { return };
        m.hover = i;
        if move_cursor {
            m.cursor = m.geom.centre(Card::ALL[i]);
        }
        let (pid, hover, cur) = (m.pid, m.hover, m.cursor);
        if let Some(l) = self.layer_by_pid(pid) {
            l.ctl.ui.hover.store(hover as u32, Ordering::Relaxed);
            l.ctl.ui.cursor_xy.store(menu::pack_xy(cur.0, cur.1), Ordering::Relaxed);
            l.ctl.ui.seq.fetch_add(1, Ordering::Release);
            sock::ring(l.ui.as_raw_fd());
        }
    }

    fn menu_action(&mut self, a: Action, now: u64) {
        let Some(m) = self.menu.as_mut() else { return };
        match a {
            Action::Move(dx, dy) => {
                let (x, y) = m.geom.clamp(m.cursor.0 + dx, m.cursor.1 + dy);
                m.cursor = (x, y);
                let hover = m.geom.hit(x, y).map(|c| c.index()).unwrap_or(m.hover);
                self.set_hover(hover, false);
            }
            Action::Next => {
                let i = (m.hover + 1) % Card::ALL.len();
                self.set_hover(i, true);
            }
            Action::Prev => {
                let i = (m.hover + Card::ALL.len() - 1) % Card::ALL.len();
                self.set_hover(i, true);
            }
            Action::Click => {
                if let Some(c) = m.geom.hit(m.cursor.0, m.cursor.1) {
                    self.activate(c, now);
                }
            }
            Action::Activate => {
                let c = Card::ALL[m.hover];
                self.activate(c, now);
            }
            Action::Close => self.close_menu(now),
        }
    }

    fn activate(&mut self, c: Card, now: u64) {
        let pid = self.menu.as_ref().map(|m| m.pid);
        match c {
            Card::Replay => {
                self.replay_on = !self.replay_on;
                self.apply(now);
            }
            Card::SaveReplay => {
                let _ = self.command(&format!("save {}", self.cfg.replay_secs), now);
            }
            Card::Record => {
                let _ = self.command("record toggle", now);
            }
            Card::Hud => {
                if let Some(p) = pid {
                    send_hud_cmd(p, "toggle");
                }
                self.apply(now);
            }
            Card::Shot => {
                // Shot without the bar in it: close first, the next present is captured.
                self.close_menu(now);
                let _ = self.command("shot", now);
            }
            Card::Mic => {
                self.set_mic(None, now);
            }
            Card::Clips => {
                let dir = self.cfg.clips_dir(&self.home);
                let _ = std::fs::create_dir_all(&dir);
                spawn_detached(&["nfua-explorer", &dir.display().to_string()], &["xdg-open", &dir.display().to_string()]);
                self.close_menu(now);
            }
            Card::Settings => {
                spawn_detached(&["nfua-hud-settings"], &[]);
                self.close_menu(now);
            }
            Card::Close => self.close_menu(now),
        }
    }

    /// Mute / unmute (`None`: toggle what is on disk). A field-level update under the settings
    /// lock: HUD & Capture settings writing at the same moment never loses its change, and this
    /// one is never lost to it either. Whatever else changed on disk is picked up as well.
    fn set_mic(&mut self, want: Option<bool>, now: u64) {
        match config::update_locked(&self.cfg_path, |c| c.mic_muted = want.unwrap_or(!c.mic_muted)) {
            Ok(c) => self.cfg = c,
            Err(e) => {
                // Still mute for this session: the user asked for it.
                self.cfg.mic_muted = want.unwrap_or(!self.cfg.mic_muted);
                self.toast(None, &format!("Mic setting not saved: {e}"), true);
            }
        }
        self.push_config();
        self.apply(now);
    }

    // ----- control commands --------------------------------------------------------------

    pub fn command(&mut self, line: &str, now: u64) -> String {
        let mut it = line.split_whitespace();
        let verb = it.next().unwrap_or("");
        let arg = it.next().unwrap_or("");
        let flip = |cur: bool, a: &str| match a {
            "on" => true,
            "off" => false,
            _ => !cur,
        };
        match verb {
            "ping" => "OK pong".into(),
            "status" => self.status(),
            "reload" => {
                self.cfg = CaptureConfig::load(&self.cfg_path);
                self.push_config();
                self.apply(now);
                "OK reloaded".into()
            }
            "replay" => {
                self.replay_on = flip(self.replay_on, arg);
                self.apply(now);
                format!("OK replay {}", if self.replay_on { "on" } else { "off" })
            }
            "record" => {
                let Some(pid) = self.active_pid() else { return "ERR no game".into() };
                let on = flip(self.record_pid.is_some(), arg);
                self.record_pid = if on { Some(pid) } else { None };
                self.apply(now);
                if !on {
                    // The worker finishes the file and reports it.
                    for l in self.layers() {
                        if let Some(w) = l.worker.as_ref() {
                            w.send(Req::Record(false));
                        }
                    }
                }
                format!("OK record {}", if on { "on" } else { "off" })
            }
            "save" => {
                if !self.replay_on {
                    return "ERR Instant Replay is off".into();
                }
                let secs = arg.parse::<u32>().unwrap_or(self.cfg.replay_secs).clamp(5, 1800);
                match self.active() {
                    Some(l) => {
                        if let Some(w) = l.worker.as_ref() {
                            w.send(Req::Save(secs));
                        }
                        format!("OK saving {secs}s of {}", l.game)
                    }
                    None => "ERR no game".into(),
                }
            }
            "shot" => match self.active() {
                Some(l) => {
                    l.ctl.present_work.fetch_or(ctl::WORK_SHOT, Ordering::AcqRel);
                    // The layer builds a ring for it first when none is up: the worker gives up
                    // (with a toast) if none comes.
                    if let Some(w) = l.worker.as_ref() {
                        w.send(Req::Shot);
                    }
                    sock::ring(l.ui.as_raw_fd());
                    format!("OK screenshot of {}", l.game)
                }
                None => "ERR no game".into(),
            },
            "mic" => {
                let want = match arg {
                    "mute" | "on" => Some(true),
                    "unmute" | "off" => Some(false),
                    _ => None,
                };
                self.set_mic(want, now);
                format!("OK mic {}", if self.cfg.mic_muted { "muted" } else { "live" })
            }
            "menu" => match arg {
                "open" => self.open_menu(now),
                "close" => {
                    self.close_menu(now);
                    "OK menu closed".into()
                }
                "next" | "prev" | "activate" => {
                    let a = match arg {
                        "next" => Action::Next,
                        "prev" => Action::Prev,
                        _ => Action::Activate,
                    };
                    if self.menu.is_some() {
                        if let Some(i) = self.input.as_ref() {
                            i.touch();
                        }
                    }
                    self.menu_action(a, now);
                    "OK".into()
                }
                _ => {
                    if self.menu.is_some() {
                        self.close_menu(now);
                        "OK menu closed".into()
                    } else {
                        self.open_menu(now)
                    }
                }
            },
            _ => "ERR unknown command (status, replay, record, save, shot, mic, menu, reload, ping)".into(),
        }
    }

    fn status(&self) -> String {
        let mut s = format!(
            "OK {{\"replay\":{},\"recording\":{},\"menu\":{},\"codec\":\"{}\",\"fps\":{},\"replay_secs\":{},\"announced\":{},\"games\":[",
            self.replay_on,
            self.record_pid.is_some(),
            self.menu.is_some(),
            self.cfg.codec.as_str(),
            self.cfg.fps,
            self.cfg.replay_secs,
            self.announced
        );
        let games: Vec<String> = self
            .layers()
            .map(|l| {
                let st = &l.ctl.stats;
                format!(
                    "{{\"pid\":{},\"game\":\"{}\",\"size\":\"{}x{}\",\"captured\":{},\"encoded\":{},\"dropped\":{},\"encoder\":\"{}\"}}",
                    l.hello.pid,
                    l.game.replace('"', "'"),
                    l.hello.swap_w,
                    l.hello.swap_h,
                    st.captured.load(Ordering::Relaxed),
                    st.encoded.load(Ordering::Relaxed),
                    st.dropped_no_slot.load(Ordering::Relaxed) + st.dropped_submit.load(Ordering::Relaxed),
                    match &l.capability {
                        Some(Ok(c)) => c.replace('"', "'"),
                        Some(Err(e)) => format!("unavailable: {}", e.replace('"', "'")),
                        None => "not started".into(),
                    }
                )
            })
            .collect();
        s.push_str(&games.join(","));
        s.push_str("]}");
        s
    }

    /// Ask every running HUD layer to connect (daemon start: games launched before us).
    pub fn announce(&mut self) {
        if let Some(cache) = nfua_hud::ipc::verified_cache_dir() {
            for e in nfua_hud::ipc::list_live(&cache).iter().filter(|e| e.online()) {
                if nfua_hud::ipc::send_cmd(&cache, e.pid, "capture-connect", "-", "-", "-").is_ok() {
                    self.announced += 1;
                }
            }
        }
    }

    /// Release every grab and stop every worker (SIGTERM).
    pub fn shutdown(&mut self) {
        // Input first: nothing after this (encoders finishing files) can delay the release.
        self.menu = None;
        if let Some(mut i) = self.input.take() {
            i.quit();
        }
        let fds: Vec<RawFd> = self.peers.keys().copied().collect();
        for fd in fds {
            self.drop_peer(fd);
        }
        // Workers finish their recordings off the event loop; give them a bounded moment.
        worker::join_all(std::time::Duration::from_secs(10));
    }
}

fn hud_visible_for(pid: u32) -> bool {
    nfua_hud::ipc::verified_cache_dir()
        .map(|c| nfua_hud::ipc::list_live(&c).iter().any(|e| e.pid == pid && e.hud))
        .unwrap_or(false)
}

fn send_hud_cmd(pid: u32, verb: &str) {
    if let Some(cache) = nfua_hud::ipc::verified_cache_dir() {
        let _ = nfua_hud::ipc::send_cmd(&cache, pid, verb, "-", "-", "-");
    }
}

/// Start a desktop helper (first that exists), detached from us.
fn spawn_detached(first: &[&str], fallback: &[&str]) {
    for argv in [first, fallback] {
        if argv.is_empty() {
            continue;
        }
        let mut c = std::process::Command::new(argv[0]);
        c.args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if c.spawn().is_ok() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rig(tag: &str) -> (Daemon, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nfua-capd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join("capture/config.conf");
        let mut name = vec![0u8];
        name.extend_from_slice(format!("nfua-capture-test-{tag}-{}", std::process::id()).as_bytes());
        (Daemon::with_paths(&name, cfg.clone(), dir.clone()).unwrap(), cfg, dir)
    }

    #[test]
    fn mic_toggle_never_clobbers_the_settings_window() {
        let (mut d, cfg, dir) = rig("mic");
        CaptureConfig { fps: 144, ..CaptureConfig::default() }.save(&cfg).unwrap();
        d.cfg = CaptureConfig::load(&cfg);
        // HUD & Capture settings changes the file after the daemon read it (no reload yet).
        config::update_locked(&cfg, |c| c.replay_secs = 300).unwrap();
        assert_eq!(d.command("mic mute", 0), "OK mic muted");
        let disk = config::load_strict(&cfg).unwrap();
        assert!(disk.mic_muted);
        assert_eq!((disk.replay_secs, disk.fps), (300, 144), "the window's change survives the daemon's save");
        assert_eq!(d.cfg.replay_secs, 300, "and the daemon now runs with it");
        // A toggle flips what is on disk.
        config::update_locked(&cfg, |c| c.mic_muted = false).unwrap();
        assert_eq!(d.command("mic toggle", 0), "OK mic muted");
        assert!(config::load_strict(&cfg).unwrap().mic_muted);
        assert_eq!(d.command("mic unmute", 0), "OK mic live");
        // Both writing at once, many times: every last change of each is on disk.
        let c2 = cfg.clone();
        let other = std::thread::spawn(move || {
            for i in 0..30u32 {
                config::update_locked(&c2, |c| c.bitrate_mbps = 10 + i).unwrap();
            }
        });
        for _ in 0..30 {
            d.command("mic toggle", 0);
        }
        other.join().unwrap();
        let disk = config::load_strict(&cfg).unwrap();
        assert_eq!(disk.bitrate_mbps, 39);
        assert!(!disk.mic_muted, "30 toggles from live: live");
        assert_eq!((disk.replay_secs, disk.fps), (300, 144));
        // The bar's Mic card takes the same path.
        d.activate(Card::Mic, 0);
        assert!(config::load_strict(&cfg).unwrap().mic_muted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_reports_the_games_announced_at_start() {
        let (d, _cfg, dir) = rig("status");
        let s = d.status();
        assert!(s.contains("\"announced\":0,"), "{s}");
        assert!(crate::cli::layers_ready(&s));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
