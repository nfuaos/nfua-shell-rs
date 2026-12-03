//! Live tests against the real `nfua-wm` binary on a private hidden Xvfb (`:252` and up, 3840x2160, 200 %).
//!
//! Every test gets its own server, home, config and runtime folder; the tests take turns on the
//! display. Processes are ended by pid only and die with the test thread; core dumps are off.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::properties::{WmHints, WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::CURRENT_TIME;

#[path = "features/mod.rs"]
mod features;

static TURN: Mutex<()> = Mutex::new(());
const DISPLAYS: std::ops::RangeInclusive<u32> = 252..=259;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        UTF8_STRING, WM_S0, WM_PROTOCOLS, WM_DELETE_WINDOW, WM_TAKE_FOCUS, WM_STATE, WM_CHANGE_STATE,
        _MOTIF_WM_HINTS, _NET_SUPPORTED, _NET_SUPPORTING_WM_CHECK, _NET_WM_NAME, _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING, _NET_ACTIVE_WINDOW, _NET_NUMBER_OF_DESKTOPS, _NET_CURRENT_DESKTOP,
        _NET_WORKAREA, _NET_DESKTOP_GEOMETRY, _NET_SHOWING_DESKTOP, _NET_CLOSE_WINDOW,
        _NET_MOVERESIZE_WINDOW, _NET_WM_MOVERESIZE, _NET_FRAME_EXTENTS, _NET_REQUEST_FRAME_EXTENTS,
        _NET_WM_DESKTOP, _NET_WM_USER_TIME, _NET_WM_STRUT, _NET_WM_STRUT_PARTIAL,
        _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_DESKTOP, _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DIALOG, _NET_WM_WINDOW_TYPE_NORMAL, _NET_WM_WINDOW_TYPE_SPLASH,
        _NET_WM_WINDOW_TYPE_NOTIFICATION, _NET_WM_WINDOW_TYPE_TOOLTIP, _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_DROPDOWN_MENU, _NET_WM_WINDOW_TYPE_DND, _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_STATE, _NET_WM_STATE_FULLSCREEN, _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_MAXIMIZED_VERT, _NET_WM_STATE_HIDDEN, _NET_WM_STATE_ABOVE, _NET_WM_STATE_BELOW,
        _NET_WM_STATE_FOCUSED, _NET_WM_STATE_SKIP_TASKBAR, _NET_WM_STATE_SKIP_PAGER,
        _NFUA_SHELL_POPUP,
    }
}

/// Child process with no core dumps that cannot outlive the test thread.
fn spawn(cmd: &mut Command) -> Child {
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let lim = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
            libc::setrlimit(libc::RLIMIT_CORE, &lim);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    cmd.spawn().expect("spawn")
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<i32> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st.code().unwrap_or(-1));
        }
        sleep(Duration::from_millis(5));
    }
    None
}

fn signal(child: &Child, sig: i32) {
    // SAFETY: our own child, not reaped yet.
    unsafe { libc::kill(child.id() as libc::pid_t, sig) };
}

struct Lab {
    xvfb: Child,
    wms: Vec<Child>,
    display: String,
    dir: PathBuf,
    conn: RustConnection,
    root: Window,
    a: Atoms,
    _turn: MutexGuard<'static, ()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for c in self.wms.iter_mut().chain([&mut self.xvfb]) {
            signal(c, libc::SIGTERM);
            if wait_exit(c, Duration::from_secs(3)).is_none() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    /// Server only, no window manager yet.
    fn bare(tag: &str) -> Self {
        Self::server(tag, &[])
    }

