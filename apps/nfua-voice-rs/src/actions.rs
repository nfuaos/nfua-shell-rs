//! Safe command executor mirroring `nfua-voice/actions.py`.
//!
//! Automatically runs in dry-run mode whenever `$NFUA_VOICE_DRY_RUN=1`, an
//! automation marker, or a test harness is active. Never sends real X11
//! mutations to `:0` during tests; supports injectable `ActionRunner` mocks.

use crate::catalog::{norm, App, Catalog};
use crate::{parse, wire};
use nfua_common_rs::{lockwatch, paths, protected};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use x11rb::connection::Connection;
use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, Window as XWin,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const HELP_CLASS: &str = "nfua-voice-panel";

const SKIP_TYPES: &[&str] = &[
    "_NET_WM_WINDOW_TYPE_DESKTOP",
    "_NET_WM_WINDOW_TYPE_DOCK",
    "_NET_WM_WINDOW_TYPE_SPLASH",
    "_NET_WM_WINDOW_TYPE_NOTIFICATION",
    "_NET_WM_WINDOW_TYPE_TOOLTIP",
    "_NET_WM_WINDOW_TYPE_MENU",
    "_NET_WM_WINDOW_TYPE_POPUP_MENU",
    "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
];

const SHELL_CLASSES: &[&str] = &[
    "taskbar.py",
    "desktop.py",
    "xfdesktop",
    "xfce4-panel",
    "nfua-desktop",
    "nfua-taskbar",
    "nfua-tray",
    "nfua-actioncenter",
    "nfua-osd",
    "nfua-voice",
    "nfua-cad",
    "nfua-lockscreen",
];

#[derive(Debug, Clone)]
pub struct ManagedWindow {
    pub xid: u32,
    pub instance: String,
    pub wclass: String,
    pub title: String,
    pub pid: u32,
}

impl ManagedWindow {
    pub fn keys(&self) -> HashSet<String> {
        let mut s = HashSet::new();
        if !self.instance.is_empty() {
            s.insert(self.instance.to_ascii_lowercase());
        }
        if !self.wclass.is_empty() {
            s.insert(self.wclass.to_ascii_lowercase());
        }
        s
    }

    #[allow(dead_code)]
    pub fn as_json(&self) -> Value {
        json!({
            "xid": format!("0x{:x}", self.xid),
            "class": [self.instance, self.wclass],
            "title": self.title,
            "pid": self.pid,
        })
    }
}

fn intern(conn: &RustConnection, name: &str) -> Option<Atom> {
    conn.intern_atom(false, name.as_bytes())
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

fn read_cardinals(conn: &RustConnection, win: XWin, atom_name: &str) -> Vec<u32> {
    let Some(atom) = intern(conn, atom_name) else {
        return Vec::new();
    };
    let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::ANY, 0, 4096) else {
        return Vec::new();
    };
    let Ok(rep) = cookie.reply() else {
        return Vec::new();
    };
    rep.value32()
        .map(|it| it.collect())
        .unwrap_or_default()
}

fn read_text_prop(conn: &RustConnection, win: XWin, atom_name: &str) -> String {
    let Some(atom) = intern(conn, atom_name) else {
        return String::new();
    };
    let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::ANY, 0, 4096) else {
        return String::new();
    };
    let Ok(rep) = cookie.reply() else {
        return String::new();
    };
    String::from_utf8_lossy(&rep.value).into_owned()
}

/// List managed top-level windows (`_NET_CLIENT_LIST`), skipping docks, desktops, shell parts,
/// and protected processes.
pub fn list_windows(display: Option<&str>) -> Vec<ManagedWindow> {
    let disp = display
        .map(String::from)
        .or_else(|| env::var("DISPLAY").ok())
        .unwrap_or_default();
    if disp.is_empty() {
        return Vec::new();
    }
    let Ok((conn, screen_num)) = RustConnection::connect(Some(&disp)) else {
        return Vec::new();
    };
    let root = conn.setup().roots[screen_num].root;
    let skip_atoms: HashSet<u32> = SKIP_TYPES
        .iter()
        .filter_map(|&t| intern(&conn, t))
        .collect();
    let shell_set: HashSet<&str> = SHELL_CLASSES.iter().copied().collect();
    let self_pid = std::process::id();

    let mut out = Vec::new();
    for xid in read_cardinals(&conn, root, "_NET_CLIENT_LIST") {
        let types = read_cardinals(&conn, xid, "_NET_WM_WINDOW_TYPE");
        if types.iter().any(|t| skip_atoms.contains(t)) {
            continue;
        }
        let wm_class_raw = read_text_prop(&conn, xid, "WM_CLASS");
        let mut parts = wm_class_raw.split('\0');
        let instance = parts.next().unwrap_or("").to_string();
        let wclass = parts.next().unwrap_or("").to_string();
        let pid = read_cardinals(&conn, xid, "_NET_WM_PID")
            .first()
            .copied()
            .unwrap_or(0);
        let title_utf8 = read_text_prop(&conn, xid, "_NET_WM_NAME");
        let title = if title_utf8.is_empty() {
            read_text_prop(&conn, xid, "WM_NAME")
        } else {
            title_utf8
        };
        let w = ManagedWindow {
            xid,
            instance,
            wclass,
            title: title.trim_end_matches('\0').to_string(),
            pid,
        };
        if w.keys().iter().any(|k| shell_set.contains(k.as_str())) {
            continue;
        }
        if pid != 0 && pid != self_pid && protected::is_protected(pid) {
            continue;
        }
        out.push(w);
    }
    out
}

/// Windows belonging to `app` (exact 1:1 with `actions.windows_of`, protecting `crx_*` web apps).
pub fn windows_of<'a>(app: &App, windows: &'a [ManagedWindow]) -> Vec<&'a ManagedWindow> {
    let keys = app.wm_keys();
    let mut hits = Vec::new();
    for w in windows {
        let inst_low = w.instance.to_ascii_lowercase();
        if inst_low.starts_with("crx_") && !keys.contains(&inst_low) {
            continue;
        }
        if w.keys().iter().any(|k| keys.contains(k)) {
            hits.push(w);
        }
    }
    if !hits.is_empty() || !app.wm_class.is_empty() || !app.steam_id.is_empty() {
        return hits;
    }
    let mut names: HashSet<String> = HashSet::new();
    let lb = norm(&app.label());
    if lb.len() >= 5 {
        names.insert(lb);
    }
    for a in &app.aliases {
        let an = norm(a);
        if an.len() >= 5 {
            names.insert(an);
        }
    }
    for w in windows {
        let title = norm(&w.title);
        if names
            .iter()
            .any(|n| title == *n || title.ends_with(&format!(" {n}")))
        {
            hits.push(w);
        }
    }
    hits
}

