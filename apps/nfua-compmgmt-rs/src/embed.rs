//! X11 XEmbed snap-in hosting (`--embed-into SLOT --embed-top TOP`), focus proxy,
//! and stdin/stdout line protocol matching `nfua-compmgmt/snapin.py`.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, BackPixmap, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateWindowAux,
    EventMask, Gravity, InputFocus, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::snapins;

pub const XEMBED_REQUEST_FOCUS: u32 = 3;
pub const HOST_KEYS: &[&str] = &["alt+f", "alt+a", "alt+v", "alt+h", "F10"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    New,
    Starting,
    Ready,
    Failed,
    Ended,
}

impl HostState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Ended => "ended",
        }
    }
}

#[derive(Debug, Clone)]
pub enum EmbedEvent {
    Embed { snap: String, info: Value },
    Reply { snap: String, text: String },
    Menus { snap: String, menus: Vec<Value> },
    Toolbar { snap: String, toolbar: Vec<Value> },
    Tree { snap: String, tree: Vec<Value> },
    TreeSel { snap: String, path: String },
    Key { key: String },
    /// The snap-in's stdout closed. `gen` is the [`SnapinHost::start`] run it belongs to, so a
    /// late EOF of a stopped child never touches a restarted one.
    Eof { snap: String, gen: u64 },
}

#[derive(Debug, Clone, Default)]
pub struct FocusCounts {
    pub to_app: u64,
    pub to_us: u64,
    pub restore: u64,
}

/// Manages X11 keyboard focus between our main window (via a 1x1 non-ancestor FocusProxy)
/// and any embedded XEmbed snap-in child window.
pub struct FocusManager {
    pub proxy: Window,
    pub xembed_atom: Atom,
    pub owner: Option<String>,
    pub counts: FocusCounts,
}