    /// The same with more server options.
    fn server(tag: &str, options: &[&str]) -> Self {
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("nfua-wm-it-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["home", "config/nfua/shell", "cache", "run"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::set_permissions(dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("config/nfua/shell/theme.json"), r##"{"apps":"dark","shell":"dark"}"##).unwrap();
        fs::write(dir.join("config/nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
        let n = DISPLAYS
            .into_iter()
            .find(|n| {
                !Path::new(&format!("/tmp/.X{n}-lock")).exists()
                    && !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
            })
            .expect("a free private display");
        let display = format!(":{n}");
        let xvfb = spawn(
            Command::new("Xvfb")
                .args([&display, "-noreset", "-screen", "0", "3840x2160x24", "-nolisten", "tcp"])
                .args(options)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("XDG_RUNTIME_DIR", dir.join("run"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
        let end = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match x11rb::connect(Some(&display)) {
                Ok((c, _)) => break c,
                Err(e) => assert!(Instant::now() < end, "Xvfb {display}: {e}"),
            }
            sleep(Duration::from_millis(20));
        };
        let root = conn.setup().roots[0].root;
        let a = Atoms::new(&conn).unwrap().reply().unwrap();
        Self { xvfb, wms: Vec::new(), display, dir, conn, root, a, _turn: turn }
    }

    /// Server with a running window manager.
    fn new(tag: &str) -> Self {
        let mut lab = Self::bare(tag);
        lab.start_wm(&[]);
        lab
    }

    /// Server with a running window manager and these settings.
    fn with(tag: &str, config: Value) -> Self {
        let mut lab = Self::bare(tag);
        lab.configure(config);
        lab.start_wm(&[]);
        lab
    }

    /// Settings for the next window manager.
    fn configure(&self, config: Value) {
        fs::create_dir_all(self.dir.join("config/nfua/wm")).unwrap();
        fs::write(self.dir.join("config/nfua/wm/config.json"), config.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nfua-wm"));
        c.args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("DISPLAY", &self.display)
            .env("HOME", self.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env("NFUA_HARNESS", "1")
            .env("NFUA_SCALE_FACTOR", "2")
            .stdin(Stdio::null());
        c
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn status(&self) -> Value {
        let out = self.cli(&["--status"]);
        serde_json::from_slice(&out.stdout).expect("status json")
    }

    /// Start a WM and wait until it answers. Returns its index in `wms`.
    fn start_wm(&mut self, args: &[&str]) -> usize {
        let child = spawn(&mut self.command(args));
        let pid = child.id();
        self.wms.push(child);
        until("the WM to answer", || self.status()["pid"] == pid);
        self.wms.len() - 1
    }

    fn stop_wm(&mut self, i: usize) {
        signal(&self.wms[i], libc::SIGTERM);
        assert_eq!(wait_exit(&mut self.wms[i], Duration::from_secs(5)), Some(0), "clean exit");
    }

    /// Wait until the WM has handled everything sent so far.
    fn settle(&self) {
        self.conn.sync().unwrap();
        // A status round trip only answers after the pending X events are drained.
        for _ in 0..2 {
            self.status();
            self.conn.sync().unwrap();
        }
    }

    // ---- windows ----

    /// Unmapped top-level window.
    fn raw_window(&self, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.conn.generate_id().unwrap();
        let mask = EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS | EventMask::PROPERTY_CHANGE;
        self.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT, win, self.root, x, y, w, h, 0,
                WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(0x00_80_00).event_mask(mask),
            )
            .unwrap();
        win
    }

    fn typed(&self, kind: u32, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.raw_window(x, y, w, h);
        self.conn
            .change_property32(PropMode::REPLACE, win, self.a._NET_WM_WINDOW_TYPE, AtomEnum::ATOM, &[kind])
            .unwrap();
        win
    }

    fn title(&self, win: Window, t: &str) {
        self.conn
            .change_property8(PropMode::REPLACE, win, self.a._NET_WM_NAME, self.a.UTF8_STRING, t.as_bytes())
            .unwrap();
    }

    fn user_position(&self, win: Window, x: i32, y: i32) {
        let mut h = WmSizeHints::new();
        h.position = Some((WmSizeHintsSpecification::UserSpecified, x, y));
        h.set_normal_hints(&self.conn, win).unwrap();
    }

    fn map(&self, win: Window) {
        self.conn.map_window(win).unwrap();
        self.conn.flush().unwrap();
    }

    fn map_managed(&self, win: Window) {
        self.map(win);
        until("the window to be managed", || self.client_list().contains(&win));
        self.settle();
    }

    /// A placed, mapped, titled normal window.
    fn normal(&self, x: i16, y: i16, w: u16, h: u16) -> Window {
        let win = self.raw_window(x, y, w, h);
        self.user_position(win, x.into(), y.into());
        self.title(win, "Test window");
        self.map_managed(win);
        win
    }

    // ---- reading ----

    fn prop32(&self, win: Window, prop: u32) -> Vec<u32> {
        let r = self.conn.get_property(false, win, prop, AtomEnum::ANY, 0, 1024).unwrap().reply().unwrap();
        r.value32().map(Iterator::collect).unwrap_or_default()
    }

    fn client_list(&self) -> Vec<u32> {
        self.prop32(self.root, self.a._NET_CLIENT_LIST)
    }

    fn stacking(&self) -> Vec<u32> {
        self.prop32(self.root, self.a._NET_CLIENT_LIST_STACKING)
    }

    fn active(&self) -> u32 {
        self.prop32(self.root, self.a._NET_ACTIVE_WINDOW).first().copied().unwrap_or(0)
    }

    fn workarea(&self) -> Vec<u32> {
        self.prop32(self.root, self.a._NET_WORKAREA)[..4].to_vec()
    }

    fn states(&self, win: Window) -> Vec<u32> {
        self.prop32(win, self.a._NET_WM_STATE)
    }

    fn extents(&self, win: Window) -> Vec<u32> {
        self.prop32(win, self.a._NET_FRAME_EXTENTS)
    }

    fn parent(&self, win: Window) -> Window {
        self.conn.query_tree(win).unwrap().reply().unwrap().parent
    }

    /// Client area in root coordinates.
    fn inner(&self, win: Window) -> (i32, i32, i32, i32) {
        let g = self.conn.get_geometry(win).unwrap().reply().unwrap();
        let t = self.conn.translate_coordinates(win, self.root, 0, 0).unwrap().reply().unwrap();
        (t.dst_x.into(), t.dst_y.into(), g.width.into(), g.height.into())
    }

    /// Frame (parent) geometry.
    fn outer(&self, win: Window) -> (i32, i32, i32, i32) {
        self.inner(self.parent(win))
    }

    fn viewable(&self, win: Window) -> bool {
        self.conn.get_window_attributes(win).unwrap().reply().unwrap().map_state == MapState::VIEWABLE
    }

    fn pixel(&self, x: i32, y: i32) -> u32 {
        let img = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x as i16, y as i16, 1, 1, !0)
            .unwrap()
            .reply()
            .unwrap();
        u32::from_le_bytes(img.data[..4].try_into().unwrap()) & 0xff_ff_ff
    }

    fn input_focus(&self) -> Window {
        self.conn.get_input_focus().unwrap().reply().unwrap().focus
    }

    /// Real server stacking of root children, bottom to top, reduced to `wins` (or their frames).
    fn real_stack(&self, wins: &[Window]) -> Vec<Window> {
        let kids = self.conn.query_tree(self.root).unwrap().reply().unwrap().children;
        kids.iter()
            .filter_map(|k| wins.iter().copied().find(|&w| w == *k || self.parent(w) == *k))
            .collect()
    }

    // ---- requests ----

    fn message(&self, win: Window, kind: u32, data: [u32; 5]) {
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn.send_event(false, self.root, mask, ClientMessageEvent::new(32, win, kind, data)).unwrap();
        self.settle();
    }

    /// action: 0 remove, 1 add, 2 toggle
    fn change_state(&self, win: Window, action: u32, one: u32, two: u32) {
        self.message(win, self.a._NET_WM_STATE, [action, one, two, 1, 0]);
    }

    fn strut(&self, win: Window, v: [u32; 12]) {
        self.conn
            .change_property32(PropMode::REPLACE, win, self.a._NET_WM_STRUT_PARTIAL, AtomEnum::CARDINAL, &v)
            .unwrap();
    }

    /// 80 px dock along the bottom edge.
    fn dock(&self) -> Window {
        let win = self.typed(self.a._NET_WM_WINDOW_TYPE_DOCK, 0, 2080, 3840, 80);
        self.strut(win, [0, 0, 0, 80, 0, 0, 0, 0, 0, 0, 0, 3839]);
        self.map_managed(win);
        win
    }

    fn pointer(&self, x: i32, y: i32) {
        xtest::fake_input(&self.conn, MOTION_NOTIFY_EVENT, 0, CURRENT_TIME, self.root, x as i16, y as i16, 0)
            .unwrap();
        self.conn.sync().unwrap();
    }

    fn button(&self, b: u8, down: bool) {
        let kind = if down { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT };
        xtest::fake_input(&self.conn, kind, b, CURRENT_TIME, self.root, 0, 0, 0).unwrap();
        self.conn.sync().unwrap();
    }

    fn click(&self, x: i32, y: i32) {
        self.pointer(x, y);
        self.button(1, true);
        self.button(1, false);
        self.settle();
    }

    fn drag(&self, from: (i32, i32), to: (i32, i32)) {
        self.pointer(from.0, from.1);
        self.button(1, true);
        self.settle();
        for i in 1..=8 {
            self.pointer(from.0 + (to.0 - from.0) * i / 8, from.1 + (to.1 - from.1) * i / 8);
        }
        self.settle();
        self.button(1, false);
        self.settle();
    }

    fn events(&self) -> Vec<Event> {
        self.conn.sync().unwrap();
        std::iter::from_fn(|| self.conn.poll_for_event().unwrap()).collect()
    }
}

#[track_caller]
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        sleep(Duration::from_millis(5));
    }
}

// -------------------------------------------------------------------------------------------------
// Ownership, takeover, exit
// -------------------------------------------------------------------------------------------------

#[test]
fn owns_wm_s0_and_publishes_identity() {
    let lab = Lab::new("identity");
    let owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    assert_ne!(owner, x11rb::NONE);
    let check = lab.prop32(lab.root, lab.a._NET_SUPPORTING_WM_CHECK);
    assert_eq!(check, [owner]);
    assert_eq!(lab.prop32(owner, lab.a._NET_SUPPORTING_WM_CHECK), check);
    let name = lab.conn.get_property(false, owner, lab.a._NET_WM_NAME, lab.a.UTF8_STRING, 0, 64);
    assert_eq!(name.unwrap().reply().unwrap().value, b"nfua-wm");
    let supported = lab.prop32(lab.root, lab.a._NET_SUPPORTED);
    for at in [lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STRUT_PARTIAL, lab.a._NET_WM_MOVERESIZE] {
        assert!(supported.contains(&at));
    }
    assert_eq!(lab.prop32(lab.root, lab.a._NET_NUMBER_OF_DESKTOPS), [4]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_DESKTOP_GEOMETRY), [3840, 2160]);
    assert_eq!(lab.workarea(), [0, 0, 3840, 2160]);
    let st = lab.status();
    assert_eq!(st["running"], true);
    assert_eq!(st["scale"], 2.0);
    assert_eq!(st["monitors"], serde_json::json!([[0, 0, 3840, 2160]]));
}

#[test]
fn second_wm_is_refused_and_replace_takes_over() {
    let mut lab = Lab::new("replace");
    let win = lab.normal(400, 300, 800, 600);
    let before = lab.inner(win);

    let mut second = spawn(lab.command(&[]).stderr(Stdio::null()));
    assert_eq!(wait_exit(&mut second, Duration::from_secs(5)), Some(1), "must refuse without --replace");
    assert!(lab.status()["running"] == true);

    let old_owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    lab.start_wm(&["--replace"]);
    assert_eq!(wait_exit(&mut lab.wms[0], Duration::from_secs(5)), Some(0), "old WM exits cleanly");
    let owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    assert!(owner != x11rb::NONE && owner != old_owner);
    until("the window to be adopted", || lab.client_list() == [win]);
    lab.settle();
    assert!(lab.viewable(win));
    assert_ne!(lab.parent(win), lab.root);
    assert_eq!(lab.inner(win), before, "no drift across the takeover");
    assert_eq!(lab.active(), win);
}

#[test]
fn exit_returns_every_window_to_the_root() {
    let mut lab = Lab::new("exit");
    let shown = lab.normal(400, 300, 800, 600);
    let minimized = lab.normal(500, 400, 700, 500);
    let elsewhere = lab.normal(600, 500, 600, 400);
    lab.message(minimized, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    lab.message(elsewhere, lab.a._NET_WM_DESKTOP, [2, 1, 0, 0, 0]);
    assert!(!lab.viewable(minimized) && !lab.viewable(elsewhere));

    lab.stop_wm(0);
    for w in [shown, minimized, elsewhere] {
        assert_eq!(lab.parent(w), lab.root);
        assert!(lab.viewable(w), "window lost on exit");
    }
    // NorthWest gravity: the client takes the frame's outer corner.
    assert_eq!(lab.inner(shown), (400, 300, 800, 600));
    assert_eq!(lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner, x11rb::NONE);
    assert!(lab.client_list().is_empty());
    assert!(lab.prop32(lab.root, lab.a._NET_SUPPORTING_WM_CHECK).is_empty());

    // The next WM picks everything up again, with the remembered states.
    lab.start_wm(&[]);
    until("all windows adopted", || lab.client_list().len() == 3);
    lab.settle();
    assert_eq!(lab.outer(shown), (400, 300, 804, 664));
    assert!(!lab.viewable(minimized) && !lab.viewable(elsewhere) && lab.viewable(shown));
    assert_eq!(lab.prop32(elsewhere, lab.a._NET_WM_DESKTOP), [2]);
}

#[test]
fn killed_wm_loses_no_window() {
    let mut lab = Lab::new("sigkill");
    let shown = lab.normal(400, 300, 800, 600);
    let minimized = lab.normal(500, 400, 700, 500);
    lab.message(minimized, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    signal(&lab.wms[0], libc::SIGKILL);
    assert!(wait_exit(&mut lab.wms[0], Duration::from_secs(5)).is_some());
    for w in [shown, minimized] {
        until("the save-set to rescue the window", || lab.parent(w) == lab.root && lab.viewable(w));
    }
}

#[test]
fn maximized_restore_rect_survives_a_wm_restart() {
    let mut lab = Lab::new("restart-max");
    let win = lab.normal(400, 300, 800, 600);
    let (h, v) = (lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.change_state(win, 1, h, v);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    lab.start_wm(&["--replace"]);
    until("adoption", || lab.client_list() == [win]);
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    lab.change_state(win, 0, h, v);
    assert_eq!(lab.outer(win), (400, 300, 804, 664));
}

// -------------------------------------------------------------------------------------------------
// Framing
// -------------------------------------------------------------------------------------------------

#[test]
fn normal_window_gets_a_frame_and_the_focus() {
    let lab = Lab::new("frame");
    let win = lab.normal(400, 300, 800, 600);
    assert_ne!(lab.parent(win), lab.root, "reparented");
    assert_eq!(lab.outer(win), (400, 300, 804, 664));
    assert_eq!(lab.inner(win), (402, 362, 800, 600));
    assert_eq!(lab.extents(win), [2, 2, 62, 2]);
    assert_eq!(lab.client_list(), [win]);
    assert_eq!(lab.stacking(), [win]);
    assert_eq!(lab.active(), win);
    assert_eq!(lab.input_focus(), win);
    assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 1);
    assert_eq!(lab.prop32(win, lab.a._NET_WM_DESKTOP), [0]);
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_FOCUSED));

    // Real pixels: 2 px border on all sides, black active title, client colour inside.
    for (x, y) in [(400, 300), (401, 600), (1203, 600), (800, 963), (800, 301)] {
        assert_eq!(lab.pixel(x, y), 0x4c4e51, "border at {x},{y}");
    }
    assert_eq!(lab.pixel(900, 304), 0x000000);
    assert_eq!(lab.pixel(800, 700), 0x008000);
    let title_row: Vec<u32> = (404..700).map(|x| lab.pixel(x, 333)).collect();
    assert!(title_row.contains(&0xffffff), "title text is drawn");
    assert!(title_row.iter().all(|p| [0, 0xffffff].contains(p)), "hard pixels only");

    // A second window takes the focus; the first one turns inactive.
    let other = lab.normal(1600, 300, 800, 600);
    assert_eq!(lab.active(), other);
    assert_eq!(lab.client_list(), [win, other]);
    assert_eq!(lab.pixel(400, 300), 0x3a3b3d);
    assert_eq!(lab.pixel(900, 304), 0x2a2a2a);
    assert_eq!(lab.pixel(1600, 300), 0x4c4e51);

    // Closing hands the focus back.
    lab.conn.destroy_window(other).unwrap();
    until("focus to return", || lab.active() == win && lab.input_focus() == win);
    assert_eq!(lab.client_list(), [win]);
}

#[test]
fn types_and_motif_hints_decide_decorations() {
    let lab = Lab::new("types");
    let a = &lab.a;
    for kind in [
        a._NET_WM_WINDOW_TYPE_DESKTOP, a._NET_WM_WINDOW_TYPE_DOCK, a._NET_WM_WINDOW_TYPE_SPLASH,
        a._NET_WM_WINDOW_TYPE_NOTIFICATION, a._NET_WM_WINDOW_TYPE_TOOLTIP, a._NET_WM_WINDOW_TYPE_POPUP_MENU,
        a._NET_WM_WINDOW_TYPE_DROPDOWN_MENU, a._NET_WM_WINDOW_TYPE_DND,
    ] {
        let w = lab.typed(kind, 100, 120, 300, 200);
        lab.user_position(w, 100, 120);
        lab.map_managed(w);
        assert_eq!(lab.extents(w), [0, 0, 0, 0]);
        assert_eq!(lab.inner(w), (100, 120, 300, 200));
        lab.conn.destroy_window(w).unwrap();
        lab.settle();
    }
    for kind in [a._NET_WM_WINDOW_TYPE_NORMAL, a._NET_WM_WINDOW_TYPE_DIALOG, a._NET_WM_WINDOW_TYPE_UTILITY] {
        let w = lab.typed(kind, 100, 100, 300, 200);
        lab.map_managed(w);
        assert_eq!(lab.extents(w), [2, 2, 62, 2]);
        lab.conn.destroy_window(w).unwrap();
        lab.settle();
    }

    // Client-side decorations, switched on and off at runtime without moving the frame corner.
    let csd = lab.raw_window(500, 400, 640, 480);
    lab.user_position(csd, 500, 400);
    let motif = |deco: u32| {
        let m = a._MOTIF_WM_HINTS;
        lab.conn.change_property32(PropMode::REPLACE, csd, m, m, &[2, 0, deco, 0, 0]).unwrap();
        lab.settle();
    };
    motif(0);
    lab.map_managed(csd);
    assert_eq!(lab.extents(csd), [0, 0, 0, 0]);
    assert_eq!(lab.outer(csd), (500, 400, 640, 480));
    motif(1);
    assert_eq!(lab.extents(csd), [2, 2, 62, 2]);
    assert_eq!(lab.outer(csd), (500, 400, 644, 544));
    motif(0);
    assert_eq!(lab.outer(csd), (500, 400, 640, 480));

    // Frame extents of a window that is not mapped yet.
    let w = lab.raw_window(0, 0, 100, 100);
    lab.message(w, a._NET_REQUEST_FRAME_EXTENTS, [0; 5]);
    assert_eq!(lab.extents(w), [2, 2, 62, 2]);
}

#[test]
fn override_redirect_windows_are_left_alone_and_stay_on_top() {
    let lab = Lab::new("override");
    let menu = lab.raw_window(450, 400, 300, 300);
    lab.conn
        .change_window_attributes(menu, &ChangeWindowAttributesAux::new().override_redirect(1))
        .unwrap();
    lab.map(menu);
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(420, 320, 800, 600);
    lab.message(a, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.parent(menu), lab.root);
    assert!(!lab.client_list().contains(&menu));
    assert_eq!(lab.real_stack(&[a, b, menu]), [b, a, menu], "raising must not cover popups");
}

// -------------------------------------------------------------------------------------------------
// Struts, states, geometry
// -------------------------------------------------------------------------------------------------

#[test]
fn dock_strut_shrinks_the_workarea() {
    let lab = Lab::new("strut");
    let win = lab.normal(400, 300, 800, 600);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));

    let dock = lab.dock();
    assert_eq!(lab.workarea(), [0, 0, 3840, 2080]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_WORKAREA).len(), 16, "one area per desktop");
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "maximized window follows");
    assert_eq!(lab.outer(dock), (0, 2080, 3840, 80));
    assert_eq!(lab.active(), win, "a dock does not take the focus");
    assert_eq!(lab.prop32(dock, lab.a._NET_WM_DESKTOP), [0xFFFF_FFFF]);

    // A second dock with only the legacy property, then a changed strut.
    let top = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DOCK, 0, 0, 3840, 50);
    lab.conn
        .change_property32(PropMode::REPLACE, top, lab.a._NET_WM_STRUT, AtomEnum::CARDINAL, &[0, 0, 50, 0])
        .unwrap();
    lab.map_managed(top);
    assert_eq!(lab.workarea(), [0, 50, 3840, 2030]);
    lab.strut(dock, [0, 0, 0, 120, 0, 0, 0, 0, 0, 0, 0, 3839]);
    until("the new strut", || lab.workarea() == [0, 50, 3840, 1990]);

    lab.conn.destroy_window(top).unwrap();
    lab.conn.unmap_window(dock).unwrap();
    until("the full workarea", || lab.workarea() == [0, 0, 3840, 2160]);
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
}