fn ancestors(mut pid: u32) -> HashSet<u32> {
    let mut out = HashSet::new();
    for _ in 0..64 {
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            break;
        };
        let Some(rp) = stat.rfind(')') else {
            break;
        };
        let ppid = stat[rp + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if ppid <= 1 || !out.insert(ppid) {
            break;
        }
        pid = ppid;
    }
    out
}

/// Optional test/mock runner intercepting `start`, `call`, `query`, and `x11` requests.
pub trait ActionRunner {
    fn start(&mut self, argv: &[String]) -> bool;
    fn call(&mut self, argv: &[String]) -> Option<String>;
    fn query(&mut self, argv: &[String]) -> Option<String>;
    fn x11(&mut self, msg: &str, xid: u32, values: &[u32]) -> bool;
    fn windows(&self) -> Option<Vec<ManagedWindow>> {
        None
    }
    fn active_window(&self) -> Option<Option<ManagedWindow>> {
        None
    }
}

pub struct Executor<'a> {
    pub dry_run: bool,
    pub display: Option<String>,
    pub runner: Option<&'a mut dyn ActionRunner>,
    pub did: Vec<Value>,
    pub real_x: bool,
}

impl<'a> Executor<'a> {
    pub fn new(
        dry_run: Option<bool>,
        display: Option<String>,
        runner: Option<&'a mut dyn ActionRunner>,
    ) -> Self {
        let forced = wire::forced_dry_run();
        let eff_dry = match dry_run {
            Some(d) => d || forced,
            None => forced,
        };
        let disp = display
            .clone()
            .or_else(|| env::var("DISPLAY").ok())
            .unwrap_or_default();
        let is_real_disp = disp.is_empty() || disp == ":0" || disp == ":0.0" || disp == ":";
        let real_x = !eff_dry || (wire::env_var("TEST_REAL_X").as_deref() == Some("1") && !is_real_disp);
        Self {
            dry_run: eff_dry,
            display,
            runner,
            did: Vec::new(),
            real_x,
        }
    }

    fn record(&mut self, entry: Value) {
        self.did.push(entry);
    }

    fn start(&mut self, argv: &[String], name: &str) -> bool {
        self.record(json!({ "kind": "start", "argv": argv }));
        if let Some(ref mut r) = self.runner {
            return r.start(argv);
        }
        if self.dry_run {
            return true;
        }
        let slug: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .chars()
            .take(30)
            .collect();
        let slug = if slug.is_empty() { "app".to_string() } else { slug };
        let unit = format!("{}-{slug}-{}", wire::APP, std::process::id());
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", &format!("--unit={unit}")]);
        cmd.args(argv);
        paths::spawn_reaped(&mut cmd).is_ok()
    }

