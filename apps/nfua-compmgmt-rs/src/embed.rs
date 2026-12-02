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
    Eof { snap: String },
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

                if let Some(out) = stdout {
                    let snap = self.id.clone();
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
                            }
                        }
                        let _ = tx.send(EmbedEvent::Eof { snap });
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

    pub fn ask_sync(&mut self, line: &str, rx: &Receiver<EmbedEvent>, timeout_ms: u64) -> Option<String> {
        if !self.send(line) {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if let Some(r) = self.pending_replies.pop_front() {
                return Some(r);
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(EmbedEvent::Reply { snap, text }) if snap == self.id => return Some(text),
                Ok(EmbedEvent::Eof { snap }) if snap == self.id => return None,
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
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

    pub fn handle_eof(&mut self) -> Option<String> {
        if let Some(reason) = self.check_timeout_and_exit() {
            return Some(reason);
        }
        if let Some(mut ch) = self.child.take() {
            let exit = ch.wait().ok();
            let was = self.state;
            self.stdin = None;
            self.child_wid = 0;
            if was == HostState::Failed {
                return None;
            }
            self.state = HostState::Ended;
            self.reason = match exit.and_then(|e| e.code()) {
                None => format!("{} stopped unexpectedly.", self.title),
                Some(code) if was == HostState::Starting => {
                    format!("{} ended before showing its window (exit code {code}).", self.title)
                }
                Some(_) => format!("{} was closed.", self.title),
            };
            return Some(self.reason.clone());
        }
        None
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