#[test]
fn fullscreen_and_maximize_transitions_restore_exactly() {
    let lab = Lab::new("states");
    let dock = lab.dock();
    let win = lab.normal(400, 300, 800, 600);
    let frame = lab.parent(win);
    let (full, h, v) = (
        lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT,
    );
    let floating = (400, 300, 804, 664);

    lab.change_state(win, 1, h, v);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "exact workarea");
    assert_eq!(lab.extents(win), [0, 0, 62, 0], "no side borders while maximized");
    assert_eq!(lab.inner(win), (0, 62, 3840, 2018));
    assert!(lab.states(win).contains(&h) && lab.states(win).contains(&v));

    lab.change_state(win, 1, full, 0);
    assert_eq!(lab.inner(win), (0, 0, 3840, 2160), "exact monitor, no frame");
    assert_eq!(lab.extents(win), [0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[dock, win]), [dock, win], "fullscreen covers the dock");
    assert_eq!(lab.pixel(10, 2150), 0x008000);
    assert_eq!(lab.parent(win), frame, "no reparent on the way");

    lab.change_state(win, 0, full, 0);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "back to maximized");
    assert_eq!(lab.real_stack(&[dock, win]), [win, dock]);

    lab.change_state(win, 0, h, v);
    assert_eq!(lab.outer(win), floating);
    assert_eq!(lab.extents(win), [2, 2, 62, 2]);

    // Single axes.
    lab.change_state(win, 2, h, 0);
    assert_eq!(lab.outer(win), (0, 300, 3840, 664));
    lab.change_state(win, 2, h, 0);
    lab.change_state(win, 1, v, 0);
    assert_eq!(lab.outer(win), (400, 0, 804, 2080));
    lab.change_state(win, 2, h, v);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080), "toggle of a half-set pair completes it");
    lab.change_state(win, 2, h, v);
    assert_eq!(lab.outer(win), floating);

    // Requests from the client while maximized or fullscreen do not corrupt the restore geometry.
    lab.change_state(win, 1, full, 0);
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(7).y(7).width(50).height(50)).unwrap();
    lab.settle();
    assert_eq!(lab.inner(win), (0, 0, 3840, 2160));
    lab.change_state(win, 0, full, 0);
    assert_eq!(lab.outer(win), floating);

    // Started fullscreen: the state is set before mapping.
    let game = lab.raw_window(0, 0, 1280, 720);
    lab.conn
        .change_property32(PropMode::REPLACE, game, lab.a._NET_WM_STATE, AtomEnum::ATOM, &[full])
        .unwrap();
    lab.map_managed(game);
    assert_eq!(lab.inner(game), (0, 0, 3840, 2160));
    assert_eq!(lab.real_stack(&[dock, win, game]), [win, dock, game]);
    // Another window is used: the fullscreen one gives way to it and to the dock.
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[dock, win, game]), [game, win, dock]);
}