    fn call(&mut self, argv: &[String]) -> Option<String> {
        self.record(json!({ "kind": "call", "argv": argv }));
        if let Some(ref mut r) = self.runner {
            return r.call(argv);
        }
        if self.dry_run {
            return Some(String::new());
        }
        let (prog, args) = argv.split_first()?;
        let out = Command::new(prog).args(args).output().ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            None
        }
    }

    fn run_cmd(&mut self, argv: &[String]) -> (i32, String) {
        self.record(json!({ "kind": "call", "argv": argv }));
        if let Some(ref mut r) = self.runner {
            let out = r.call(argv).unwrap_or_default();
            return (0, out);
        }
        if self.dry_run {
            return (0, String::new());
        }
        let Some((prog, args)) = argv.split_first() else {
            return (1, String::new());
        };
        match Command::new(prog).args(args).output() {
            Ok(o) => (
                o.status.code().unwrap_or(1),
                String::from_utf8_lossy(&o.stdout).into_owned(),
            ),
            Err(e) => (1, json!({ "why": e.to_string() }).to_string()),
        }
    }

    fn query(&mut self, argv: &[String]) -> Option<String> {
        if let Some(ref mut r) = self.runner {
            return r.query(argv);
        }
        let (prog, args) = argv.split_first()?;
        let out = Command::new(prog).args(args).output().ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            None
        }
    }

    fn x_message(&mut self, name: &str, xid: u32, values: &[u32], what: &str) -> bool {
        self.record(json!({
            "kind": "x11",
            "message": name,
            "window": format!("0x{:x}", xid),
            "what": what,
        }));
        if let Some(ref mut r) = self.runner {
            return r.x11(name, xid, values);
        }
        if !self.real_x {
            return true;
        }
        let disp = self
            .display
            .clone()
            .or_else(|| env::var("DISPLAY").ok())
            .unwrap_or_default();
        let Ok((conn, screen_num)) = RustConnection::connect(Some(&disp)) else {
            return false;
        };
        let root = conn.setup().roots[screen_num].root;
        let Some(msg_atom) = intern(&conn, name) else {
            return false;
        };
        let mut data = [0u32; 5];
        for (i, &v) in values.iter().take(5).enumerate() {
            data[i] = v;
        }
        let ev = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: if xid == 0 { root } else { xid },
            type_: msg_atom,
            data: ClientMessageData::from(data),
        };
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = conn.send_event(false, root, mask, ev);
        let _ = conn.sync();
        true
    }

    fn x_state_atoms(&self, a1: &str, a2: &str) -> (u32, u32) {
        let disp = self
            .display
            .clone()
            .or_else(|| env::var("DISPLAY").ok())
            .unwrap_or_default();
        if disp.is_empty() {
            return (0, 0);
        }
        let Ok((conn, _)) = RustConnection::connect(Some(&disp)) else {
            return (0, 0);
        };
        (
            intern(&conn, a1).unwrap_or(0),
            intern(&conn, a2).unwrap_or(0),
        )
    }

    fn windows(&self) -> Vec<ManagedWindow> {
        if let Some(ref r) = self.runner {
            if let Some(w) = r.windows() {
                return w;
            }
        }
        list_windows(self.display.as_deref())
    }

    fn active(&self) -> Option<ManagedWindow> {
        if let Some(ref r) = self.runner {
            if let Some(aw) = r.active_window() {
                return aw;
            }
        }
        let disp = self
            .display
            .clone()
            .or_else(|| env::var("DISPLAY").ok())
            .unwrap_or_default();
        if disp.is_empty() {
            return None;
        }
        let Ok((conn, screen_num)) = RustConnection::connect(Some(&disp)) else {
            return None;
        };
        let root = conn.setup().roots[screen_num].root;
        let xid = read_cardinals(&conn, root, "_NET_ACTIVE_WINDOW")
            .first()
            .copied()
            .unwrap_or(0);
        self.windows().into_iter().find(|w| w.xid == xid)
    }

    pub fn run(&mut self, plan: &Value, cat: &Catalog) -> Value {
        if plan.get("ok").and_then(Value::as_bool) != Some(true) {
            let say = plan
                .get("say")
                .and_then(Value::as_str)
                .unwrap_or("Not a command");
            return json!({ "ok": false, "say": say, "did": [] });
        }
        let gate_lock = self.runner.is_none() && (!self.dry_run || paths::in_test());
        if gate_lock && lockwatch::is_session_locked() {
            return json!({
                "ok": false,
                "say": "Screen is locked",
                "did": [],
                "dry_run": self.dry_run,
            });
        }
        let mut say = plan
            .get("say")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut ok = true;
        if let Some(acts) = plan.get("actions").and_then(Value::as_array) {
            for (idx, act) in acts.iter().enumerate() {
                let kind = act.get("do").and_then(Value::as_str).unwrap_or("");
                match self.dispatch(kind, act, cat) {
                    ActionResult::Ok => {}
                    ActionResult::Say(s) => say = s,
                    ActionResult::Fail(msg) => {
                        ok = false;
                        say = msg;
                    }
                    ActionResult::Unknown => {
                        return json!({
                            "ok": false,
                            "say": format!("Unknown action {kind}"),
                            "did": self.did,
                        });
                    }
                }
                if kind == "lock" {
                    if idx + 1 < acts.len() {
                        say = "Locking the screen".to_string();
                    }
                    break;
                }
            }
        }
        json!({
            "ok": ok,
            "say": say,
            "did": self.did,
            "dry_run": self.dry_run,
        })
    }

    fn dispatch(&mut self, kind: &str, act: &Value, cat: &Catalog) -> ActionResult {
        match kind {
            "launch" => self.do_launch(act, cat),
            "url" => self.do_url(act),
            "folder" => self.do_folder(act),
            "file_search" => self.do_file_search(act),
            "close" => self.do_close(act, cat),
            "minimize" => self.do_minimize(act, cat),
            "focus" => self.do_focus(act, cat),
            "window" => self.do_window(act),
            "volume" => self.do_volume(act),
            "app_volume" => self.do_app_volume(act, cat),
            "desktop" => self.do_desktop(act),
            "taskview" => self.do_taskview(),
            "dnd" => self.do_dnd(act),
            "timer" => self.do_timer(act),
            "timer_cancel" => self.do_timer_cancel(),
            "clock" => self.do_clock(act),
            "clock_left" => self.do_clock_left(act),
            "layout" => self.do_layout(act),
            "type" => self.do_type(act),
            "settings" => self.do_settings(act),
            "gamemode" => self.do_gamemode(act),
            "help" => self.do_help(act),
            "brightness" => self.do_brightness(act),
            "screenshot" => self.do_screenshot(),
            "lock" => self.do_lock(),
            "media" => self.do_media(act),
            _ => ActionResult::Unknown,
        }
    }

    fn do_launch(&mut self, act: &Value, cat: &Catalog) -> ActionResult {
        let app_id = act.get("app").and_then(Value::as_str).unwrap_or("");
        let name = act.get("name").and_then(Value::as_str).unwrap_or(app_id);
        let Some(app) = cat.app_by_id(app_id) else {
            return ActionResult::Fail(format!("{name} is gone"));
        };
        if !self.start(&app.launch_argv(), &app.name) {
            return ActionResult::Fail(format!("Could not start {}", app.label()));
        }
        ActionResult::Ok
    }

    fn do_url(&mut self, act: &Value) -> ActionResult {
        let url = act.get("url").and_then(Value::as_str).unwrap_or("").trim();
        // Never hand xdg-open something it could read as an option (or nothing at all).
        if url.is_empty() || url.starts_with('-') {
            return ActionResult::Fail("Nothing to open".into());
        }
        if !self.start(&["xdg-open".into(), url.into()], "browser") {
            return ActionResult::Fail(format!("Could not open {url}"));
        }
        ActionResult::Ok
    }

    fn do_folder(&mut self, act: &Value) -> ActionResult {
        let path = act.get("path").and_then(Value::as_str).unwrap_or("").trim();
        // Never hand xdg-open something it could read as an option (or nothing at all).
        if path.is_empty() || path.starts_with('-') {
            return ActionResult::Fail("Nothing to open".into());
        }
        if !self.start(&["xdg-open".into(), path.into()], "folder") {
            return ActionResult::Fail(format!("Could not open {path}"));
        }
        ActionResult::Ok
    }

    fn do_file_search(&mut self, act: &Value) -> ActionResult {
        let q = act.get("query").and_then(Value::as_str).unwrap_or("");
        self.start(
            &[wire::program("nfua-search"), "--query".into(), q.into()],
            "search",
        );
        ActionResult::Ok
    }

    fn do_close(&mut self, act: &Value, cat: &Catalog) -> ActionResult {
        let app_id = act.get("app").and_then(Value::as_str).unwrap_or("");
        let name = act.get("name").and_then(Value::as_str).unwrap_or(app_id);
        let all_wins = self.windows();
        let wins: Vec<ManagedWindow> = cat
            .app_by_id(app_id)
            .map(|a| windows_of(a, &all_wins).into_iter().cloned().collect())
            .unwrap_or_default();
        if wins.is_empty() {
            return ActionResult::Fail(format!("{name} isn't open"));
        }
        for w in wins {
            self.x_message("_NET_CLOSE_WINDOW", w.xid, &[0, 2], &format!("close {}", w.title));
        }
        ActionResult::Ok
    }

    fn do_minimize(&mut self, act: &Value, cat: &Catalog) -> ActionResult {
        let app_id = act.get("app").and_then(Value::as_str).unwrap_or("");
        let name = act.get("name").and_then(Value::as_str).unwrap_or(app_id);
        let all_wins = self.windows();
        let wins: Vec<ManagedWindow> = cat
            .app_by_id(app_id)
            .map(|a| windows_of(a, &all_wins).into_iter().cloned().collect())
            .unwrap_or_default();
        if wins.is_empty() {
            return ActionResult::Fail(format!("{name} isn't open"));
        }
        for w in wins {
            self.x_message(
                "WM_CHANGE_STATE",
                w.xid,
                &[3],
                &format!("minimize {}", w.title),
            );
        }
        ActionResult::Ok
    }

    fn do_focus(&mut self, act: &Value, cat: &Catalog) -> ActionResult {
        let app_id = act.get("app").and_then(Value::as_str).unwrap_or("");
        let all_wins = self.windows();
        let wins: Vec<ManagedWindow> = cat
            .app_by_id(app_id)
            .map(|a| windows_of(a, &all_wins).into_iter().cloned().collect())
            .unwrap_or_default();
        let Some(last) = wins.last() else {
            return self.do_launch(act, cat);
        };
        self.x_message(
            "_NET_ACTIVE_WINDOW",
            last.xid,
            &[2, 0, 0],
            &format!("activate {}", last.title),
        );
        ActionResult::Ok
    }

    fn do_window(&mut self, act: &Value) -> ActionResult {
        let op = act.get("op").and_then(Value::as_str).unwrap_or("");
        if op == "show_desktop" {
            self.x_message("_NET_SHOWING_DESKTOP", 0, &[1], "show desktop");
            return ActionResult::Ok;
        }
        let Some(w) = self.active() else {
            return ActionResult::Fail("No window is active".into());
        };
        match op {
            "close" => {
                self.x_message("_NET_CLOSE_WINDOW", w.xid, &[0, 2], &format!("close {}", w.title));
            }
            "minimize" => {
                self.x_message("WM_CHANGE_STATE", w.xid, &[3], &format!("minimize {}", w.title));
            }
            "snap" => {
                let side = act.get("side").and_then(Value::as_str).unwrap_or("left");
                self.snap(&w, side);
            }
            "maximize" | "restore" => {
                let (v, h) = self.x_state_atoms(
                    "_NET_WM_STATE_MAXIMIZED_VERT",
                    "_NET_WM_STATE_MAXIMIZED_HORZ",
                );
                let flag = if op == "maximize" { 1 } else { 0 };
                self.x_message(
                    "_NET_WM_STATE",
                    w.xid,
                    &[flag, v, h, 2],
                    &format!("{op} {}", w.title),
                );
            }
            _ => {}
        }
        ActionResult::Ok
    }

    fn snap(&mut self, w: &ManagedWindow, side: &str) {
        let (v, h) = self.x_state_atoms(
            "_NET_WM_STATE_MAXIMIZED_VERT",
            "_NET_WM_STATE_MAXIMIZED_HORZ",
        );
        self.x_message(
            "_NET_WM_STATE",
            w.xid,
            &[0, v, h, 2],
            &format!("unmaximize {}", w.title),
        );
        let disp = self
            .display
            .clone()
            .or_else(|| env::var("DISPLAY").ok())
            .unwrap_or_default();
        if !self.real_x || disp.is_empty() {
            self.record(json!({
                "kind": "x11",
                "message": "_NET_MOVERESIZE_WINDOW",
                "window": format!("0x{:x}", w.xid),
                "what": format!("snap {side} {}", w.title),
            }));
            return;
        }
        let area = RustConnection::connect(Some(&disp)).ok().and_then(|(conn, s)| {
            let root = conn.setup().roots[s].root;
            let wa = read_cardinals(&conn, root, "_NET_WORKAREA");
            let cur = read_cardinals(&conn, root, "_NET_CURRENT_DESKTOP")
                .first()
                .copied()
                .unwrap_or(0) as usize;
            let off = if wa.len() >= 4 * (cur + 1) { 4 * cur } else { 0 };
            if wa.len() >= off + 4 {
                let fe = read_cardinals(&conn, w.xid, "_NET_FRAME_EXTENTS");
                let (fl, fr, ft, fb) = if fe.len() >= 4 {
                    (fe[0], fe[1], fe[2], fe[3])
                } else {
                    (0, 0, 0, 0)
                };
                Some((wa[off], wa[off + 1], wa[off + 2], wa[off + 3], fl, fr, ft, fb))
            } else {
                None
            }
        });
        let Some((x, y, width, height, left, right, top, bottom)) = area else {
            self.record(json!({
                "kind": "x11",
                "message": "_NET_MOVERESIZE_WINDOW",
                "window": format!("0x{:x}", w.xid),
                "what": format!("snap {side} {}", w.title),
            }));
            return;
        };
        let half = width / 2;
        let fx = if side == "left" { x } else { x + width - half };
        let flags: u32 = (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (2 << 12) | 1;
        let rw = half.saturating_sub(left + right).max(1);
        let rh = height.saturating_sub(top + bottom).max(1);
        self.x_message(
            "_NET_MOVERESIZE_WINDOW",
            w.xid,
            &[flags, fx, y, rw, rh],
            &format!("snap {side} {}", w.title),
        );
    }

    fn parse_percent(s: &str) -> Option<i32> {
        for part in s.split_whitespace() {
            if let Some(num) = part.strip_suffix('%') {
                if let Ok(v) = num.trim_matches(|c: char| !c.is_ascii_digit()).parse::<i32>() {
                    return Some(v);
                }
            }
        }
        None
    }

    fn show_volume(&mut self) {
        self.call(&[wire::program("nfua-osd"), "volume".into(), "show".into()]);
    }

    fn do_volume(&mut self, act: &Value) -> ActionResult {
        let op = act.get("op").and_then(Value::as_str).unwrap_or("");
        let sink = "@DEFAULT_SINK@";
        if op == "up" || op == "down" {
            let by = act.get("by").and_then(Value::as_i64).unwrap_or(10) as i32;
            let cur = self
                .call(&["pactl".into(), "get-sink-volume".into(), sink.into()])
                .and_then(|s| Self::parse_percent(&s));
            let Some(cur) = cur else {
                if self.dry_run || self.runner.is_some() {
                    let sign = if op == "up" { "+" } else { "-" };
                    self.call(&[
                        "pactl".into(),
                        "set-sink-volume".into(),
                        sink.into(),
                        format!("{sign}{by}%"),
                    ]);
                    return ActionResult::Ok;
                }
                return ActionResult::Fail("Could not read the volume".into());
            };
            let new = if op == "up" { cur + by } else { cur - by }.clamp(0, 100);
            if op == "up" {
                self.call(&["pactl".into(), "set-sink-mute".into(), sink.into(), "0".into()]);
            }
            self.call(&[
                "pactl".into(),
                "set-sink-volume".into(),
                sink.into(),
                format!("{new}%"),
            ]);
            self.show_volume();
            return ActionResult::Say(format!("Volume {new}% (was {cur}%)"));
        }
        match op {
            "mute" => {
                self.call(&["pactl".into(), "set-sink-mute".into(), sink.into(), "1".into()]);
            }
            "unmute" => {
                self.call(&["pactl".into(), "set-sink-mute".into(), sink.into(), "0".into()]);
            }
            "set" => {
                let v = act.get("value").and_then(Value::as_i64).unwrap_or(50);
                self.call(&["pactl".into(), "set-sink-mute".into(), sink.into(), "0".into()]);
                self.call(&[
                    "pactl".into(),
                    "set-sink-volume".into(),
                    sink.into(),
                    format!("{v}%"),
                ]);
            }
            _ => {}
        }
        self.show_volume();
        ActionResult::Ok
    }

    fn sink_inputs(&mut self) -> Vec<Value> {
        let out = self
            .query(&["pactl".into(), "-f".into(), "json".into(), "list".into(), "sink-inputs".into()])
            .unwrap_or_default();
        match serde_json::from_str::<Value>(&out) {
            Ok(Value::Array(arr)) => arr,
            _ => Vec::new(),
        }
    }

    fn do_app_volume(&mut self, act: &Value, cat: &Catalog) -> ActionResult {
        let app_id = act.get("app").and_then(Value::as_str).unwrap_or("");
        let name = act.get("name").and_then(Value::as_str).unwrap_or(app_id);
        let Some(app) = cat.app_by_id(app_id) else {
            return ActionResult::Fail(format!("{name} is not playing any sound"));
        };
        let wins = self.windows();
        let pids: HashSet<u32> = windows_of(app, &wins)
            .into_iter()
            .filter_map(|w| if w.pid != 0 { Some(w.pid) } else { None })
            .collect();
        let mut names: HashSet<String> = HashSet::new();
        for s in std::iter::once(app.name.as_str())
            .chain(std::iter::once(app.label().as_str()))
            .chain(app.aliases.iter().map(String::as_str))
        {
            let n = norm(s);
            if !n.is_empty() {
                names.insert(n);
            }
        }
        let keys = app.wm_keys();
        let streams: Vec<Value> = self
            .sink_inputs()
            .into_iter()
            .filter(|si| {
                let props = si.get("properties").and_then(Value::as_object);
                let pid = props
                    .and_then(|p| p.get("application.process.id"))
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                let aname = props
                    .and_then(|p| p.get("application.name"))
                    .and_then(Value::as_str)
                    .map(norm)
                    .unwrap_or_default();
                let bin = props
                    .and_then(|p| p.get("application.process.binary"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                (pid != 0 && !pids.is_empty() && (pids.contains(&pid) || !ancestors(pid).is_disjoint(&pids)))
                    || names.contains(&aname)
                    || keys.contains(&bin)
            })
            .collect();
        if streams.is_empty() {
            return ActionResult::Fail(format!("{name} is not playing any sound"));
        }
        let op = act.get("op").and_then(Value::as_str).unwrap_or("");
        for si in streams {
            let idx = si
                .get("index")
                .map(|v| v.to_string().trim_matches('"').to_string())
                .unwrap_or_default();
            match op {
                "mute" => {
                    self.call(&["pactl".into(), "set-sink-input-mute".into(), idx, "1".into()]);
                }
                "unmute" => {
                    self.call(&["pactl".into(), "set-sink-input-mute".into(), idx, "0".into()]);
                }
                "set" => {
                    let val = act.get("value").and_then(Value::as_i64).unwrap_or(50);
                    self.call(&["pactl".into(), "set-sink-input-mute".into(), idx.clone(), "0".into()]);
                    self.call(&[
                        "pactl".into(),
                        "set-sink-input-volume".into(),
                        idx,
                        format!("{val}%"),
                    ]);
                }
                _ => {
                    let cur = si
                        .get("volume")
                        .and_then(Value::as_object)
                        .and_then(|v| {
                            v.values().find_map(|ch| {
                                ch.get("value_percent")
                                    .and_then(Value::as_str)
                                    .and_then(Self::parse_percent)
                            })
                        });
                    let by = act.get("by").and_then(Value::as_i64).unwrap_or(10) as i32;
                    let arg = match cur {
                        Some(c) => {
                            let nv = if op == "up" { c + by } else { c - by }.clamp(0, 100);
                            format!("{nv}%")
                        }
                        None => format!("{}{by}%", if op == "up" { "+" } else { "-" }),
                    };
                    self.call(&["pactl".into(), "set-sink-input-volume".into(), idx, arg]);
                }
            }
        }
        ActionResult::Ok
    }

    fn do_desktop(&mut self, act: &Value) -> ActionResult {
        let op = act.get("op").and_then(Value::as_str).unwrap_or("go");
        if matches!(op, "next" | "previous" | "new") {
            let word = match op {
                "next" => "right",
                "previous" => "left",
                _ => "new",
            };
            if self
                .call(&[wire::program("nfua-alttab"), "--desktop".into(), word.into()])
                .is_none()
            {
                return ActionResult::Fail("The desktops did not answer".into());
            }
            return ActionResult::Ok;
        }
        let n = act.get("n").and_then(Value::as_i64).unwrap_or(1) as u32;
        if op == "move" {
            let Some(w) = self.active() else {
                return ActionResult::Fail("No window is active".into());
            };
            self.x_message(
                "_NET_WM_DESKTOP",
                w.xid,
                &[n.saturating_sub(1), 2],
                &format!("move {} to desktop {n}", w.title),
            );
            return ActionResult::Ok;
        }
        self.x_message(
            "_NET_CURRENT_DESKTOP",
            0,
            &[n.saturating_sub(1), 0],
            &format!("go to desktop {n}"),
        );
        ActionResult::Ok
    }

    fn do_taskview(&mut self) -> ActionResult {
        if self
            .call(&[wire::program("nfua-alttab"), "--taskview".into()])
            .is_none()
        {
            return ActionResult::Fail("Task View did not answer".into());
        }
        ActionResult::Ok
    }

    fn do_dnd(&mut self, act: &Value) -> ActionResult {
        let op = act.get("op").and_then(Value::as_str).unwrap_or("on");
        let val = if op == "off" {
            "off".to_string()
        } else if let Some(mins) = act.get("minutes").and_then(Value::as_i64) {
            format!("+{mins}")
        } else {
            "on".to_string()
        };
        if self
            .call(&[
                wire::program("nfua-actioncenter"),
                "--set".into(),
                format!("focus_assist={val}"),
            ])
            .is_none()
        {
            return ActionResult::Fail("The Notification Center did not answer".into());
        }
        ActionResult::Ok
    }

    fn do_timer(&mut self, act: &Value) -> ActionResult {
        let text = act.get("text").and_then(Value::as_str).unwrap_or("");
        let secs = act.get("seconds").and_then(Value::as_i64).unwrap_or(60);
        let human = act
            .get("human")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| format!("{secs} s"));
        let title_en = if text.is_empty() { "Timer" } else { "Reminder" };
        let title_ui = crate::i18n::tr(title_en);
        let app_ui = crate::i18n::tr("Voice Commands");
        let body = if text.is_empty() {
            crate::i18n::timer_up_body(&human)
        } else {
            text.to_string()
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let unit = format!("{}-timer-{ts}-{}", wire::APP, std::process::id());
        let argv = vec![
            "systemd-run".into(),
            "--user".into(),
            "--collect".into(),
            "--quiet".into(),
            format!("--unit={unit}"),
            format!("--on-active={secs}s"),
            "--timer-property=AccuracySec=1s".into(),
            format!("--description=Voice Commands {}", title_en.to_ascii_lowercase()),
            "notify-send".into(),
            format!("--app-name={app_ui}"),
            "--urgency=critical".into(),
            title_ui.into(),
            body,
        ];
        if self.call(&argv).is_none() {
            return ActionResult::Fail("Could not set the timer".into());
        }
        ActionResult::Ok
    }

    fn do_timer_cancel(&mut self) -> ActionResult {
        self.call(&[
            "systemctl".into(),
            "--user".into(),
            "stop".into(),
            format!("{}-timer-*.timer", wire::APP),
        ]);
        ActionResult::Ok
    }

    fn live_timers(&mut self) -> Vec<Value> {
        let Some(cmd) = wire::find_command("nfua-clock") else {
            return Vec::new();
        };
        let out = self
            .query(&[
                cmd.to_string_lossy().into_owned(),
                "--list".into(),
                "--json".into(),
            ])
            .unwrap_or_default();
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&out) else {
            return Vec::new();
        };
        let mut ts: Vec<Value> = obj
            .get("timers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|x| {
                matches!(
                    x.get("state").and_then(Value::as_str),
                    Some("running" | "paused")
                )
            })
            .collect();
        ts.sort_by(|a, b| {
            let ra = a.get("state").and_then(Value::as_str) != Some("running");
            let rb = b.get("state").and_then(Value::as_str) != Some("running");
            let la = a.get("left").and_then(Value::as_f64).unwrap_or(0.0);
            let lb = b.get("left").and_then(Value::as_f64).unwrap_or(0.0);
            ra.cmp(&rb).then_with(|| la.total_cmp(&lb))
        });
        ts
    }

    fn do_clock(&mut self, act: &Value) -> ActionResult {
        let mut args: Vec<String> = act
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let Some(clock_cmd) = wire::find_command("nfua-clock") else {
            if let Some(fb) = act.get("fallback") {
                let fb_do = fb.get("do").and_then(Value::as_str).unwrap_or("");
                if fb_do == "timer" {
                    return self.do_timer(fb);
                } else if fb_do == "timer_cancel" {
                    return self.do_timer_cancel();
                }
            }
            return ActionResult::Fail("The Clock is not installed".into());
        };
        if act.get("need_label").and_then(Value::as_bool) == Some(true) {
            let ts = self.live_timers();
            if let Some(first_label) = ts
                .first()
                .and_then(|x| x.get("label"))
                .and_then(Value::as_str)
            {
                if !args.is_empty() {
                    args.insert(1, first_label.to_string());
                }
            } else if !(self.dry_run || self.runner.is_some()) {
                return ActionResult::Fail("No timer is running".into());
            }
        }
        let mut argv = vec![clock_cmd.to_string_lossy().into_owned()];
        argv.extend(args);
        let (rc, out) = self.run_cmd(&argv);
        if rc != 0 {
            let why = serde_json::from_str::<Value>(&out)
                .ok()
                .and_then(|v| v.get("why").and_then(Value::as_str).map(String::from))
                .unwrap_or_else(|| "refused".into());
            return ActionResult::Fail(format!("Clock: {why}"));
        }
        ActionResult::Ok
    }

    fn do_clock_left(&mut self, act: &Value) -> ActionResult {
        let mut ts = self.live_timers();
        if let Some(lab) = act.get("label").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let want = norm(lab);
            let filtered: Vec<Value> = ts
                .iter()
                .filter(|x| norm(x.get("label").and_then(Value::as_str).unwrap_or("")) == want)
                .cloned()
                .collect();
            if !filtered.is_empty() {
                ts = filtered;
            }
        }
        if ts.is_empty() {
            return ActionResult::Fail("No timer is running".into());
        }
        let mut parts = Vec::new();
        for x in ts.iter().take(3) {
            let secs = x.get("left").and_then(Value::as_f64).unwrap_or(0.0).round() as i64;
            let m_tot = secs / 60;
            let sec = secs % 60;
            let h = m_tot / 60;
            let m = m_tot % 60;
            let left = if h > 0 {
                format!("{h}:{m:02}:{sec:02}")
            } else {
                format!("{m}:{sec:02}")
            };
            let lab = x
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Timer");
            let paused = if x.get("state").and_then(Value::as_str) == Some("paused") {
                " (paused)"
            } else {
                ""
            };
            parts.push(format!("{lab} {left} left{paused}"));
        }
        ActionResult::Say(parts.join("; "))
    }

    fn do_layout(&mut self, act: &Value) -> ActionResult {
        let out = self
            .query(&["setxkbmap".into(), "-query".into()])
            .unwrap_or_default();
        let names: Vec<String> = out
            .lines()
            .find_map(|ln| ln.strip_prefix("layout:"))
            .map(|r| {
                r.trim()
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if names.len() < 2 {
            return ActionResult::Fail("There is only one keyboard layout".into());
        }
        let group = if let Some(to) = act.get("to").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let low = to.to_ascii_lowercase();
            let code = match low.as_str() {
                "english" | "american" | "us" | "usa" => "us",
                "british" | "uk" => "gb",
                "ukrainian" | "ua" => "ua",
                "german" | "de" => "de",
                "polish" | "pl" => "pl",
                "french" | "fr" => "fr",
                "spanish" | "es" => "es",
                "italian" | "it" => "it",
                "czech" | "cz" => "cz",
                other => other,
            };
            match names.iter().position(|n| n == code) {
                Some(idx) => Some(idx),
                None => {
                    return ActionResult::Fail(format!(
                        "No {} keyboard layout ({})",
                        crate::catalog::title_case(to),
                        names.join(", ")
                    ));
                }
            }
        } else {
            None
        };
        let label = act.get("to").and_then(Value::as_str).unwrap_or("next");
        self.record(json!({
            "kind": "x11",
            "message": "XkbLockGroup",
            "what": format!("layout {label}"),
        }));
        if let Some(ref mut r) = self.runner {
            r.x11(
                "XkbLockGroup",
                0,
                &[group.map(|g| g as u32).unwrap_or(u32::MAX)],
            );
            return ActionResult::Ok;
        }
        if !self.real_x {
            return ActionResult::Ok;
        }
        if let Err(e) = wire::xkb_lock_group(group, names.len()) {
            return ActionResult::Fail(e);
        }
        ActionResult::Ok
    }

    fn do_type(&mut self, act: &Value) -> ActionResult {
        let raw = act.get("text").and_then(Value::as_str).unwrap_or("");
        let text = sanitize_type_text(raw);
        if text.is_empty() {
            return ActionResult::Fail("Nothing safe to type".into());
        }
        if self.real_x {
            if let Some(why) = inspect_active_window_for_type() {
                return ActionResult::Fail(format!(
                    "Refused to type into sensitive window ({why})"
                ));
            }
        }
        if self
            .call(&[wire::program(wire::DICTATE), "--type".into(), text])
            .is_none()
        {
            return ActionResult::Fail("Could not type the text".into());
        }
        ActionResult::Ok
    }

    fn do_settings(&mut self, act: &Value) -> ActionResult {
        let page = act.get("page").and_then(Value::as_str).unwrap_or("");
        self.start(
            &[wire::program("nfua-settings"), "--page".into(), page.into()],
            "settings",
        );
        ActionResult::Ok
    }

    fn do_gamemode(&mut self, act: &Value) -> ActionResult {
        let op = act.get("op").and_then(Value::as_str).unwrap_or("toggle");
        let flag = match op {
            "on" => "--on",
            "off" => "--off",
            _ => "--toggle",
        };
        if self
            .call(&[wire::program("nfua-gamemode"), flag.into()])
            .is_none()
        {
            return ActionResult::Fail("Game Mode did not answer".into());
        }
        ActionResult::Ok
    }

    fn do_help(&mut self, act: &Value) -> ActionResult {
        let tab = act.get("tab").and_then(Value::as_str).unwrap_or("commands");
        for w in self.windows() {
            if w.keys().contains(HELP_CLASS) {
                self.x_message("_NET_ACTIVE_WINDOW", w.xid, &[2, 0, 0], "activate the panel");
                return ActionResult::Ok;
            }
        }
        let mut argv = paths::self_exec_argv(wire::APP);
        argv.extend(["--panel".into(), "--tab".into(), tab.into()]);
        self.start(&argv, "panel");
        ActionResult::Ok
    }

    fn brightness_device(&mut self, osd: &str, ddc: bool) -> Option<String> {
        let mut argv = vec![osd.into(), "--get-brightness".into(), "--json".into()];
        if ddc {
            argv.push("--ddc".into());
        }
        let out = self.query(&argv)?;
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&out) else {
            return None;
        };
        if let Some(def) = obj.get("default").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(def.to_string());
        }
        if ddc {
            if let Some(arr) = obj.get("devices").and_then(Value::as_array) {
                for d in arr {
                    if d.get("type").and_then(Value::as_str) == Some("ddc") {
                        if let Some(id) = d.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
                        {
                            return Some(id.to_string());
                        }
                    }
                }
            }
        }
        None
    }

    fn do_brightness(&mut self, act: &Value) -> ActionResult {
        let n = act.get("value").and_then(Value::as_i64).unwrap_or(50);
        if let Some(own) = wire::find_command("brightness-toggle") {
            self.start(&[own.to_string_lossy().into_owned(), n.to_string()], "brightness");
            return ActionResult::Ok;
        }
        let Some(osd) = wire::find_command("nfua-osd") else {
            return ActionResult::Fail(
                "Brightness needs the volume and brightness indicator (nfua-osd)".into(),
            );
        };
        let osd_s = osd.to_string_lossy().into_owned();
        let dev = self
            .brightness_device(&osd_s, false)
            .or_else(|| self.brightness_device(&osd_s, true));
        let Some(device) = dev else {
            return ActionResult::Fail("This PC has no brightness control".into());
        };
        if self
            .call(&[osd_s, "brightness".into(), n.to_string(), "--device".into(), device])
            .is_none()
        {
            return ActionResult::Fail("Could not change the brightness".into());
        }
        ActionResult::Ok
    }

    fn do_screenshot(&mut self) -> ActionResult {
        self.start(&[wire::program("snip")], "snip");
        ActionResult::Ok
    }

    fn do_lock(&mut self) -> ActionResult {
        self.call(&["loginctl".into(), "lock-session".into()]);
        ActionResult::Ok
    }

    fn do_media(&mut self, act: &Value) -> ActionResult {
        let op = act.get("op").and_then(Value::as_str).unwrap_or("Play");
        let out = self
            .call(&[
                "gdbus".into(),
                "call".into(),
                "--session".into(),
                "--dest".into(),
                "org.freedesktop.DBus".into(),
                "--object-path".into(),
                "/org/freedesktop/DBus".into(),
                "--method".into(),
                "org.freedesktop.DBus.ListNames".into(),
            ])
            .unwrap_or_default();
        let mut players = Vec::new();
        for tok in out.split('\'') {
            if tok.starts_with("org.mpris.MediaPlayer2.") {
                players.push(tok.to_string());
            }
        }
        if self.dry_run && players.is_empty() {
            players.push("org.mpris.MediaPlayer2.(player)".into());
        }
        if players.is_empty() {
            return ActionResult::Fail("No media player is running".into());
        }
        let mut target = players[0].clone();
        if matches!(op, "Pause" | "Next" | "Previous") {
            for p in &players {
                if let Some(st) = self.call(&[
                    "gdbus".into(),
                    "call".into(),
                    "--session".into(),
                    "--dest".into(),
                    p.clone(),
                    "--object-path".into(),
                    "/org/mpris/MediaPlayer2".into(),
                    "--method".into(),
                    "org.freedesktop.DBus.Properties.Get".into(),
                    "org.mpris.MediaPlayer2.Player".into(),
                    "PlaybackStatus".into(),
                ]) {
                    if st.contains("Playing") {
                        target = p.clone();
                        break;
                    }
                }
            }
        }
        self.call(&[
            "gdbus".into(),
            "call".into(),
            "--session".into(),
            "--dest".into(),
            target,
            "--object-path".into(),
            "/org/mpris/MediaPlayer2".into(),
            "--method".into(),
            format!("org.mpris.MediaPlayer2.Player.{op}"),
        ]);
        ActionResult::Ok
    }
}

