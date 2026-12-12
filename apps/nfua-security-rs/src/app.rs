//! Interactive X11 GUI window, event loop, IPC server, and toolkit integration
//! for `nfua-security-rs`.

use crate::checks::{self, Action, Tile, ORDER};
use crate::icons::SecurityIcons;
use crate::launch;
use crate::probes::Probe;
use crate::render::{
    self, FrameLayout, HitTarget, ViewState, WIN_DEFAULT_H, WIN_DEFAULT_W,
};
use crate::safety;
use crate::settings::{self, AppSettings, APP, CFG_APP, DISPLAY_NAME, VERSION};

use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, MenuItem, MenuMark,
};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer, PING, PONG};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme::{self as shell_theme, ThemeCache, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::os::fd::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

static SIG_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_exit_signal(_sig: libc::c_int) {
    let fd = SIG_WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = 1u8;
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

struct SignalGuard {
    pipe: WakePipe,
}

impl SignalGuard {
    fn install() -> Result<Self, String> {
        let pipe = WakePipe::new()?;
        SIG_WAKE_FD.store(pipe.write_fd, Ordering::SeqCst);
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_exit_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
        }
        Ok(Self { pipe })
    }

    fn read_fd(&self) -> RawFd {
        self.pipe.read_fd
    }

    fn was_signaled(&self) -> bool {
        let mut buf = [0u8; 32];
        let n = unsafe { libc::read(self.pipe.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
        n > 0
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        SIG_WAKE_FD.store(-1, Ordering::SeqCst);
    }
}

enum WorkerMsg {
    Tile(u64, Box<Tile>),
    Finished(u64),
}

pub struct GuiOptions {
    pub initial_page: String,
    pub standalone: bool,
    pub shot_path: Option<PathBuf>,
    pub theme_override: Option<String>,
}

fn set_window_icon(conn: &RustConnection, win: Window, loader: &mut IconLoader) {
    let Ok(Ok(atom_rep)) = conn
        .intern_atom(false, b"_NET_WM_ICON")
        .map(|c| c.reply())
    else {
        return;
    };
    let mut data: Vec<u32> = Vec::new();
    for sz in [16u32, 32, 48] {
        if let Some(pix) = loader.load("nfua-security", sz) {
            data.push(pix.w);
            data.push(pix.h);
            for ch in pix.rgba.as_chunks::<4>().0 {
                let argb = ((ch[3] as u32) << 24)
                    | ((ch[0] as u32) << 16)
                    | ((ch[1] as u32) << 8)
                    | (ch[2] as u32);
                data.push(argb);
            }
        }
    }
    if !data.is_empty() {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atom_rep.atom,
            AtomEnum::CARDINAL,
            &data,
        );
    }
}

struct SecurityApp {
    page: String,
    tiles: HashMap<String, Tile>,
    gen: u64,
    checking: bool,
    checked_at: Option<f64>,
    opened_at: Option<Instant>,
    painted: bool,
    gate_text: String,
    last_message: String,
    last_message_area: Option<String>,
    dismissed_expanded: bool,
    scroll_y: i32,
    hovered: Option<HitTarget>,
    dragging_scroll: Option<i32>, // grab_offset inside VScrollbar thumb
    pointer: Option<(i32, i32)>,  // last pointer position inside the window
    app_settings: AppSettings,
    theme_override: Option<String>,
    theme_cache: ThemeCache,
    probe: Probe,
    layout: FrameLayout,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    worker_wake: WakePipe,
}

impl SecurityApp {
    fn new(opts: &GuiOptions) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let worker_wake = WakePipe::new()?;
        let page = if opts.initial_page.is_empty()
            || (!checks::is_valid_area(&opts.initial_page) && opts.initial_page != "home")
        {
            "home".to_string()
        } else {
            opts.initial_page.clone()
        };
        Ok(Self {
            page,
            tiles: HashMap::new(),
            gen: 0,
            checking: false,
            checked_at: None,
            opened_at: None,
            painted: false,
            gate_text: safety::gate().unwrap_or_default(),
            last_message: String::new(),
            last_message_area: None,
            dismissed_expanded: false,
            scroll_y: 0,
            hovered: None,
            dragging_scroll: None,
            pointer: None,
            app_settings: settings::load(),
            theme_override: opts.theme_override.clone(),
            theme_cache: ThemeCache::new(),
            probe: Probe::new(),
            layout: FrameLayout::default(),
            tx,
            rx,
            worker_wake,
        })
    }

    fn effective_theme_setting(&self) -> &str {
        self.theme_override
            .as_deref()
            .unwrap_or(&self.app_settings.theme)
    }

    fn is_light(&self) -> bool {
        match self.effective_theme_setting() {
            "light" => true,
            "dark" => false,
            _ => self.theme_cache.snapshot().apps_mode == ThemeMode::Light,
        }
    }

    fn accent_hex(&self) -> &str {
        &self.theme_cache.snapshot().accent
    }

    fn nav_ids() -> Vec<&'static str> {
        let mut v = Vec::with_capacity(1 + ORDER.len());
        v.push("home");
        v.extend_from_slice(ORDER);
        v
    }

    fn go(&mut self, page: &str) {
        let target = if page == "home" || checks::is_valid_area(page) {
            page.to_string()
        } else {
            "home".to_string()
        };
        if self.page != target {
            self.page = target;
            self.scroll_y = 0;
            self.hovered = None;
        }
    }

    fn refresh(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        let gen = self.gen;
        self.checking = true;
        self.opened_at = None;
        self.probe = Probe::new();
        self.app_settings = settings::load();

        let dis = self.app_settings.dismissed.clone();
        let tx = self.tx.clone();
        let wake_fd = self.worker_wake.write_fd;
        let probe_clone = self.probe.clone();

        std::thread::spawn(move || {
            let wake = || {
                let b = 1u8;
                unsafe {
                    libc::write(wake_fd, (&b as *const u8).cast(), 1);
                }
            };
            let _ = checks::run_all(None, &probe_clone, |tile| {
                let mut t = tile.clone();
                t.dismissed = checks::is_dismissed(&t, &dis);
                let _ = tx.send(WorkerMsg::Tile(gen, Box::new(t)));
                wake();
            });
            let _ = tx.send(WorkerMsg::Finished(gen));
            wake();
        });
    }

    fn drain_worker(&mut self) -> bool {
        self.worker_wake.drain();
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Tile(g, mut tile) if g == self.gen => {
                    tile.dismissed = checks::is_dismissed(&tile, &self.app_settings.dismissed);
                    self.tiles.insert(tile.id.clone(), *tile);
                    changed = true;
                }
                WorkerMsg::Finished(g) if g == self.gen => {
                    self.checking = false;
                    self.checked_at = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_secs_f64());
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    fn say(&mut self, area: Option<&str>, text: String) {
        self.last_message = text;
        self.last_message_area = area.map(String::from);
    }

    fn open_fix(&mut self, area: &str) {
        let act = self.tiles.get(area).and_then(|t| t.fix.clone());
        if let Some(a) = act {
            self.open_action(&a, Some(area));
        }
    }

    fn open_action(&mut self, act: &Action, area: Option<&str>) {
        let area_name: Option<String> = area.map(String::from).or_else(|| {
            if self.page == "home" {
                None
            } else {
                Some(self.page.clone())
            }
        });
        let (ok, text) = launch::open_action(act, &self.probe);
        if ok {
            self.opened_at = Some(Instant::now());
            let clean = act.label.replace("Open ", "");
            let msg = if i18n::current_locale() == "en" {
                format!("Opened {clean}. Security checks again when you come back.")
            } else {
                let clean_tr = render::tr_display(&clean);
                format!("{}: {clean_tr}.", i18n::tr("Opened"))
            };
            self.say(area_name.as_deref(), msg);
        } else {
            let text_tr = render::tr_display(&text);
            let extra = if !self.gate_text.is_empty() {
                launch::argv_of(act, &self.probe)
                    .map(|argv| {
                        let cmd = launch::display_argv(
                            &argv,
                            self.probe.env.get("HOME").map(String::as_str),
                        );
                        if i18n::current_locale() == "en" {
                            format!("\nWould open: {cmd}")
                        } else {
                            format!("\n{}: {cmd}", i18n::tr("Open"))
                        }
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            self.say(area_name.as_deref(), format!("{text_tr}{extra}"));
        }
    }

    fn dismiss(&mut self, area: &str, on: bool) {
        if let Some(why) = safety::gate() {
            self.say(Some(area), why);
            return;
        }
        let mut dis: BTreeMap<String, String> = settings::load().dismissed;
        if on {
            if let Some(t) = self.tiles.get(area) {
                dis.insert(area.to_string(), checks::fingerprint(t));
            }
        } else {
            dis.remove(area);
        }
        if settings::save_dismissed(&dis).is_ok() {
            self.apply_dismissed_from_disk();
        }
    }

    fn apply_dismissed_from_disk(&mut self) {
        self.app_settings = settings::load();
        for tile in self.tiles.values_mut() {
            tile.dismissed = checks::is_dismissed(tile, &self.app_settings.dismissed);
        }
    }

    fn status_json(&self) -> Map<String, Value> {
        let mut tiles_map = Map::new();
        for (a, t) in &self.tiles {
            let st = if t.dismissed {
                "dismissed"
            } else {
                t.state.as_str()
            };
            tiles_map.insert(a.clone(), json!(st));
        }
        let mut m = Map::new();
        m.insert("running".into(), json!(true));
        m.insert("pid".into(), json!(std::process::id()));
        m.insert("visible".into(), json!(true));
        m.insert("page".into(), json!(self.page));
        m.insert("painted".into(), json!(self.painted));
        m.insert("checking".into(), json!(self.checking));
        m.insert("checked_at".into(), json!(self.checked_at));
        m.insert("gate".into(), json!(self.gate_text));
        m.insert("message".into(), json!(self.last_message));
        m.insert("tiles".into(), Value::Object(tiles_map));
        if !self.checking && self.tiles.len() == ORDER.len() {
            let ordered: Vec<Tile> = ORDER
                .iter()
                .filter_map(|a| self.tiles.get(*a).cloned())
                .collect();
            m.insert("summary".into(), json!(checks::summary(&ordered).state));
        }
        for (k, v) in settings::status_theme_fields(self.effective_theme_setting()) {
            m.insert(k, v);
        }
        m.insert("settings".into(), Value::Object(settings::effective_map()));
        m
    }

    fn handle_ipc(&mut self, line: &str, peer_pid: u32, quit_flag: &mut bool, raise_flag: &mut bool) -> (String, bool) {
        if line == PING {
            return (PONG.to_string(), false);
        }
        if line == "QUIT" {
            *quit_flag = true;
            return ("OK".to_string(), false);
        }
        if line == "REFRESH" {
            self.refresh();
            return ("OK".to_string(), true);
        }
        if let Some(rest) = line.strip_prefix("SHOW") {
            let pg = rest.strip_prefix('\t').unwrap_or("").trim();
            if !pg.is_empty() {
                self.go(pg);
            }
            *raise_flag = true;
            return ("OK".to_string(), true);
        }
        if line == "STATUS" {
            let obj = self.status_json();
            return (
                serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into()),
                false,
            );
        }
        if let Some(rest) = line.strip_prefix("GET ") {
            let key = rest.trim();
            let eff = settings::effective_map();
            return match eff.get(key) {
                Some(v) => (
                    format!("OK {}", serde_json::to_string(v).unwrap_or_else(|_| "null".into())),
                    false,
                ),
                None => (
                    format!("ERR unknown key {key:?} (known: dismissed, theme)"),
                    false,
                ),
            };
        }
        if line.starts_with("SET ") || line.starts_with("SETMANY ") || line.starts_with("DO ") {
            if let Some(why) = safety::gate_pid(peer_pid) {
                return (format!("ERR {why}"), false);
            }
            if let Some(why) = safety::gate() {
                return (format!("ERR {why}"), false);
            }
            if let Some(rest) = line.strip_prefix("SET ") {
                let Some((key, json_text)) = rest.split_once(' ') else {
                    return ("ERR usage: SET key <json>".into(), false);
                };
                let Ok(raw) = serde_json::from_str::<Value>(json_text) else {
                    return ("ERR usage: SET key <json>".into(), false);
                };
                let val = if key == "dismissed" {
                    let probe = Probe::new();
                    match settings::resolve_dismissed_value(&raw, |area| {
                        let t = self
                            .tiles
                            .get(area)
                            .cloned()
                            .unwrap_or_else(|| checks::run_one(area, &probe));
                        matches!(
                            t.state.as_str(),
                            checks::WARN | checks::OFF | checks::UNKNOWN
                        )
                        .then(|| checks::fingerprint(&t))
                    }) {
                        Ok(v) => v,
                        Err(e) => return (format!("ERR dismissed: {}", e.replace('\n', " ")), false),
                    }
                } else {
                    raw
                };
                let mut ch = Map::new();
                ch.insert(key.to_string(), val);
                match settings::save_changes(&ch) {
                    Ok(saved) => {
                        self.app_settings = settings::load();
                        if key == "theme" {
                            self.theme_override = None;
                        } else {
                            self.apply_dismissed_from_disk();
                        }
                        let v = saved.get(key).cloned().unwrap_or(Value::Null);
                        return (
                            format!(
                                "OK {}",
                                serde_json::to_string(&v).unwrap_or_else(|_| "null".into())
                            ),
                            true,
                        );
                    }
                    Err(e) => return (format!("ERR {}", e.replace('\n', " ")), false),
                }
            }
            if let Some(rest) = line.strip_prefix("SETMANY ") {
                let Ok(Value::Object(mut raw_map)) = serde_json::from_str::<Value>(rest) else {
                    return ("ERR usage: SETMANY <json object>".into(), false);
                };
                if raw_map.is_empty() {
                    return ("ERR usage: SETMANY <json object>".into(), false);
                }
                if let Some(raw_dis) = raw_map.get("dismissed").cloned() {
                    let probe = Probe::new();
                    match settings::resolve_dismissed_value(&raw_dis, |area| {
                        let t = self
                            .tiles
                            .get(area)
                            .cloned()
                            .unwrap_or_else(|| checks::run_one(area, &probe));
                        matches!(
                            t.state.as_str(),
                            checks::WARN | checks::OFF | checks::UNKNOWN
                        )
                        .then(|| checks::fingerprint(&t))
                    }) {
                        Ok(v) => {
                            raw_map.insert("dismissed".into(), v);
                        }
                        Err(e) => return (format!("ERR dismissed: {}", e.replace('\n', " ")), false),
                    }
                }
                match settings::save_changes(&raw_map) {
                    Ok(saved) => {
                        self.app_settings = settings::load();
                        if raw_map.contains_key("theme") {
                            self.theme_override = None;
                        }
                        self.apply_dismissed_from_disk();
                        return (
                            format!(
                                "OK {}",
                                serde_json::to_string(&Value::Object(saved))
                                    .unwrap_or_else(|_| "{}".into())
                            ),
                            true,
                        );
                    }
                    Err(e) => return (format!("ERR {}", e.replace('\n', " ")), false),
                }
            }
            return ("ERR unknown command".into(), false);
        }
        ("ERR unknown command".into(), false)
    }

    fn render_into(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut SecurityIcons,
        scale: f32,
    ) {
        let light = self.is_light();
        let accent = self.accent_hex().to_string();
        let state = ViewState {
            page: &self.page,
            tiles: &self.tiles,
            checking: self.checking,
            checked_at: self.checked_at,
            gate_text: &self.gate_text,
            last_message: &self.last_message,
            last_message_area: self.last_message_area.as_deref(),
            dismissed_expanded: self.dismissed_expanded,
            scroll_y: self.scroll_y,
            dragging_scroll: self.dragging_scroll.is_some(),
            hovered: self.hovered.as_ref(),
            light,
            accent_hex: &accent,
            scale,
            probe: &self.probe,
        };
        let fl = render::render_frame(surf, text, icons, &state);
        if self.scroll_y > fl.scroll_max {
            self.scroll_y = fl.scroll_max;
            let state2 = ViewState {
                scroll_y: self.scroll_y,
                ..state
            };
            self.layout = render::render_frame(surf, text, icons, &state2);
        } else {
            self.layout = fl;
        }
    }
}

/// poll(2) timeout for the idle loop: block until X11 / IPC / worker / inotify wakes us
/// (0 % idle CPU). Only while an IPC client is connected but silent (so the shared line
/// server can drop it after its idle timeout), or when inotify is unavailable and the
/// shell theme files must be stat-polled, do we wake on a timer.
fn idle_poll_timeout_ms(ipc_clients: usize, theme_watched: bool) -> libc::c_int {
    if ipc_clients > 0 {
        250
    } else if !theme_watched {
        1000
    } else {
        -1
    }
}

pub fn run_gui(opts: GuiOptions) -> i32 {
    let _ = i18n::reload_active_locale();
    // 1. Single-instance lock & IPC socket (unless --standalone or --shot)
    let use_ipc = !opts.standalone && opts.shot_path.is_none();
    let sock_path = ipc::socket_path(APP, false);
    let _lock = if use_ipc {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let msg = if opts.initial_page.is_empty() {
                    "SHOW".to_string()
                } else {
                    format!("SHOW\t{}", opts.initial_page)
                };
                return if ipc::hand_over(
                    &sock_path,
                    &msg,
                    std::time::Duration::from_secs(8),
                    std::time::Duration::from_secs(3),
                )
                .is_some()
                {
                    0
                } else {
                    1
                };
            }
            Err(e) => {
                eprintln!("{APP}: lock error: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let mut server = if use_ipc {
        match LineServer::bind(&sock_path) {
            Ok(Some(s)) => Some(s),
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("{APP}: socket error: {e}");
                return 1;
            }
        }
    } else {
        None
    };

    let sig_guard = match SignalGuard::install() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{APP}: signal setup failed: {e}");
            return 1;
        }
    };

    // 2. Connect to X11 + detect HiDPI scale
    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: cannot open X11 display: {e}");
            return 1;
        }
    };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP}: cannot initialize FreeType text engine");
            return 1;
        }
    };
    let mut sec_icons = SecurityIcons::new();
    let mut icon_loader = IconLoader::new();
    let pkeys = PhysicalKeys::from_connection(&conn);

    // 3. Geometry restore via window_geom (zero drift, zero flash!)
    let geom_store = WindowGeomStore::for_app(CFG_APP).ok();
    let def_w = ((WIN_DEFAULT_W as f32) * scale).round() as u32;
    let def_h = ((WIN_DEFAULT_H as f32) * scale).round() as u32;
    let min_w = ((560.0) * scale).round() as u32;
    let min_h = ((420.0) * scale).round() as u32;

    let screen = &conn.setup().roots[screen_num];
    let default_x = ((i32::from(screen.width_in_pixels) - def_w as i32) / 2).max(0);
    let default_y = ((i32::from(screen.height_in_pixels) - def_h as i32) / 2).max(0);

    let saved = if opts.shot_path.is_some() {
        None
    } else {
        geom_store.as_ref().and_then(|s| s.load("main", scale))
    };
    let g = saved.unwrap_or_else(|| SavedGeom::new(default_x, default_y, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h,
    );

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let zfw = match window_geom::create_zero_flicker_window(
        &conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, mask,
    ) {
        Ok(z) => z,
        Err(e) => {
            eprintln!("{APP}: cannot create window: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, zfw.window, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, zfw.window, APP, DISPLAY_NAME);
    set_window_icon(&conn, zfw.window, &mut icon_loader);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);

    let mut cursors = CursorManager::new(&conn, screen_num, scale);

    let mut app = match SecurityApp::new(&opts) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP}: init failed: {e}");
            return 1;
        }
    };

    // Paint initial frame BEFORE mapping window (zero uncomposited flash!)
    app.render_into(&mut surf, &mut text, &mut sec_icons, scale);
    let _ = conn.map_window(zfw.window);
    let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
    let _ = conn.flush();
    app.painted = true;

    // Kick off concurrent read-only checks immediately
    app.refresh();

    let locale_path = i18n::locale_file();
    let mut last_locale = i18n::active_locale();
    // Shell theme / font smoothing / locale changes wake the loop through inotify, so the idle
    // loop can block indefinitely instead of stat-polling every 250 ms.
    let mut theme_watch = FileWatcher::new(&[
        shell_theme::theme_file(),
        shell_theme::fonts_file(),
        locale_path.clone(),
    ])
    .ok();

    let mut quit = false;
    let mut dirty = false;
    let mut stashed_event: Option<Event> = None;
    let mut win_w = ww;
    let mut win_h = wh;

    while !quit {
        // Check signal pipe
        if sig_guard.was_signaled() {
            break;
        }

        // Drain background worker tiles
        if app.drain_worker() {
            dirty = true;
        }

        // If --shot was requested and all checks finished, paint & save PNG then exit!
        if let Some(ref shot_path) = opts.shot_path {
            if !app.checking && app.tiles.len() == ORDER.len() {
                app.render_into(&mut surf, &mut text, &mut sec_icons, scale);
                let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                let _ = conn.sync();
                if let Err(e) = surf.save_png(shot_path) {
                    eprintln!("{APP}: failed to save screenshot: {e}");
                    cursors.release(&conn);
                    surf.release(&conn);
                    return 1;
                }
                break;
            }
        }

        // Poll IPC socket if active
        if let Some(ref mut srv) = server {
            let mut raise_win = false;
            srv.poll_once(|line, pid| {
                let (reply, needs_repaint) = app.handle_ipc(line, pid, &mut quit, &mut raise_win);
                if needs_repaint {
                    dirty = true;
                }
                Some(reply)
            });
            if raise_win {
                window_geom::raise_and_activate(&conn, zfw.root, zfw.window);
                dirty = true;
            }
        }
        if quit {
            break;
        }

        // Check live shell theme / font smoothing / locale changes
        let locale_event = if let Some(ref mut w) = theme_watch {
            w.drain_changes().contains(&locale_path)
        } else {
            true
        };
        if locale_event {
            let new_loc = i18n::reload_active_locale();
            if new_loc != last_locale {
                last_locale = new_loc;
                window_geom::set_window_title(&conn, zfw.window, i18n::tr(DISPLAY_NAME));
                dirty = true;
            }
        }
        if app.theme_cache.refresh() {
            text.reload_smoothing();
            dirty = true;
        }

        // Drain all queued X11 events (coalescing MotionNotify to eliminate flicker!)
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let next = match stashed_event.take() {
                Some(ev) => Ok(Some(ev)),
                None => conn.poll_for_event(),
            };
            let ev = match next {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // The X server is gone (session ending): leave instead of spinning.
                    eprintln!("{APP}: X11 connection lost: {e}");
                    quit = true;
                    break;
                }
            };
            match ev {
                Event::Expose(e) if e.window == zfw.window && e.count == 0 => {
                    dirty = true;
                }
                Event::ConfigureNotify(e) if e.window == zfw.window => {
                    let nw = u32::from(e.width).max(1);
                    let nh = u32::from(e.height).max(1);
                    if nw != win_w || nh != win_h {
                        win_w = nw;
                        win_h = nh;
                        surf.ensure_size(&conn, win_w, win_h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == zfw.window => {
                    if cm.type_ == zfw.wm_protocols
                        && cm.data.as_data32()[0] == zfw.wm_delete_window
                    {
                        quit = true;
                    }
                }
                Event::FocusIn(e) if e.event == zfw.window => {
                    if let Some(opened) = app.opened_at {
                        if opened.elapsed().as_secs_f64() > 1.0 && !app.checking {
                            app.refresh();
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(e) if e.event == zfw.window => {
                    app.pointer = None;
                    if app.hovered.is_some() && app.dragging_scroll.is_none() {
                        app.hovered = None;
                        cursors.set(&conn, zfw.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == zfw.window => {
                    last_motion = Some((i32::from(m.event_x), i32::from(m.event_y)));
                    app.pointer = last_motion;
                }
                Event::ButtonRelease(br) if br.event == zfw.window && br.detail == 1 => {
                    if app.dragging_scroll.take().is_some() {
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == zfw.window => {
                    let px = i32::from(bp.event_x);
                    let py = i32::from(bp.event_y);
                    app.pointer = Some((px, py));

                    // Mouse wheel: every event scrolls a small natural step (never coalesced)
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let step = (24.0 * scale).round() as i32;
                        let next = (app.scroll_y - dir * step).clamp(0, app.layout.scroll_max);
                        if next != app.scroll_y {
                            app.scroll_y = next;
                            dirty = true;
                        }
                        continue;
                    }

                    // Right-click context menu
                    if bp.detail == 3 {
                        let hit_clone = app.layout.hit_test(px, py).map(|h| h.target.clone());
                        let mut items = Vec::new();
                        if let Some(
                            HitTarget::TileBody(ref area)
                            | HitTarget::TileFixBtn(ref area)
                            | HitTarget::TileDismissBtn(ref area),
                        ) = hit_clone
                        {
                            let open_lbl = if i18n::current_locale() == "en" {
                                format!("Open {}", checks::title_of(area))
                            } else {
                                format!(
                                    "{} {}",
                                    i18n::tr("Open"),
                                    i18n::tr(checks::title_of(area))
                                )
                            };
                            items.push(MenuItem::action(
                                format!("open:{area}"),
                                open_lbl,
                            ));
                            if let Some(t) = app.tiles.get(area) {
                                if let Some(ref fix) = t.fix {
                                    items.push(MenuItem::action(
                                        format!("fix:{area}"),
                                        render::tr_display(&fix.label).into_owned(),
                                    ));
                                }
                                if matches!(
                                    t.state.as_str(),
                                    checks::WARN | checks::OFF | checks::UNKNOWN
                                ) {
                                    items.push(MenuItem::action(
                                        format!("dismiss:{area}"),
                                        if t.dismissed {
                                            i18n::tr("Restore")
                                        } else {
                                            i18n::tr("Dismiss")
                                        },
                                    ));
                                }
                            }
                            items.push(MenuItem::Separator);
                        }
                        items.push(
                            MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
                        );
                        items.push(MenuItem::action("about", i18n::tr("About NFUA Security")));

                        let light = app.is_light();
                        let mut repaint_cb = || {
                            let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                            let _ = conn.flush();
                        };
                        if let Some(picked) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut icon_loader,
                            &items,
                            i32::from(bp.root_x),
                            i32::from(bp.root_y),
                            scale,
                            None,
                            Some(light),
                            Some(&mut repaint_cb),
                        ) {
                            if picked == "refresh" {
                                app.refresh();
                                dirty = true;
                            } else if picked == "about" {
                                show_about(&conn, screen_num, zfw.window, &mut text, scale, light, &mut repaint_cb);
                                dirty = true;
                            } else if let Some(a) = picked.strip_prefix("open:") {
                                app.go(a);
                                dirty = true;
                            } else if let Some(a) = picked.strip_prefix("fix:") {
                                app.open_fix(a);
                                dirty = true;
                            } else if let Some(a) = picked.strip_prefix("dismiss:") {
                                let cur = app.tiles.get(a).map(|t| t.dismissed).unwrap_or(false);
                                app.dismiss(a, !cur);
                                dirty = true;
                            }
                        }
                        continue;
                    }

                    // Left click
                    if bp.detail == 1 {
                        let hit = app
                            .layout
                            .hit_test(px, py)
                            .filter(|h| h.enabled)
                            .map(|h| h.target.clone());
                        if let Some(target) = hit {
                            match target {
                                HitTarget::NavItem(idx) => {
                                    let ids = SecurityApp::nav_ids();
                                    if let Some(&pid) = ids.get(idx) {
                                        app.go(pid);
                                        dirty = true;
                                    }
                                }
                                HitTarget::RefreshBtn => {
                                    if !app.checking {
                                        app.refresh();
                                        dirty = true;
                                    }
                                }
                                HitTarget::ThemeBtn => {
                                    let anchor = app.layout.theme_btn_rect.unwrap_or_default();
                                    let (rx, ry) = match conn
                                        .translate_coordinates(
                                            zfw.window,
                                            zfw.root,
                                            anchor.x as i16,
                                            (anchor.y + anchor.h) as i16,
                                        )
                                        .ok()
                                        .and_then(|c| c.reply().ok())
                                    {
                                        Some(rep) => (i32::from(rep.dst_x), i32::from(rep.dst_y)),
                                        None => (i32::from(bp.root_x), i32::from(bp.root_y)),
                                    };
                                    let cur_setting = app.effective_theme_setting().to_string();
                                    let mark = |k: &str| {
                                        if cur_setting == k {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        }
                                    };
                                    let items = vec![
                                        MenuItem::action(
                                            "follow",
                                            i18n::tr("Follow the Apps Setting"),
                                        )
                                        .with_mark(mark("follow")),
                                        MenuItem::action("light", i18n::tr("Light"))
                                            .with_mark(mark("light")),
                                        MenuItem::action("dark", i18n::tr("Dark"))
                                            .with_mark(mark("dark")),
                                    ];
                                    let light = app.is_light();
                                    let mut repaint_cb = || {
                                        let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                                        let _ = conn.flush();
                                    };
                                    if let Some(choice) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        &mut text,
                                        &mut icon_loader,
                                        &items,
                                        rx,
                                        ry,
                                        scale,
                                        None,
                                        Some(light),
                                        Some(&mut repaint_cb),
                                    ) {
                                        if let Some(why) = safety::gate() {
                                            let why_tr = render::tr_display(&why);
                                            dialogs::show_confirm_dialog(
                                                &conn,
                                                screen_num,
                                                zfw.window,
                                                &mut text,
                                                scale,
                                                light,
                                                &ConfirmOpts {
                                                    title: i18n::tr(DISPLAY_NAME),
                                                    heading: i18n::tr("Read-only session"),
                                                    body: &why_tr,
                                                    confirm_label: i18n::tr("OK"),
                                                    cancel_label: i18n::tr("Close"),
                                                    danger: false,
                                                },
                                                &mut repaint_cb,
                                            );
                                        } else if settings::save_theme(&choice).is_ok() {
                                            app.app_settings = settings::load();
                                            app.theme_override = None;
                                        }
                                        dirty = true;
                                    }
                                }
                                HitTarget::AboutBtn => {
                                    let light = app.is_light();
                                    let mut repaint_cb = || {
                                        let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                                        let _ = conn.flush();
                                    };
                                    show_about(
                                        &conn,
                                        screen_num,
                                        zfw.window,
                                        &mut text,
                                        scale,
                                        light,
                                        &mut repaint_cb,
                                    );
                                    dirty = true;
                                }
                                HitTarget::TileBody(area) => {
                                    app.go(&area);
                                    dirty = true;
                                }
                                HitTarget::TileFixBtn(area) | HitTarget::AreaFixBtn(area) => {
                                    app.open_fix(&area);
                                    dirty = true;
                                }
                                HitTarget::TileDismissBtn(area)
                                | HitTarget::AreaDismissBtn(area) => {
                                    let cur =
                                        app.tiles.get(&area).map(|t| t.dismissed).unwrap_or(false);
                                    app.dismiss(&area, !cur);
                                    dirty = true;
                                }
                                HitTarget::DismissedToggle => {
                                    app.dismissed_expanded = !app.dismissed_expanded;
                                    dirty = true;
                                }
                                HitTarget::AreaMoreLink(area, idx) => {
                                    let act = app
                                        .tiles
                                        .get(&area)
                                        .and_then(|t| t.more.get(idx))
                                        .cloned();
                                    if let Some(a) = act {
                                        app.open_action(&a, Some(&area));
                                        dirty = true;
                                    }
                                }
                                HitTarget::ScrollThumb | HitTarget::ScrollTrack => {
                                    if let Some(sb) = app.layout.vscroll {
                                        if let Some((grab_off, jumped)) = sb.on_press(px, py) {
                                            if let Some(ns) = jumped {
                                                app.scroll_y = ns;
                                            }
                                            app.dragging_scroll = Some(grab_off);
                                            dirty = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == zfw.window => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    match ks {
                        XK_F5 => {
                            if !app.checking {
                                app.refresh();
                                dirty = true;
                            }
                        }
                        XK_ESCAPE => {
                            if app.page != "home" {
                                app.go("home");
                                dirty = true;
                            }
                        }
                        XK_UP => {
                            let ids = SecurityApp::nav_ids();
                            if let Some(pos) = ids.iter().position(|&p| p == app.page) {
                                if pos > 0 {
                                    app.go(ids[pos - 1]);
                                    dirty = true;
                                }
                            }
                        }
                        XK_DOWN => {
                            let ids = SecurityApp::nav_ids();
                            if let Some(pos) = ids.iter().position(|&p| p == app.page) {
                                if pos + 1 < ids.len() {
                                    app.go(ids[pos + 1]);
                                    dirty = true;
                                }
                            }
                        }
                        XK_PAGE_UP => {
                            let step = (app.layout.viewport_h * 3 / 4).max(100);
                            app.scroll_y = (app.scroll_y - step).max(0);
                            dirty = true;
                        }
                        XK_PAGE_DOWN => {
                            let step = (app.layout.viewport_h * 3 / 4).max(100);
                            app.scroll_y = (app.scroll_y + step).min(app.layout.scroll_max);
                            dirty = true;
                        }
                        XK_HOME => {
                            if app.scroll_y != 0 {
                                app.scroll_y = 0;
                                dirty = true;
                            }
                        }
                        XK_END => {
                            if app.scroll_y != app.layout.scroll_max {
                                app.scroll_y = app.layout.scroll_max;
                                dirty = true;
                            }
                        }
                        XK_RETURN if app.page != "home" => {
                            let p = app.page.clone();
                            app.open_fix(&p);
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            if let Some(grab_off) = app.dragging_scroll {
                if let Some(sb) = app.layout.vscroll {
                    let next = sb.drag_scroll(my, grab_off);
                    if next != app.scroll_y {
                        app.scroll_y = next;
                        dirty = true;
                    }
                }
            } else {
                let hit = app.layout.hit_test(mx, my);
                let new_hov = hit.map(|h| h.target.clone());
                let pointer_cursor = hit.map(|h| {
                    h.enabled && !matches!(h.target, HitTarget::ScrollTrack | HitTarget::ScrollThumb)
                }).unwrap_or(false);
                cursors.set(
                    &conn,
                    zfw.window,
                    if pointer_cursor {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                );
                if new_hov != app.hovered {
                    app.hovered = new_hov;
                    dirty = true;
                }
            }
        }

        if quit {
            break;
        }

        if dirty {
            app.render_into(&mut surf, &mut text, &mut sec_icons, scale);
            // Scrolling or a layout change moves content under a still pointer:
            // re-derive the hover from the new layout so no stale highlight remains.
            if app.dragging_scroll.is_none() {
                let fresh = app.layout.hover_at(app.pointer);
                if fresh != app.hovered {
                    app.hovered = fresh;
                    let pointer_cursor = app
                        .pointer
                        .and_then(|(x, y)| app.layout.hit_test(x, y))
                        .map(|h| {
                            h.enabled
                                && !matches!(
                                    h.target,
                                    HitTarget::ScrollTrack | HitTarget::ScrollThumb
                                )
                        })
                        .unwrap_or(false);
                    cursors.set(
                        &conn,
                        zfw.window,
                        if pointer_cursor {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                    );
                    app.render_into(&mut surf, &mut text, &mut sec_icons, scale);
                }
            }
            let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
            let _ = conn.flush();
            app.painted = true;
            dirty = false;
        }

        // Sleep cleanly on poll(2) across X11 + signals + worker + IPC (0% idle CPU)
        let mut pfds = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: sig_guard.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        pfds.push(libc::pollfd {
            fd: app.worker_wake.read_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        if let Some(ref w) = theme_watch {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Events x11rb already read into its queue (e.g. while presenting) would not
        // wake poll(2): handle them first.
        let _ = conn.flush();
        match conn.poll_for_event() {
            Ok(Some(ev)) => {
                stashed_event = Some(ev);
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("{APP}: X11 connection lost: {e}");
                break;
            }
        }
        let timeout = idle_poll_timeout_ms(
            server.as_ref().map_or(0, |s| s.client_fds().len()),
            theme_watch.is_some(),
        );
        // SAFETY: `pfds` is valid contiguous memory of `pfds.len()` `pollfd` structs.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
        }
        if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            eprintln!("{APP}: X11 connection closed");
            break;
        }
    }

    // Save outer window geometry on clean close (if not gated or --shot)
    if opts.shot_path.is_none() && safety::gate().is_none() {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&conn, zfw.root, zfw.window)
            {
                let max = window_geom::is_maximized(&conn, zfw.window);
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, max, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.free_gc(zfw.gc);
    let _ = conn.destroy_window(zfw.window);
    let _ = conn.sync();
    0
}

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    repaint_cb: &mut dyn FnMut(),
) {
    let esc_desc = if i18n::current_locale() == "en" {
        "Return to Home from an area page".to_string()
    } else {
        format!("{} \u{2192} {}", i18n::tr("Go back"), i18n::tr("Home"))
    };
    let b1 = i18n::tr("Read-only checks for firewall, updates, restore points, backup, encryption, Secure Boot, account, and firmware");
    let b2 = i18n::tr("Opens the owning system app for any changes; never modifies the system itself");
    let b3 = i18n::tr("One-click warning dismissal and automatic re-check on return");
    dialogs::show_about_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: i18n::tr(DISPLAY_NAME),
            version: VERSION,
            summary: i18n::tr("Shows whether this PC is protected across key system areas and opens the app that manages each setting."),
            bullets: &[b1, b2, b3],
            shortcuts: &[
                ("F5", i18n::tr("Check all security areas again")),
                ("Esc", &esc_desc),
            ],
            footer: "NFUA OS",
        },
        repaint_cb,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wave-2: the idle loop blocks forever (0 wakeups) unless an IPC client is pending or
    /// the theme files cannot be watched.
    #[test]
    fn test_idle_poll_timeout() {
        assert_eq!(idle_poll_timeout_ms(0, true), -1);
        assert_eq!(idle_poll_timeout_ms(1, true), 250);
        assert_eq!(idle_poll_timeout_ms(0, false), 1000);
        assert_eq!(idle_poll_timeout_ms(3, false), 250);
    }
}