#[test]
fn monitors_are_followed_live() {
    use x11rb::protocol::randr::{ConnectionExt as _, MonitorInfo};
    let lab = Lab::new("monitors");
    lab.dock();
    let outputs = lab.conn.randr_get_screen_resources(lab.root).unwrap().reply().unwrap().outputs;
    let atom = |n: &[u8]| lab.conn.intern_atom(false, n).unwrap().reply().unwrap().atom;
    let (left, right) = (atom(b"LEFT"), atom(b"RIGHT"));
    let split = |name, x, primary, outputs: Vec<u32>| {
        let m = MonitorInfo {
            name, primary, automatic: false, x, y: 0, width: 1920, height: 2160,
            width_in_millimeters: 500, height_in_millimeters: 500, outputs,
        };
        lab.conn.randr_set_monitor(lab.root, m).unwrap().check().unwrap();
    };
    split(left, 0, true, outputs);
    split(right, 1920, false, vec![]);
    until("two monitors", || {
        lab.status()["monitors"] == serde_json::json!([[0, 0, 1920, 2160], [1920, 0, 1920, 2160]])
    });

    let (full, h, v) = (
        lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT,
    );
    let win = lab.normal(2400, 300, 800, 600);
    lab.change_state(win, 1, h, v);
    assert_eq!(lab.outer(win), (1920, 0, 1920, 2080), "only its own monitor, above the dock");
    lab.change_state(win, 1, full, 0);
    assert_eq!(lab.outer(win), (1920, 0, 1920, 2160));
    // Working on the other monitor does not push the fullscreen window under the dock.
    let dock = lab.client_list()[0];
    let other = lab.normal(300, 300, 800, 600);
    assert_eq!(lab.active(), other);
    assert_eq!(lab.real_stack(&[win, dock]), [dock, win]);

    // The second monitor goes away: the fullscreen window moves over to what is left.
    for name in [right, left] {
        lab.conn.randr_delete_monitor(lab.root, name).unwrap().check().unwrap();
    }
    until("one monitor", || lab.status()["monitors"] == serde_json::json!([[0, 0, 3840, 2160]]));
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
}