enum ActionResult {
    Ok,
    Say(String),
    Fail(String),
    Unknown,
}

/// Parse and execute one spoken sentence (always dry-run inside automation / harness).
pub fn run_text(
    text: &str,
    cat: &mut Catalog,
    dry_run: Option<bool>,
    display: Option<String>,
    context: Option<&str>,
) -> Value {
    let p = parse::plan(text, cat, None, true, context);
    let mut ex = Executor::new(dry_run, display, None);
    let t0 = Instant::now();
    let mut res = ex.run(&p, cat);
    if let Some(obj) = res.as_object_mut() {
        obj.insert(
            "heard".into(),
            p.get("heard").cloned().unwrap_or_else(|| json!("")),
        );
        obj.insert("text".into(), json!(text));
        for key in ["fixed", "suggest"] {
            if let Some(v) = p.get(key) {
                obj.insert(key.into(), v.clone());
            }
        }
        obj.insert("ms".into(), json!(t0.elapsed().as_millis() as u64));
    }
    res
}

/// Helper to construct a minimal status map for `--windows` CLI output.
pub fn format_windows_report(cat: &Catalog) -> Vec<String> {
    let mut lines = Vec::new();
    for w in list_windows(None) {
        let single = [w.clone()];
        let owners: Vec<&str> = cat
            .apps
            .iter()
            .filter(|a| !windows_of(a, &single).is_empty())
            .map(|a| a.name.as_str())
            .collect();
        let owner_str = if owners.is_empty() {
            "?".to_string()
        } else {
            owners.join(", ")
        };
        let title_short: String = w.title.chars().take(40).collect();
        let cls = format!("{}/{}", w.instance, w.wclass);
        lines.push(format!(
            "0x{:x}  {:<40} {}  -> {}",
            w.xid, cls, title_short, owner_str
        ));
    }
    lines
}