impl FocusManager {
    pub fn new(conn: &RustConnection, screen_num: usize, top: Window) -> Result<Self, String> {
        let screen = &conn.setup().roots[screen_num];
        let proxy = conn.generate_id().map_err(|e| e.to_string())?;
        let aux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE | EventMask::FOCUS_CHANGE);
        conn.create_window(
            screen.root_depth,
            proxy,
            top,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .map_err(|e| e.to_string())?;
        let _ = conn.map_window(proxy);
        let _ = conn.configure_window(
            proxy,
            &ConfigureWindowAux::new().stack_mode(StackMode::BELOW),
        );
        let xembed_atom = conn
            .intern_atom(false, b"_XEMBED")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0);
        let _ = conn.flush();
        Ok(Self {
            proxy,
            xembed_atom,
            owner: None,
            counts: FocusCounts::default(),
        })
    }

    pub fn give_to_app(&mut self, conn: &RustConnection, snap: &str, child_wid: Window) {
        if child_wid == 0 {
            self.give_to_us(conn);
            return;
        }
        self.owner = Some(snap.to_string());
        self.counts.to_app += 1;
        let _ = conn.set_input_focus(InputFocus::PARENT, child_wid, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    pub fn give_to_us(&mut self, conn: &RustConnection) {
        self.owner = None;
        self.counts.to_us += 1;
        let _ = conn.set_input_focus(InputFocus::PARENT, self.proxy, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    pub fn restore(&mut self, conn: &RustConnection, active_child: Option<(&str, Window)>) {
        self.counts.restore += 1;
        if let Some((snap, wid)) = active_child {
            self.give_to_app(conn, snap, wid);
        } else {
            self.give_to_us(conn);
        }
    }

    pub fn is_xembed_focus_request(&self, ev: &ClientMessageEvent) -> Option<Window> {
        if self.xembed_atom != 0 && ev.type_ == self.xembed_atom {
            let d = ev.data.as_data32();
            if d[1] == XEMBED_REQUEST_FOCUS {
                return Some(ev.window);
            }
        }
        None
    }
}

/// Whether a window that appeared inside `parent` should be adopted as the snap-in's child:
/// only while the host is still starting, has no child yet, and the window landed in its slot.
pub fn should_adopt_plain_child(
    state: HostState,
    child_wid: Window,
    slot_wid: Window,
    parent: Window,
    wid: Window,
) -> bool {
    state == HostState::Starting && child_wid == 0 && parent == slot_wid && wid != 0 && wid != slot_wid
}

pub struct SnapinHost {
    pub id: String,
    pub title: String,
    pub command: Vec<String>,
    pub slot_wid: Window,
    pub child_wid: Window,
    pub slot_rect: (i32, i32, u32, u32),
    pub visible: bool,
    pub state: HostState,
    pub reason: String,
    pub info: Value,
    pub menus: Vec<Value>,
    pub toolbar: Vec<Value>,
    pub tree: Vec<Value>,
    pub tree_seen: bool,
    pub started_at: Option<Instant>,
    pub ready_after: Option<f64>,
    pub ready_timeout: Duration,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    pending_replies: VecDeque<String>,
    /// Incremented on every start; tags the reader thread's EOF.
    gen: u64,
    /// The current child's stdout closed while the process was still running.
    stdout_eof: bool,
}

impl SnapinHost {
    pub fn new(
        conn: &RustConnection,
        screen_num: usize,
        parent: Window,
        id: &str,
        title: &str,
        command: Vec<String>,
    ) -> Result<Self, String> {
        let screen = &conn.setup().roots[screen_num];
        let slot_wid = conn.generate_id().map_err(|e| e.to_string())?;
        let aux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE,
            );
        conn.create_window(
            screen.root_depth,
            slot_wid,
            parent,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &aux,
        )
        .map_err(|e| e.to_string())?;
        let _ = conn.flush();

        let timeout_ms = snapins::env_var("READY_TIMEOUT_MS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(15_000);

        Ok(Self {
            id: id.to_string(),
            title: title.to_string(),
            command,
            slot_wid,
            child_wid: 0,
            slot_rect: (0, 0, 100, 100),
            visible: false,
            state: HostState::New,
            reason: String::new(),
            info: json!({}),
            menus: Vec::new(),
            toolbar: Vec::new(),
            tree: Vec::new(),
            tree_seen: false,
            started_at: None,
            ready_after: None,
            ready_timeout: Duration::from_millis(timeout_ms),
            child: None,
            stdin: None,
            pending_replies: VecDeque::new(),
            gen: 0,
            stdout_eof: false,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().map(|c| c.id()).unwrap_or(0)
    }

    pub fn has_own_pane(&self) -> bool {
        self.info
            .get("pane")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn has_own_tree(&self) -> bool {
        self.info
            .get("tree")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn start(&mut self, top: Window, log_dir: Option<&PathBuf>, tx: Sender<EmbedEvent>) {
        if matches!(self.state, HostState::Starting | HostState::Ready) {
            return;
        }
        let Some((prog, base_args)) = self.command.split_first() else {
            self.state = HostState::Failed;
            self.reason = format!("{} could not be started.", self.title);
            return;
        };

        let mut args: Vec<String> = base_args.to_vec();
        args.push("--embed-into".to_string());
        args.push(self.slot_wid.to_string());
        args.push("--embed-top".to_string());
        args.push(top.to_string());

        let stderr_cfg = if let Some(dir) = log_dir {
            let _ = fs::create_dir_all(dir);
            File::create(dir.join(format!("{}.log", self.id)))
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null())
        } else {
            Stdio::null()
        };

        let env_map = snapins::hosted_env();
        let spawned = Command::new(prog)
            .args(&args)
            .env_clear()
            .envs(&env_map)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr_cfg)
            .spawn();

        match spawned {
            Ok(mut child) => {
                self.stdin = child.stdin.take();
                let stdout = child.stdout.take();
                self.child = Some(child);
                self.child_wid = 0;
                self.state = HostState::Starting;
                self.reason.clear();
                self.info = json!({});
                self.menus.clear();
                self.toolbar.clear();
                self.tree.clear();
                self.tree_seen = false;
                self.pending_replies.clear();
                self.started_at = Some(Instant::now());
                self.ready_after = None;
                self.gen += 1;
                self.stdout_eof = false;

                if let Some(out) = stdout {
                    let snap = self.id.clone();
                    let gen = self.gen;
                    thread::spawn(move || {
                        let reader = BufReader::new(out);
                        for line in reader.lines() {
                            let Ok(line) = line else { break };
                            let (verb, rest) = match line.split_once(' ') {
                                Some((v, r)) => (v, r),
                                None => (line.as_str(), ""),
                            };
                            let ev = match verb {
                                "EMBED" => serde_json::from_str::<Value>(rest)
                                    .ok()
                                    .map(|info| EmbedEvent::Embed {
                                        snap: snap.clone(),
                                        info,
                                    }),
                                "R" => Some(EmbedEvent::Reply {
                                    snap: snap.clone(),
                                    text: rest.to_string(),
                                }),
                                "MENUS" => serde_json::from_str::<Vec<Value>>(rest)
                                    .ok()
                                    .map(|menus| EmbedEvent::Menus {
                                        snap: snap.clone(),
                                        menus,
                                    }),
                                "TOOLBAR" => serde_json::from_str::<Vec<Value>>(rest)
                                    .ok()
                                    .map(|toolbar| EmbedEvent::Toolbar {
                                        snap: snap.clone(),
                                        toolbar,
                                    }),
                                "TREE" => serde_json::from_str::<Vec<Value>>(rest)
                                    .ok()
                                    .map(|tree| EmbedEvent::Tree {
                                        snap: snap.clone(),
                                        tree,
                                    }),
                                "TREESEL" => Some(EmbedEvent::TreeSel {
                                    snap: snap.clone(),
                                    path: rest.trim().to_string(),
                                }),
                                "KEY" => Some(EmbedEvent::Key {
                                    key: rest.trim().to_string(),
                                }),
                                _ => None,
                            };
                            if let Some(ev) = ev {
                                if tx.send(ev).is_err() {
                                    break;
                                }
                                crate::wake::notify();
                            }
                        }
                        let _ = tx.send(EmbedEvent::Eof { snap, gen });
                        crate::wake::notify();
                    });
                }
            }
            Err(_) => {
                self.state = HostState::Failed;
                self.reason = format!("{} could not be started.", self.title);
            }
        }
    }

    pub fn send(&mut self, line: &str) -> bool {
        let Some(ref mut stdin) = self.stdin else {
            return false;
        };
        let clean = format!("{}\n", line.replace('\n', " "));
        stdin.write_all(clean.as_bytes()).is_ok() && stdin.flush().is_ok()
    }

    /// Send `line` and wait up to `timeout_ms` for this snap-in's `R` reply. Every other event
    /// read meanwhile (other snap-ins' EMBED / EOF, menus, keys) goes back to `requeue` in order,
    /// so a status query never makes a starting snap-in miss its handshake.
    pub fn ask_sync(
        &mut self,
        line: &str,
        rx: &Receiver<EmbedEvent>,
        requeue: &Sender<EmbedEvent>,
        timeout_ms: u64,
    ) -> Option<String> {
        if !self.send(line) {
            return None;
        }
        let mut deferred: Vec<EmbedEvent> = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut answer = None;
        while Instant::now() < deadline {
            if let Some(r) = self.pending_replies.pop_front() {
                answer = Some(r);
                break;
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(EmbedEvent::Reply { snap, text }) if snap == self.id => {
                    answer = Some(text);
                    break;
                }
                Ok(ev @ EmbedEvent::Eof { .. }) if Self::is_own_eof(&ev, &self.id, self.gen) => {
                    deferred.push(ev);
                    break;
                }
                Ok(ev) => deferred.push(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if !deferred.is_empty() {
            // Keep the original order: put the deferred events in front of anything newer.
            while let Ok(ev) = rx.try_recv() {
                deferred.push(ev);
            }
            for ev in deferred {
                let _ = requeue.send(ev);
            }
        }
        answer
    }

    fn is_own_eof(ev: &EmbedEvent, id: &str, gen: u64) -> bool {
        matches!(ev, EmbedEvent::Eof { snap, gen: g } if snap == id && *g == gen)
    }

    /// How long the main loop may sleep before this host needs a time-based check:
    /// the ready timeout while starting, a short exit check after stdout closed, and a slow
    /// safety-net reap while a child runs (its EOF normally wakes the loop first).
    pub fn next_check_ms(&self) -> Option<u64> {
        self.child.as_ref()?;
        if self.state == HostState::Starting {
            if let Some(started) = self.started_at {
                let left = self.ready_timeout.saturating_sub(started.elapsed());
                return Some((left.as_millis() as u64).min(2000));
            }
        }
        Some(if self.stdout_eof { 250 } else { 2000 })
    }

    pub fn push_reply(&mut self, text: String) {
        self.pending_replies.push_back(text);
    }

    pub fn set_geometry(&mut self, conn: &RustConnection, x: i32, y: i32, w: u32, h: u32, show: bool) {
        let rw = w.max(1);
        let rh = h.max(1);
        self.slot_rect = (x, y, rw, rh);
        let _ = conn.configure_window(
            self.slot_wid,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .width(rw)
                .height(rh),
        );
        if self.child_wid != 0 {
            let _ = conn.configure_window(
                self.child_wid,
                &ConfigureWindowAux::new().x(0).y(0).width(rw).height(rh),
            );
        }
        if show && !self.visible {
            let _ = conn.map_window(self.slot_wid);
            self.visible = true;
        } else if !show && self.visible {
            let _ = conn.unmap_window(self.slot_wid);
            self.visible = false;
        }
        let _ = conn.flush();
    }

    pub fn fit_child(&self, conn: &RustConnection) {
        if self.child_wid != 0 {
            let (_, _, w, h) = self.slot_rect;
            let _ = conn.configure_window(
                self.child_wid,
                &ConfigureWindowAux::new()
                    .x(0)
                    .y(0)
                    .width(w.max(1))
                    .height(h.max(1)),
            );
            let _ = conn.flush();
        }
    }

    /// Plain-XEmbed fallback: some snap-ins only reparent their top-level window into the slot
    /// and never print the `EMBED {...}` stdout handshake. Adopt such a child as soon as the
    /// slot reports it (ReparentNotify / CreateNotify), so the snap-in is shown instead of being
    /// hidden and killed by the ready timeout. A later `EMBED` line still upgrades the host to
    /// the full protocol (menus, toolbar, tree).
    pub fn adopt_plain_child(&mut self, conn: &RustConnection, parent: Window, wid: Window) -> bool {
        if !should_adopt_plain_child(self.state, self.child_wid, self.slot_wid, parent, wid) {
            return false;
        }
        self.child_wid = wid;
        self.state = HostState::Ready;
        self.info = json!({ "wid": wid, "proto": 0 });
        self.ready_after = self.started_at.map(|s| s.elapsed().as_secs_f64());
        self.fit_child(conn);
        let _ = conn.map_window(wid);
        let _ = conn.flush();
        true
    }

    pub fn check_timeout_and_exit(&mut self) -> Option<String> {
        if self.state == HostState::Starting {
            if let Some(started) = self.started_at {
                if started.elapsed() >= self.ready_timeout {
                    self.state = HostState::Failed;
                    self.reason = format!(
                        "{} did not show its window within {} seconds.",
                        self.title,
                        self.ready_timeout.as_secs()
                    );
                    self.stop(300);
                    return Some(self.reason.clone());
                }
            }
        }
        if let Some(ref mut ch) = self.child {
            if let Ok(Some(exit)) = ch.try_wait() {
                let was = self.state;
                self.child = None;
                self.stdin = None;
                self.child_wid = 0;
                if was == HostState::Failed {
                    return None;
                }
                self.state = HostState::Ended;
                self.reason = if exit.code().is_none() {
                    format!("{} stopped unexpectedly.", self.title)
                } else if was == HostState::Starting {
                    format!(
                        "{} ended before showing its window (exit code {}).",
                        self.title,
                        exit.code().unwrap_or(1)
                    )
                } else {
                    format!("{} was closed.", self.title)
                };
                return Some(self.reason.clone());
            }
        }
        None
    }

    /// The child's stdout closed. Reap it if it exited (with a short grace for the exit that
    /// normally follows), but never block the UI on `wait()`: a snap-in that closed stdout and
    /// keeps running is reaped later by [`Self::check_timeout_and_exit`].
    pub fn handle_eof(&mut self, gen: u64) -> Option<String> {
        if gen != self.gen {
            return None;
        }
        if let Some(ref mut ch) = self.child {
            let deadline = Instant::now() + Duration::from_millis(150);
            while Instant::now() < deadline {
                if !matches!(ch.try_wait(), Ok(None)) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        let reason = self.check_timeout_and_exit();
        if self.child.is_some() {
            self.stdout_eof = true;
        }
        reason
    }

    pub fn stop(&mut self, wait_ms: u64) {
        if self.child.is_none() {
            return;
        }
        let _ = self.send("@QUIT");
        self.stdin = None; // stdin EOF causes embedded apps to leave promptly
        if let Some(ref mut ch) = self.child {
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            while Instant::now() < deadline {
                if ch.try_wait().ok().flatten().is_some() {
                    self.child = None;
                    self.child_wid = 0;
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
            let pid = ch.id() as libc::pid_t;
            // SAFETY: Killing our own spawned child process by exact PID.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let term_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < term_deadline {
                if ch.try_wait().ok().flatten().is_some() {
                    self.child = None;
                    self.child_wid = 0;
                    return;
                }
                thread::sleep(Duration::from_millis(15));
            }
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.child = None;
        self.child_wid = 0;
    }

    pub fn status_json(&self, win_origin: (i32, i32)) -> Value {
        let mut obj = json!({
            "state": self.state.as_str(),
            "pid": self.pid(),
            "wid": self.child_wid,
            "reason": self.reason,
            "ready_s": self.ready_after.map(|r| (r * 100.0).round() / 100.0),
            "pane": self.has_own_pane(),
            "tree": self.has_own_tree(),
            "menus": self.menus.iter().filter_map(|m| m.get("title").and_then(|v| v.as_str())).collect::<Vec<_>>(),
        });
        if self.visible {
            let (sx, sy, sw, sh) = self.slot_rect;
            obj["slot_rect"] = json!([win_origin.0 + sx, win_origin.1 + sy, sw, sh]);
        }
        obj
    }
}

impl Drop for SnapinHost {
    fn drop(&mut self) {
        self.stop(250);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare(id: &str, child: Option<Child>) -> SnapinHost {
        SnapinHost {
            id: id.to_string(),
            title: "Test Snap-in".to_string(),
            command: Vec::new(),
            slot_wid: 0,
            child_wid: 0,
            slot_rect: (0, 0, 100, 100),
            visible: false,
            state: HostState::Ready,
            reason: String::new(),
            info: json!({}),
            menus: Vec::new(),
            toolbar: Vec::new(),
            tree: Vec::new(),
            tree_seen: false,
            started_at: Some(Instant::now()),
            ready_after: None,
            ready_timeout: Duration::from_secs(15),
            child,
            stdin: None,
            pending_replies: VecDeque::new(),
            gen: 3,
            stdout_eof: false,
        }
    }

    fn spawn(prog: &str, args: &[&str]) -> Child {
        Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn test child")
    }

    #[test]
    fn test_eof_of_running_child_never_blocks_ui_and_is_reaped_later() {
        let mut h = bare("svc", Some(spawn("sleep", &["30"])));
        let pid = h.pid();
        // Stale EOF of an earlier run: ignored, child untouched.
        assert_eq!(h.handle_eof(2), None);
        assert!(h.child.is_some() && !h.stdout_eof);
        // Current EOF while the process keeps running: returns at once (no blocking wait()).
        let t = Instant::now();
        assert_eq!(h.handle_eof(3), None);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(h.stdout_eof);
        assert_eq!(h.next_check_ms(), Some(250));
        // The process ends later: the timed check reaps it (no zombie) and reports it.
        let mut ch = h.child.take().unwrap();
        let _ = ch.kill();
        let _ = ch.wait();
        assert!(pid > 0);
        h.child = Some(spawn("true", &[]));
        let dl = Instant::now() + Duration::from_secs(3);
        let mut reason = None;
        while reason.is_none() && Instant::now() < dl {
            reason = h.check_timeout_and_exit();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(reason.as_deref(), Some("Test Snap-in was closed."));
        assert!(h.child.is_none());
        assert_eq!(h.state, HostState::Ended);
        assert_eq!(h.next_check_ms(), None);
    }

    #[test]
    fn test_next_check_ms_bounds() {
        let mut h = bare("svc", None);
        assert_eq!(h.next_check_ms(), None, "no child: nothing to wait for");
        h.child = Some(spawn("sleep", &["30"]));
        assert_eq!(h.next_check_ms(), Some(2000));
        h.state = HostState::Starting;
        h.ready_timeout = Duration::from_millis(300);
        assert!(h.next_check_ms().unwrap() <= 300);
        h.started_at = Some(Instant::now() - Duration::from_secs(60));
        assert_eq!(h.next_check_ms(), Some(0), "overdue timeout never underflows");
        h.stop(0);
        assert!(h.child.is_none());
    }

    #[test]
    fn test_ask_sync_requeues_other_events_in_order() {
        let mut child = spawn("cat", &[]);
        let stdin = child.stdin.take();
        let mut h = bare("svc", Some(child));
        h.stdin = stdin;
        let (tx, rx) = mpsc::channel();
        tx.send(EmbedEvent::Embed { snap: "disk".into(), info: json!({"wid": 7}) }).unwrap();
        tx.send(EmbedEvent::Eof { snap: "evt".into(), gen: 1 }).unwrap();
        tx.send(EmbedEvent::Reply { snap: "svc".into(), text: "42".into() }).unwrap();
        tx.send(EmbedEvent::Key { key: "f10".into() }).unwrap();
        assert_eq!(h.ask_sync("Q", &rx, &tx, 2000).as_deref(), Some("42"));
        let rest: Vec<EmbedEvent> = rx.try_iter().collect();
        assert!(matches!(&rest[0], EmbedEvent::Embed { snap, .. } if snap == "disk"));
        assert!(matches!(&rest[1], EmbedEvent::Eof { snap, gen: 1 } if snap == "evt"));
        assert!(matches!(&rest[2], EmbedEvent::Key { key } if key == "f10"));
        assert_eq!(rest.len(), 3);

        // Own EOF ends the wait early (no 2 s stall) and stays queued for the main loop.
        tx.send(EmbedEvent::Eof { snap: "svc".into(), gen: 3 }).unwrap();
        let t = Instant::now();
        assert_eq!(h.ask_sync("Q", &rx, &tx, 2000), None);
        assert!(t.elapsed() < Duration::from_millis(1500));
        assert!(matches!(rx.try_recv(), Ok(EmbedEvent::Eof { gen: 3, .. })));
        h.stop(200);
    }
}