#[test]
fn unresizable_windows_refuse_maximize() {
    let lab = Lab::new("fixed");
    let win = lab.raw_window(400, 300, 500, 400);
    let mut h = WmSizeHints::new();
    h.position = Some((WmSizeHintsSpecification::UserSpecified, 400, 300));
    h.min_size = Some((500, 400));
    h.max_size = Some((500, 400));
    h.set_normal_hints(&lab.conn, win).unwrap();
    lab.map_managed(win);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(lab.outer(win), (400, 300, 504, 464));
    assert!(!lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
}

#[test]
fn geometry_requests_are_honoured_and_answered() {
    let lab = Lab::new("geometry");
    let win = lab.normal(400, 300, 800, 600);
    lab.events();
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(1000).y(700).width(640).height(480)).unwrap();
    lab.settle();
    assert_eq!(lab.outer(win), (1000, 700, 644, 544));
    let synthetic = |evs: Vec<Event>| {
        evs.into_iter().rev().find_map(|e| match e {
            Event::ConfigureNotify(c) if c.response_type & 0x80 != 0 => Some((c.x, c.y, c.width, c.height)),
            _ => None,
        })
    };
    assert_eq!(synthetic(lab.events()), Some((1002, 762, 640, 480)));
    // Same request again: nothing changes, still answered.
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(1000).y(700)).unwrap();
    lab.settle();
    assert_eq!(synthetic(lab.events()), Some((1002, 762, 640, 480)));

    // _NET_MOVERESIZE_WINDOW: static gravity (10) places the client area itself.
    lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [10 | 0xf00, 500, 500, 700, 500]);
    assert_eq!(lab.inner(win), (500, 500, 700, 500));
    // Only the width.
    lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [0x400, 0, 0, 900, 0]);
    assert_eq!(lab.inner(win), (500, 500, 900, 500));

    // Windows that are not managed yet are configured as asked.
    let raw = lab.raw_window(0, 0, 10, 10);
    lab.conn.configure_window(raw, &ConfigureWindowAux::new().x(33).y(44).width(55).height(66)).unwrap();
    lab.settle();
    assert_eq!(lab.inner(raw), (33, 44, 55, 66));
}

#[test]
fn unplaced_windows_are_centred_cascaded_and_fitted() {
    let lab = Lab::new("placement");
    lab.dock();
    let first = lab.raw_window(0, 0, 1000, 700);
    lab.map_managed(first);
    let (x, y, w, h) = lab.outer(first);
    assert_eq!((x, y), ((3840 - w) / 2, (2080 - h) / 2));
    let second = lab.raw_window(0, 0, 1000, 700);
    lab.map_managed(second);
    assert_eq!(lab.outer(second), (x + 62, y + 62, w, h));
    let huge = lab.raw_window(0, 0, 5000, 4000);
    lab.map_managed(huge);
    assert_eq!(lab.outer(huge), (0, 0, 3840, 2080));
    let dialog = lab.raw_window(0, 0, 400, 200);
    lab.conn
        .change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[first])
        .unwrap();
    lab.map_managed(dialog);
    let d = lab.outer(dialog);
    assert_eq!((d.0 + d.2 / 2, d.1 + d.3 / 2), (x + w / 2, y + h / 2), "dialog centred on its parent");
}

// -------------------------------------------------------------------------------------------------
// Closing and lifecycle
// -------------------------------------------------------------------------------------------------

#[test]
fn close_uses_wm_delete_window_or_disconnects() {
    let lab = Lab::new("close");
    let polite = lab.raw_window(400, 300, 400, 300);
    lab.conn
        .change_property32(PropMode::REPLACE, polite, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[lab.a.WM_DELETE_WINDOW])
        .unwrap();
    lab.map_managed(polite);
    lab.events();
    lab.message(polite, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    let asked = lab.events().into_iter().any(|e| {
        matches!(e, Event::ClientMessage(m) if m.window == polite && m.type_ == lab.a.WM_PROTOCOLS
            && m.data.as_data32()[0] == lab.a.WM_DELETE_WINDOW && m.data.as_data32()[1] != 0)
    });
    assert!(asked, "WM_DELETE_WINDOW with a real timestamp");
    assert!(lab.viewable(polite), "the client decides");
    lab.conn.destroy_window(polite).unwrap();
    until("the window to leave the list", || lab.client_list().is_empty());

    // A client without the protocol, on its own connection so only that one is cut.
    let (other, _) = x11rb::connect(Some(&lab.display)).unwrap();
    let rude = other.generate_id().unwrap();
    other
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT, rude, lab.root, 0, 0, 200, 200, 0,
            WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new(),
        )
        .unwrap();
    other.map_window(rude).unwrap();
    other.flush().unwrap();
    until("the second client", || lab.client_list() == [rude]);
    lab.message(rude, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    until("the rude client to be gone", || lab.client_list().is_empty());
    assert!(other.sync().is_err(), "connection was killed");
}

#[test]
fn withdraw_remap_and_sudden_death_leave_no_trace() {
    let lab = Lab::new("lifecycle");
    let frames = || lab.conn.query_tree(lab.root).unwrap().reply().unwrap().children.len();
    let base = frames();
    let win = lab.normal(400, 300, 800, 600);
    for _ in 0..3 {
        lab.conn.unmap_window(win).unwrap();
        until("withdrawal", || lab.client_list().is_empty());
        lab.settle();
        assert_eq!(lab.parent(win), lab.root);
        assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 0);
        assert!(lab.states(win).is_empty());
        assert_eq!(lab.inner(win), (400, 300, 800, 600));
        lab.map_managed(win);
        assert_eq!(lab.outer(win), (400, 300, 804, 664), "no drift");
    }
    lab.conn.destroy_window(win).unwrap();
    until("cleanup", || lab.client_list().is_empty());

    // Windows destroyed right after mapping, and whole clients vanishing.
    for _ in 0..30 {
        let w = lab.raw_window(0, 0, 100, 100);
        lab.conn.map_window(w).unwrap();
        lab.conn.destroy_window(w).unwrap();
    }
    {
        let (other, _) = x11rb::connect(Some(&lab.display)).unwrap();
        for _ in 0..10 {
            let w = other.generate_id().unwrap();
            other
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT, w, lab.root, 0, 0, 200, 200, 0,
                    WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new(),
                )
                .unwrap();
            other.map_window(w).unwrap();
        }
        other.sync().unwrap();
    }
    lab.settle();
    until("all frames gone", || lab.client_list().is_empty() && frames() == base);
    assert_eq!(lab.status()["clients"], serde_json::json!([]));
}

// -------------------------------------------------------------------------------------------------
// Stacking
// -------------------------------------------------------------------------------------------------

#[test]
fn layers_keep_desktop_at_the_bottom_and_docks_above() {
    let lab = Lab::new("layers");
    let win = lab.normal(400, 300, 800, 600);
    let dock = lab.dock();
    // The desktop maps last and is raised by a client, it still ends up at the bottom.
    let desk = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DESKTOP, 0, 0, 3840, 2160);
    lab.map_managed(desk);
    assert_eq!(lab.stacking(), [desk, win, dock]);
    lab.conn.configure_window(desk, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&[desk, win, dock]), [desk, win, dock]);
    assert_eq!(lab.active(), win, "the desktop does not take the focus when it appears");
    assert_eq!(lab.outer(desk), (0, 0, 3840, 2160));

    let above = lab.normal(500, 400, 800, 600);
    lab.change_state(above, 1, lab.a._NET_WM_STATE_ABOVE, 0);
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[desk, win, above, dock]), [desk, win, above, dock]);
    lab.change_state(above, 1, lab.a._NET_WM_STATE_BELOW, 0);
    assert_eq!(lab.real_stack(&[desk, win, above, dock]), [desk, above, win, dock]);
    assert!(!lab.states(above).contains(&lab.a._NET_WM_STATE_ABOVE), "above and below exclude each other");

    // Minimizing everything leaves the focus on the desktop.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_SKIP_TASKBAR, lab.a._NET_WM_STATE_SKIP_PAGER);
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_SKIP_PAGER));
    for w in [win, above] {
        lab.message(w, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    }
    assert_eq!(lab.active(), desk);
}