/// Extract key/value map helper (used by daemon logging).
#[allow(dead_code)]
pub fn result_did_lines(res: &Value) -> Vec<String> {
    res.get("did")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| v.to_string()).collect())
        .unwrap_or_default()
}

/// Ensure JSON objects remain clean for tests.
#[allow(dead_code)]
pub fn empty_map() -> Map<String, Value> {
    Map::new()
}

/// Strip `\r`, `\n`, `\t`, and all control characters before voice-typing into any window.
pub fn sanitize_type_text(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '\t') && !c.is_control())
        .collect()
}

/// Returns `Some(reason)` when voice typing MUST be refused for the active window
/// (auth prompts, lock screen, CAD, Run box, Accounts, password managers, `sudo` terminals).
pub fn sensitive_type_target_reason(
    wm_class: &str,
    title: &str,
    exe_name: Option<&str>,
    child_comms: &[String],
) -> Option<&'static str> {
    const BLOCKED_APPS: &[&str] = &[
        "nfua-polkit-agent",
        "polkit",
        "nfua-cad",
        "nfua-lockscreen",
        "nfua-run",
        "nfua-accounts",
        "pinentry",
        "ssh-askpass",
        "gcr-prompter",
        "keepassxc",
        "keepass",
        "bitwarden",
        "1password",
        "enpass",
        "seahorse",
    ];
    const TERMINAL_APPS: &[&str] = &[
        "nfua-terminal",
        "xfce4-terminal",
        "gnome-terminal",
        "konsole",
        "alacritty",
        "kitty",
        "wezterm",
        "xterm",
        "urxvt",
        "rxvt",
        "tilix",
        "terminator",
        "foot",
        "lxterminal",
        "mate-terminal",
        "qterminal",
        "st-256color",
    ];
    const PRIVILEGED_CMDS: &[&str] = &[
        "sudo",
        "su",
        "passwd",
        "ssh",
        "pkexec",
        "doas",
        "gpg",
        "ssh-add",
        "ssh-keygen",
        "pinentry",
    ];

    let cls_low = wm_class.replace('\0', " ").to_ascii_lowercase();
    let title_low = title.to_ascii_lowercase();
    let exe_low = exe_name
        .map(|s| s.strip_suffix(" (deleted)").unwrap_or(s).to_ascii_lowercase())
        .unwrap_or_default();

    for &tok in BLOCKED_APPS {
        if cls_low.contains(tok) || exe_low.contains(tok) {
            return Some(tok);
        }
    }

    let is_term = TERMINAL_APPS
        .iter()
        .any(|&t| cls_low.contains(t) || exe_low == t || exe_low.ends_with(t));
    if is_term {
        for comm in child_comms {
            let c_low = comm.trim().to_ascii_lowercase();
            for &cmd in PRIVILEGED_CMDS {
                if c_low == cmd || (cmd == "pinentry" && c_low.starts_with("pinentry")) {
                    return Some(cmd);
                }
            }
        }
        for &cmd in PRIVILEGED_CMDS {
            if title_low
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                .any(|tok| tok == cmd || (cmd == "pinentry" && tok.starts_with("pinentry")))
            {
                return Some(cmd);
            }
        }
    }
    None
}

fn collect_child_comms(root_pid: u32, max_depth: usize, out: &mut Vec<String>) {
    let mut frontier = vec![root_pid];
    for _ in 0..max_depth {
        if frontier.is_empty() || out.len() >= 64 {
            break;
        }
        let mut next = Vec::new();
        for pid in frontier {
            let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
                continue;
            };
            for task in tasks.flatten() {
                let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                    continue;
                };
                for tok in children.split_whitespace() {
                    if let Ok(cpid) = tok.parse::<u32>() {
                        if let Ok(comm) = fs::read_to_string(format!("/proc/{cpid}/comm")) {
                            let c = comm.trim().to_string();
                            if !c.is_empty() && !out.contains(&c) {
                                out.push(c);
                            }
                        }
                        if next.len() < 32 {
                            next.push(cpid);
                        }
                    }
                }
            }
        }
        frontier = next;
    }
}

fn inspect_active_window_for_type() -> Option<&'static str> {
    if lockwatch::is_session_locked() {
        return Some("locked session");
    }
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        return None;
    };
    let root = conn.setup().roots[screen_num].root;
    let active_xid = read_cardinals(&conn, root, "_NET_ACTIVE_WINDOW")
        .first()
        .copied()
        .unwrap_or(0);
    if active_xid == 0 {
        return None;
    }
    let wm_class = read_text_prop(&conn, active_xid, "WM_CLASS");
    let mut title = read_text_prop(&conn, active_xid, "_NET_WM_NAME");
    if title.is_empty() {
        title = read_text_prop(&conn, active_xid, "WM_NAME");
    }
    let spec = ClientIdSpec {
        client: active_xid,
        mask: ClientIdMask::LOCAL_CLIENT_PID,
    };
    let pid = res::query_client_ids(&conn, &[spec])
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| {
            r.ids
                .into_iter()
                .find_map(|id| id.value.first().copied().filter(|&p| p > 1))
        });
    let (exe_name, child_comms) = if let Some(pid) = pid {
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .or_else(|| {
                fs::read_to_string(format!("/proc/{pid}/comm"))
                    .ok()
                    .map(|s| s.trim().to_string())
            });
        let mut comms = Vec::new();
        collect_child_comms(pid, 4, &mut comms);
        (exe, comms)
    } else {
        (None, Vec::new())
    };
    sensitive_type_target_reason(&wm_class, &title, exe_name.as_deref(), &child_comms)
}