#[test]
fn fullscreen_gives_way_to_the_shell_and_to_activated_windows() {
    let lab = Lab::new("fullgame");
    let dock = lab.dock();
    let desk = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DESKTOP, 0, 0, 3840, 2160);
    lab.map_managed(desk);
    let app = lab.normal(400, 300, 800, 600);
    let game = lab.normal(0, 0, 1280, 720);
    // Games under translation layers often ask for "above" on top of fullscreen.
    lab.change_state(game, 1, lab.a._NET_WM_STATE_FULLSCREEN, lab.a._NET_WM_STATE_ABOVE);
    let all = [desk, dock, app, game];
    let covered = [desk, app, dock, game];
    assert_eq!(lab.real_stack(&all), covered);

    // A shell menu opens: the taskbar is back, below the menu. It closes: the game covers it again.
    let popup = |marked: bool| {
        let aux = CreateWindowAux::new().override_redirect(1).background_pixel(0xff0000);
        let w = lab.conn.generate_id().unwrap();
        lab.conn
            .create_window(24, w, lab.root, 0, 1000, 900, 1080, 0, WindowClass::INPUT_OUTPUT, 0, &aux)
            .unwrap();
        if marked {
            lab.conn
                .change_property32(PropMode::REPLACE, w, lab.a._NFUA_SHELL_POPUP, AtomEnum::CARDINAL, &[1])
                .unwrap();
        }
        lab.conn.map_window(w).unwrap();
        lab.settle();
        w
    };
    let menu = popup(true);
    assert_eq!(lab.real_stack(&[desk, dock, app, game, menu]), [desk, app, game, dock, menu]);
    assert_eq!(lab.pixel(10, 1500), 0xff0000, "the menu is visible");
    assert_eq!(lab.active(), game, "the game stays the active window");
    lab.conn.unmap_window(menu).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), covered);
    lab.conn.map_window(menu).unwrap();
    lab.settle();
    lab.conn.destroy_window(menu).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), covered, "a menu that dies open leaves nothing behind");

    // Tooltips and overlays of the game itself change nothing.
    let own = popup(false);
    assert_eq!(lab.real_stack(&all), covered);
    lab.conn.destroy_window(own).unwrap();

    // The taskbar takes the keyboard and gives it back.
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, dock, CURRENT_TIME).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), [desk, app, game, dock]);
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, game, CURRENT_TIME).unwrap();
    lab.settle();
    assert_eq!(lab.real_stack(&all), covered);

    // Activated from outside (hotkey, switcher): above the game, and the taskbar too.
    lab.message(app, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), app);
    assert_eq!(lab.real_stack(&all), [desk, game, app, dock]);
    lab.message(game, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&all), covered);

    // The same for a window that never takes the keyboard.
    let silent = lab.raw_window(500, 300, 800, 600);
    WmHints { input: Some(false), ..WmHints::new() }.set(&lab.conn, silent).unwrap();
    lab.map_managed(silent);
    lab.message(silent, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[dock, game, silent]), [game, silent, dock]);
}