#[cfg(test)]
mod type_guard_tests {
    use super::*;

    #[test]
    fn sanitize_type_text_strips_newlines_tabs_and_controls() {
        assert_eq!(sanitize_type_text("hello\r\n\tworld\x1b"), "helloworld");
        assert_eq!(sanitize_type_text("Привіт світ 123"), "Привіт світ 123");
    }

    #[test]
    fn sensitive_type_target_blocks_auth_run_password_managers_and_sudo() {
        for (cls, title) in [
            ("nfua-polkit-agent", "Authenticate"),
            ("polkit-kde-authentication-agent-1", "Auth"),
            ("nfua-cad", "Security"),
            ("nfua-lockscreen", "Lock"),
            ("nfua-run", "Run"),
            ("nfua-accounts", "Accounts"),
            ("KeePassXC", "Passwords"),
            ("Bitwarden", "Vault"),
            ("xfce4-terminal", "sudo apt upgrade"),
        ] {
            assert!(
                sensitive_type_target_reason(cls, title, None, &[]).is_some(),
                "must refuse typing into ({cls}, {title})"
            );
        }
        assert!(sensitive_type_target_reason(
            "nfua-terminal",
            "Terminal",
            Some("nfua-terminal"),
            &["bash".into(), "sudo".into()]
        )
        .is_some());
        assert!(sensitive_type_target_reason(
            "nfua-notepad",
            "draft.txt",
            Some("nfua-notepad"),
            &[]
        )
        .is_none());
    }
}