#[test]
fn dialogs_stay_above_their_parent() {
    let lab = Lab::new("dialogs");
    let parent = lab.normal(400, 300, 800, 600);
    let other = lab.normal(600, 400, 800, 600);
    let dialog = lab.raw_window(0, 0, 300, 200);
    lab.conn
        .change_property32(PropMode::REPLACE, dialog, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent])
        .unwrap();
    lab.map_managed(dialog);
    lab.message(other, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[parent, dialog, other]), [parent, dialog, other]);
    lab.message(parent, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.real_stack(&[parent, dialog, other]), [other, parent, dialog]);
    // Over a fullscreen parent the dialog stays visible.
    let dock = lab.dock();
    lab.change_state(parent, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.real_stack(&[parent, dialog, other, dock]), [other, dock, parent, dialog]);
    // Minimizing the parent takes the dialog along and brings it back.
    lab.change_state(parent, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.message(parent, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert!(!lab.viewable(parent) && !lab.viewable(dialog));
    lab.message(parent, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert!(lab.viewable(parent) && lab.viewable(dialog));
    // Closing the dialog returns the focus to its parent.
    lab.message(dialog, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    lab.conn.destroy_window(dialog).unwrap();
    until("focus on the parent", || lab.active() == parent);
}

// -------------------------------------------------------------------------------------------------
// Minimize, desktops, focus models
// -------------------------------------------------------------------------------------------------

#[test]
fn minimize_restore_and_show_desktop() {
    let lab = Lab::new("minimize");
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(1600, 300, 800, 600);
    lab.message(b, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert!(!lab.viewable(b));
    assert_eq!(lab.prop32(b, lab.a.WM_STATE)[0], 3);
    assert!(lab.states(b).contains(&lab.a._NET_WM_STATE_HIDDEN));
    assert!(lab.client_list().contains(&b), "still managed");
    assert_eq!(lab.active(), a);

    // The client restores itself by mapping.
    lab.map(b);
    until("the restored window", || lab.viewable(b) && lab.active() == b);
    lab.settle();
    assert_eq!(lab.outer(b), (1600, 300, 804, 664));
    assert!(!lab.states(b).contains(&lab.a._NET_WM_STATE_HIDDEN));

    lab.message(lab.root, lab.a._NET_SHOWING_DESKTOP, [1, 0, 0, 0, 0]);
    assert!(!lab.viewable(a) && !lab.viewable(b));
    assert_eq!(lab.prop32(lab.root, lab.a._NET_SHOWING_DESKTOP), [1]);
    lab.message(lab.root, lab.a._NET_SHOWING_DESKTOP, [0, 0, 0, 0, 0]);
    assert!(lab.viewable(a) && lab.viewable(b));

    // Withdrawing while minimized takes the synthetic UnmapNotify (ICCCM 4.1.4).
    lab.message(b, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    let ev = UnmapNotifyEvent {
        response_type: UNMAP_NOTIFY_EVENT, sequence: 0, event: lab.root, window: b, from_configure: false,
    };
    lab.conn
        .send_event(false, lab.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev)
        .unwrap();
    until("withdrawal", || lab.client_list() == [a]);
}

#[test]
fn virtual_desktops() {
    let lab = Lab::new("desktops");
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(600, 400, 800, 600);
    lab.message(lab.root, lab.a._NET_CURRENT_DESKTOP, [1, 0, 0, 0, 0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [1]);
    assert!(!lab.viewable(a) && !lab.viewable(b));
    assert_eq!(lab.active(), 0);
    assert_ne!(lab.input_focus(), x11rb::NONE, "hotkeys need a focus window");
    lab.message(a, lab.a._NET_WM_DESKTOP, [0xFFFF_FFFF, 2, 0, 0, 0]);
    assert!(lab.viewable(a));
    lab.message(b, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [0], "activation follows the window");
    assert!(lab.viewable(b));
    lab.message(lab.root, lab.a._NET_CURRENT_DESKTOP, [99, 0, 0, 0, 0]);
    assert_eq!(lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP), [0]);
    // Fewer desktops: windows move to the last one that is left.
    lab.message(b, lab.a._NET_WM_DESKTOP, [3, 2, 0, 0, 0]);
    assert!(lab.cli(&["--set", "workspaces", "2"]).status.success());
    lab.settle();
    assert_eq!(lab.prop32(lab.root, lab.a._NET_NUMBER_OF_DESKTOPS), [2]);
    assert_eq!(lab.prop32(b, lab.a._NET_WM_DESKTOP), [1]);
}

#[test]
fn icccm_focus_models() {
    let lab = Lab::new("focus");
    let a = lab.normal(400, 300, 800, 600);

    // Globally active: no SetInputFocus by the WM, only WM_TAKE_FOCUS with a real time.
    let global = lab.raw_window(1600, 300, 400, 300);
    let mut h = WmHints::new();
    h.input = Some(false);
    h.set(&lab.conn, global).unwrap();
    lab.conn
        .change_property32(PropMode::REPLACE, global, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[lab.a.WM_TAKE_FOCUS])
        .unwrap();
    lab.events();
    lab.map_managed(global);
    let time = lab.events().into_iter().find_map(|e| match e {
        Event::ClientMessage(m) if m.data.as_data32()[0] == lab.a.WM_TAKE_FOCUS => Some(m.data.as_data32()[1]),
        _ => None,
    });
    assert!(time.is_some_and(|t| t != 0));
    assert_eq!(lab.input_focus(), a);

    // No input at all: never active.
    let none = lab.raw_window(1600, 800, 400, 300);
    h.set(&lab.conn, none).unwrap();
    lab.map_managed(none);
    assert_ne!(lab.active(), none);

    // _NET_WM_USER_TIME 0: shown without taking the focus and below the active window.
    lab.message(a, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    let quiet = lab.raw_window(500, 400, 400, 300);
    lab.conn
        .change_property32(PropMode::REPLACE, quiet, lab.a._NET_WM_USER_TIME, AtomEnum::CARDINAL, &[0])
        .unwrap();
    lab.map_managed(quiet);
    assert!(lab.viewable(quiet));
    assert_eq!((lab.active(), lab.input_focus()), (a, a));
    assert_eq!(lab.real_stack(&[a, quiet]), [quiet, a]);

    // A client focusing itself is followed; focus dropped into the void comes back.
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, quiet, CURRENT_TIME).unwrap();
    until("the followed focus", || lab.active() == quiet);
    lab.conn.set_input_focus(InputFocus::POINTER_ROOT, x11rb::NONE, CURRENT_TIME).unwrap();
    until("the recovered focus", || lab.input_focus() == quiet);
}

// -------------------------------------------------------------------------------------------------
// Real pointer input (XTEST)
// -------------------------------------------------------------------------------------------------

#[test]
fn click_focuses_raises_and_reaches_the_client() {
    let lab = Lab::new("click");
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(900, 400, 800, 600);
    assert_eq!(lab.active(), b);
    lab.events();
    lab.click(600, 600);
    assert_eq!((lab.active(), lab.input_focus()), (a, a));
    assert_eq!(lab.stacking(), [b, a]);
    let presses = |evs: Vec<Event>| evs.iter().filter(|e| matches!(e, Event::ButtonPress(p) if p.event == a)).count();
    assert_eq!(presses(lab.events()), 1, "the click is replayed to the client exactly once");
    lab.click(600, 600);
    assert_eq!(presses(lab.events()), 1, "a focused window gets its clicks directly");
    // The wheel scrolls a background window without focusing it.
    lab.pointer(1500, 800);
    lab.button(4, true);
    lab.button(4, false);
    lab.settle();
    assert_eq!(lab.active(), a);
    // Clicking a dock keeps the active window.
    lab.dock();
    lab.click(500, 2120);
    assert_eq!(lab.active(), a);
}

#[test]
fn title_bar_buttons_hover_and_double_click() {
    let lab = Lab::new("buttons");
    let win = lab.raw_window(400, 300, 800, 600);
    lab.user_position(win, 400, 300);
    lab.conn
        .change_property32(PropMode::REPLACE, win, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[lab.a.WM_DELETE_WINDOW])
        .unwrap();
    lab.map_managed(win);
    // Button cells: 92 px each, right-aligned inside the border; frame spans x 400..1204.
    let (close, max, min) = (1202 - 46, 1202 - 92 - 46, 1202 - 2 * 92 - 46);
    let y = 332;

    lab.pointer(close, y);
    lab.settle();
    assert_eq!(lab.pixel(1200, 304), 0xc42b1c, "red close button on hover");
    lab.pointer(max, y);
    lab.settle();
    assert_eq!(lab.pixel(1200, 304), 0x000000);
    assert_eq!(lab.pixel(1108, 304), 0x1a1a1a);
    lab.pointer(max, 700);
    lab.settle();
    assert_eq!(lab.pixel(1108, 304), 0x000000, "hover ends when the pointer leaves");

    lab.click(max, y);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    lab.click(3840 - 92 - 46, 20);
    assert_eq!(lab.outer(win), (400, 300, 804, 664));

    // Press, slide off, release: nothing happens.
    lab.pointer(close, y);
    lab.button(1, true);
    lab.pointer(600, 700);
    lab.button(1, false);
    lab.settle();
    lab.events();
    lab.click(close, y);
    assert!(lab.events().iter().any(|e| matches!(e, Event::ClientMessage(m) if m.type_ == lab.a.WM_PROTOCOLS)));

    lab.click(700, y);
    lab.click(700, y);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160), "double click maximizes");
    sleep(Duration::from_millis(450));
    lab.click(700, 20);
    lab.click(700, 20);
    assert_eq!(lab.outer(win), (400, 300, 804, 664), "and restores");

    lab.click(min, y);
    assert!(!lab.viewable(win));
    assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 3);
}

#[test]
fn dragging_moves_and_resizes() {
    let lab = Lab::new("drag");
    let win = lab.normal(400, 300, 800, 600);
    lab.drag((700, 332), (900, 532));
    assert_eq!(lab.outer(win), (600, 500, 804, 664));
    // Bottom-right corner, then the left edge (right edge must stay put).
    lab.drag((1403, 1163), (1503, 1263));
    assert_eq!(lab.outer(win), (600, 500, 904, 764));
    lab.drag((600, 900), (500, 900));
    assert_eq!(lab.outer(win), (500, 500, 1004, 764));
    // Top edge strip.
    lab.drag((900, 502), (900, 452));
    assert_eq!(lab.outer(win), (500, 450, 1004, 814));
    // Never smaller than the buttons.
    lab.drag((1503, 900), (510, 900));
    assert!(lab.outer(win).2 >= 3 * 92);

    // The title bar cannot leave the top of the workarea.
    // (At minimum width only the left end of the title bar is free of buttons.
    // Short of the screen edge itself, which would maximize.)
    lab.drag((530, 480), (530, 20));
    assert_eq!(lab.outer(win).1, 0);

    // Dragging a maximized window restores it under the pointer.
    let (_, _, w, h) = lab.outer(win);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.drag((1920, 30), (1920, 330));
    let o = lab.outer(win);
    assert_eq!((o.2, o.3), (w, h));
    assert!(o.0 < 1920 && o.0 + o.2 > 1920, "pointer still on the title bar: {o:?}");
    assert_eq!(o.1, 300);
    assert!(!lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
}

#[test]
fn moved_windows_stick_gently_to_the_left_and_right_screen_edge() {
    let lab = Lab::new("magnet");
    lab.dock();
    // 804 x 664 outside, held 400 px from its left side; the reach is 24 px at 200 %.
    let win = lab.normal(400, 300, 800, 600);
    let outer_x = |to: i32| {
        lab.pointer(to + 400, 332);
        lab.settle();
        let o = lab.outer(win);
        assert_eq!((o.1, o.2, o.3), (300, 804, 664), "only x may change");
        o.0
    };
    let grab = |x: i32| {
        lab.pointer(x + 400, 332);
        lab.button(1, true);
        lab.settle();
    };
    grab(400);
    assert_eq!([25, 24, 0, -24].map(outer_x), [25, 0, 0, 0]);
    assert_eq!([-25, -36, -48, -200].map(outer_x), [-2, -24, -48, -200], "through it and off the screen");
    let end = 3840 - 804;
    assert_eq!([25, -24, 24].map(|d| outer_x(end - d) - end), [-25, 0, 0]);
    assert_eq!([0, 25, 48, 300].map(|d| outer_x(end + d) - end), [0, 2, 48, 300]);

    // Live setting, in the middle of the drag.
    assert!(lab.cli(&["--set", "edge_magnet_px", "0"]).status.success());
    assert_eq!([10, -10, end + 5].map(outer_x), [10, -10, end + 5]);
    assert!(lab.cli(&["--set", "edge_magnet_px", "20"]).status.success());
    assert_eq!([41, 40].map(outer_x), [41, 0]);
    assert!(!lab.cli(&["--set", "edge_magnet_px", "-1"]).status.success());
    // What is let go at the border stays there.
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.outer(win), (0, 300, 804, 664));
    assert!(lab.cli(&["--set", "edge_magnet_px", "12"]).status.success());

    // No glue above or below: a few px from the top and from the dock are kept.
    lab.drag((400, 332), (800, 42));
    assert_eq!(lab.outer(win), (400, 10, 804, 664));
    lab.drag((800, 42), (800, 1438));
    assert_eq!(lab.outer(win), (400, 1406, 804, 664));
    // Nor while resizing.
    lab.drag((400, 1700), (10, 1700));
    assert_eq!(lab.outer(win), (10, 1406, 1194, 664));
}

#[test]
fn net_wm_moveresize_drags_only_while_the_button_is_held() {
    let lab = Lab::new("moveresize");
    let win = lab.normal(400, 300, 800, 600);
    lab.pointer(800, 700);
    // No button down: the request must not glue the window to the pointer.
    lab.message(win, lab.a._NET_WM_MOVERESIZE, [800, 700, 8, 1, 1]);
    lab.pointer(1000, 900);
    lab.settle();
    assert_eq!(lab.outer(win), (400, 300, 804, 664));

    lab.pointer(800, 700);
    lab.button(1, true);
    lab.conn.ungrab_pointer(CURRENT_TIME).unwrap();
    lab.message(win, lab.a._NET_WM_MOVERESIZE, [800, 700, 8, 1, 1]);
    lab.pointer(1000, 900);
    lab.settle();
    assert_eq!(lab.outer(win), (600, 500, 804, 664));
    // Destroying the window mid-drag releases the pointer.
    lab.conn.destroy_window(win).unwrap();
    until("the window to go", || lab.client_list().is_empty());
    lab.settle();
    let g = lab.conn.grab_pointer(
        false, lab.root, EventMask::BUTTON_PRESS, GrabMode::ASYNC, GrabMode::ASYNC,
        x11rb::NONE, x11rb::NONE, CURRENT_TIME,
    );
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    lab.button(1, false);
}

#[test]
fn sloppy_focus_follows_the_pointer_without_raising() {
    let lab = Lab::new("sloppy");
    assert!(lab.cli(&["--set", "focus_mode", "sloppy"]).status.success());
    let a = lab.normal(400, 300, 800, 600);
    let b = lab.normal(900, 400, 800, 600);
    lab.pointer(3000, 1800);
    lab.pointer(500, 800);
    lab.settle();
    assert_eq!(lab.active(), a);
    assert_eq!(lab.stacking(), [a, b], "not raised");
    lab.click(500, 800);
    assert_eq!(lab.stacking(), [b, a], "a click still raises");
}

// -------------------------------------------------------------------------------------------------
// Shapes, settings, command line
// -------------------------------------------------------------------------------------------------

#[test]
fn shaped_clients_keep_their_outline() {
    use x11rb::protocol::shape::{self, SK, SO};
    let lab = Lab::new("shape");
    lab.conn
        .change_window_attributes(lab.root, &ChangeWindowAttributesAux::new().background_pixel(0x112233))
        .unwrap();
    lab.conn.clear_area(false, lab.root, 0, 0, 0, 0).unwrap();
    let win = lab.raw_window(400, 300, 400, 300);
    lab.user_position(win, 400, 300);
    let m = lab.a._MOTIF_WM_HINTS;
    lab.conn.change_property32(PropMode::REPLACE, win, m, m, &[2, 0, 0, 0, 0]).unwrap();
    let body = Rectangle { x: 20, y: 20, width: 360, height: 260 };
    shape::rectangles(&lab.conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, win, 0, 0, &[body]).unwrap();
    lab.map_managed(win);
    assert_eq!(lab.pixel(405, 305), 0x112233, "cut corner shows what is behind");
    assert_eq!(lab.pixel(600, 450), 0x008000);
    shape::mask(&lab.conn, SO::SET, SK::BOUNDING, win, 0, 0, x11rb::NONE).unwrap();
    lab.settle();
    until("the unshaped window", || lab.pixel(405, 305) == 0x008000);
}

#[test]
fn settings_and_theme_apply_live() {
    let lab = Lab::new("settings");
    let win = lab.normal(400, 300, 800, 600);
    let get = |k: &str| String::from_utf8(lab.cli(&["--get", k]).stdout).unwrap().trim().to_string();
    assert_eq!(get("titlebar_height"), "31");
    assert!(lab.cli(&["--set", "titlebar_height", "40"]).status.success());
    lab.settle();
    assert_eq!(get("titlebar_height"), "40");
    assert_eq!(lab.extents(win), [2, 2, 80, 2]);
    assert_eq!(lab.outer(win), (400, 300, 804, 682));
    assert!(!lab.cli(&["--set", "titlebar_height", "5"]).status.success());
    let saved = fs::read_to_string(lab.dir.join("config/nfua/wm/config.json")).unwrap();
    assert!(saved.contains("40"), "{saved}");

    let theme = lab.dir.join("config/nfua/shell/theme.json");
    fs::write(&theme, r#"{"apps":"light","shell":"dark"}"#).unwrap();
    until("the light title bar", || lab.pixel(900, 304) == 0xffffff);
    fs::write(&theme, r##"{"apps":"dark","ui_style":"modern","accent":"#38bdf8"}"##).unwrap();
    until("the neon border", || lab.pixel(400, 300) == 0x38bdf8);
    assert_eq!(lab.pixel(900, 304), 0x0c0e13);
}

#[test]
fn command_line_contract() {
    let lab = Lab::bare("cli");
    let text = |args: &[&str]| {
        let o = lab.cli(args);
        (o.status.code(), String::from_utf8(o.stdout).unwrap())
    };
    assert_eq!(text(&["--version"]), (Some(0), "nfua-wm 0.1.0\n".to_string()));
    let keys = text(&["--keys"]).1;
    for k in ["focus_mode", "titlebar_height", "selective_composite_classes", "selective_composite_auto",
        "selective_composite_backend", "workspaces", "edge_snap", "edge_magnet_px", "window_memory", "key_bindings", "raw_input_hooks"] {
        assert!(keys.contains(k));
    }
    assert_eq!(lab.status()["running"], false);
    assert_eq!(text(&["--get", "workspaces"]), (Some(0), "4\n".to_string()));
    assert_eq!(text(&["--bogus"]).0, Some(2));
    // The harness gate: never a display below :100.
    let out = lab.command(&["--replace"]).env("DISPLAY", ":98").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("private display"));
    let owner = lab.conn.get_selection_owner(lab.a.WM_S0).unwrap().reply().unwrap().owner;
    assert_eq!(owner, x11rb::NONE);
}
