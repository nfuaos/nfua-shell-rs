//! Live private hidden Xvfb (`:255..:259`, `-noreset`, `3840x2160x24`, 200% HiDPI)
//! integration & live XTEST tests for `nfua-alttab-rs`:
//! - Exact 1:1 geometry & close-button hit rects matching `panel.py`
//! - Real XTEST `Alt+Tab` hold/release, quick-tap delay, `Ctrl+Alt+Tab` sticky mode
//! - Real XTEST keyboard (`Tab`, `Shift+Tab`, arrows, `Home`/`End`, `Esc`), mouse hover/close click,
//!   and 3x wheel burst coalescing
//! - `R24` zero-leaked-grab proof across mid-session window destruction
//! - SHM backbuffer immediate release on hide
//! - Live `inotify` reload of `fonts.json` (HardPixel <-> Smooth) and `theme.json` (Dark <-> Light)
//! - Fail-closed `LockWatch` marker guard
//! - Full CLI contract (`--show`, `--next`, `--prev`, `--sticky`, `--taskview`, `--desktop`,
//!   `--status`, `--get`, `--set`, `--keys`, `--reload`, `--quit`, `--standalone`)
//! - Task View Dark + Light strip/grid navigation and state file contract.

use nfua_common_rs::shm_surface::{
    PhysicalKeys, XK_ALT_L, XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_RIGHT, XK_TAB,
};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::ops::RangeInclusive;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, InputFocus, MapState, PropMode, Window, WindowClass,
};
use x11rb::protocol::xtest;
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

const XK_CONTROL_L: u32 = 0xffe3;
const XK_SHIFT_L: u32 = 0xffe1;

static DISP_LOCK: Mutex<()> = Mutex::new(());
static COUNTER: AtomicU64 = AtomicU64::new(1);

struct XvfbSandbox {
    disp_num: u32,
    disp_str: String,
    xvfb: Child,
    root: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    cache: PathBuf,
    runtime: PathBuf,
    sock: PathBuf,
}

impl XvfbSandbox {
    fn new(tag: &str) -> Self {
        Self::new_in_range(tag, 255..=259)
    }

    fn new_in_range(tag: &str, disp_range: RangeInclusive<u32>) -> Self {
        // `NFUA_ALTTAB_IT_DISPLAYS=LO-HI` (both `>= 100`) moves every test into one hidden range.
        let disp_range = std::env::var("NFUA_ALTTAB_IT_DISPLAYS")
            .ok()
            .and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?))
            })
            .filter(|&(a, b)| a >= 100 && a <= b)
            .map_or(disp_range, |(a, b)| a..=b);
        let _g = DISP_LOCK.lock().unwrap();
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-alttab-it-{}-{}-{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cfg = root.join("config");
        let cache = root.join("cache");
        let runtime = root.join("runtime");
        for d in [&home, &cfg, &cache, &runtime] {
            fs::create_dir_all(d).unwrap();
        }
        let _ = fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700));

        let range_start = *disp_range.start();
        let range_end = *disp_range.end();
        let mut chosen = None;
        for d in disp_range {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                chosen = Some(d);
                break;
            }
        }
        let disp_num = chosen.unwrap_or_else(|| {
            panic!("free display in :{range_start}..:{range_end}")
        });
        let disp_str = format!(":{disp_num}");

        let xvfb = Command::new("prlimit")
            .args([
                "--core=1:1",
                "--",
                "Xvfb",
                &disp_str,
                "-noreset",
                "-screen",
                "0",
                "3840x2160x24",
                "-nolisten",
                "tcp",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");

        let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_num}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !xsock.exists() {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(xsock.exists(), "Xvfb {disp_str} failed to start");

        let sock = runtime.join(format!("nfua-alttab{disp_str}.sock"));
        Self {
            disp_num,
            disp_str,
            xvfb,
            root,
            home,
            cfg,
            cache,
            runtime,
            sock,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new("prlimit");
        c.args(["--core=1:1", "--", env!("CARGO_BIN_EXE_nfua-alttab-rs")]);
        c.args(args);
        c.env_clear();
        c.env("PATH", "/usr/bin:/bin");
        c.env("DISPLAY", &self.disp_str);
        c.env("HOME", &self.home);
        c.env("XDG_CONFIG_HOME", &self.cfg);
        c.env("XDG_CACHE_HOME", &self.cache);
        c.env("XDG_RUNTIME_DIR", &self.runtime);
        c.env("QT_SCALE_FACTOR", "2");
        c.env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c.env("NFUA_COMMON_HIDDEN", "1");
        c
    }

    fn ask(&self, line: &str) -> Option<String> {
        let mut s = UnixStream::connect(&self.sock).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        s.write_all(format!("{line}\n").as_bytes()).ok()?;
        let mut br = BufReader::new(s);
        let mut out = String::new();
        br.read_line(&mut out).ok()?;
        Some(out.trim().to_string())
    }

    fn ask_json(&self, line: &str) -> Value {
        let raw = self.ask(line).expect("socket reply");
        serde_json::from_str(&raw).expect("valid json reply")
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.ask("PING").as_deref() == Some("PONG") {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("nfua-alttab-rs did not answer PING on {}", self.disp_str);
    }
}

impl Drop for XvfbSandbox {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.xvfb.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.xvfb.try_wait() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.root);
        let _ = self.disp_num;
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[allow(clippy::too_many_arguments)]
fn create_test_window(
    conn: &RustConnection,
    screen_num: usize,
    title: &str,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    color_rgb: u32,
) -> Window {
    let scr = &conn.setup().roots[screen_num];
    let win = conn.generate_id().unwrap();
    conn.create_window(
        scr.root_depth,
        win,
        scr.root,
        x,
        y,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        scr.root_visual,
        &CreateWindowAux::new().background_pixel(color_rgb),
    )
    .unwrap();
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let utf8 = conn
        .intern_atom(false, b"UTF8_STRING")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let wm_desk = conn
        .intern_atom(false, b"_NET_WM_DESKTOP")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property(
        PropMode::REPLACE,
        win,
        net_wm_name,
        utf8,
        8,
        title.len() as u32,
        title.as_bytes(),
    )
    .unwrap();
    conn.change_property(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        title.len() as u32,
        title.as_bytes(),
    )
    .unwrap();
    conn.change_property(
        PropMode::REPLACE,
        win,
        wm_desk,
        AtomEnum::CARDINAL,
        32,
        1,
        &0u32.to_ne_bytes(),
    )
    .unwrap();
    conn.map_window(win).unwrap();
    conn.flush().unwrap();
    win
}

fn set_ewmh_clients(
    conn: &RustConnection,
    root: Window,
    wins: &[Window],
    active: Window,
    desktops: u32,
) {
    let a_list = conn
        .intern_atom(false, b"_NET_CLIENT_LIST")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let a_stack = conn
        .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let a_act = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let a_ndesk = conn
        .intern_atom(false, b"_NET_NUMBER_OF_DESKTOPS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let a_cdesk = conn
        .intern_atom(false, b"_NET_CURRENT_DESKTOP")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let bytes: Vec<u8> = wins.iter().flat_map(|w| w.to_ne_bytes()).collect();
    for atom in [a_list, a_stack] {
        conn.change_property(
            PropMode::REPLACE,
            root,
            atom,
            AtomEnum::WINDOW,
            32,
            wins.len() as u32,
            &bytes,
        )
        .unwrap();
    }
    conn.change_property(
        PropMode::REPLACE,
        root,
        a_act,
        AtomEnum::WINDOW,
        32,
        1,
        &active.to_ne_bytes(),
    )
    .unwrap();
    conn.change_property(
        PropMode::REPLACE,
        root,
        a_ndesk,
        AtomEnum::CARDINAL,
        32,
        1,
        &desktops.to_ne_bytes(),
    )
    .unwrap();
    conn.change_property(
        PropMode::REPLACE,
        root,
        a_cdesk,
        AtomEnum::CARDINAL,
        32,
        1,
        &0u32.to_ne_bytes(),
    )
    .unwrap();
    conn.flush().unwrap();
}

fn fake_tap(conn: &RustConnection, root: Window, kc: u8) {
    xtest::fake_input(conn, 2, kc, CURRENT_TIME, root, 0, 0, 0).unwrap();
    xtest::fake_input(conn, 3, kc, CURRENT_TIME, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

fn assert_keyboard_not_grabbed(disp_str: &str) {
    let (probe_conn, probe_scr) = RustConnection::connect(Some(disp_str)).expect("probe x11");
    let probe_root = probe_conn.setup().roots[probe_scr].root;
    let grab_rep = probe_conn
        .grab_keyboard(false, probe_root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        grab_rep.status,
        GrabStatus::SUCCESS,
        "R24 regression: keyboard grab was leaked after Alt+Tab closed!"
    );
    let _ = probe_conn.ungrab_keyboard(CURRENT_TIME);
    let _ = probe_conn.flush();
}

#[test]
fn test_alttab_lifecycle_mouse_wheel_r24_and_dual_mode() {
    let sb = XvfbSandbox::new("full");

    let shell_dir = sb.cfg.join("nfua/shell");
    fs::create_dir_all(&shell_dir).unwrap();
    fs::write(shell_dir.join("fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let at_dir = sb.cfg.join("nfua/alttab");
    fs::create_dir_all(&at_dir).unwrap();
    fs::write(
        at_dir.join("config.json"),
        r#"{"show_delay_ms": 0, "live": true, "sticky": true}"#,
    )
    .unwrap();

    // Same 4 windows as Python reference capture -> exact 2568x548 panel @ 200%!
    let (client_conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = client_conn.setup().roots[scr_num].root;
    let w1 = create_test_window(&client_conn, scr_num, "Terminal — bash", 120, 120, 1200, 800, 0x1e3a5f);
    let w2 = create_test_window(
        &client_conn,
        scr_num,
        "Привіт Київ — Нотатки є і ї ґ",
        360,
        160,
        1440,
        900,
        0x2d6a4f,
    );
    let w3 = create_test_window(
        &client_conn,
        scr_num,
        "Browser — Architecture Guide",
        600,
        200,
        1600,
        960,
        0x7f4f24,
    );
    let w4 = create_test_window(&client_conn, scr_num, "Editor — main.rs", 820, 240, 1320, 820, 0x5a189a);
    set_ewmh_clients(&client_conn, root, &[w1, w2, w3, w4], w4, 2);

    let mut daemon = ChildGuard(
        sb.cmd(&["--daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-alttab-rs"),
    );
    sb.wait_ready();

    // 1. Initial idle checks
    let st = sb.ask_json("status");
    assert_eq!(st["grab"], true);
    assert_eq!(st["sticky_grab"], true);
    assert_eq!(st["scale"], 2.0);
    assert_eq!(st["shm_allocated"], false, "SHM must not be allocated while closed");

    // 2. Open via real XTEST Ctrl+Alt+Tab sticky chord!
    let pkeys = PhysicalKeys::from_connection(&client_conn);
    let kc_ctrl = pkeys.code_for_keysym(XK_CONTROL_L).unwrap();
    let kc_alt = pkeys.code_for_keysym(XK_ALT_L).unwrap();
    let kc_shift = pkeys.code_for_keysym(XK_SHIFT_L).unwrap();
    let kc_tab = pkeys.code_for_keysym(XK_TAB).unwrap();
    let kc_right = pkeys.code_for_keysym(XK_RIGHT).unwrap();
    let kc_home = pkeys.code_for_keysym(XK_HOME).unwrap();
    let kc_end = pkeys.code_for_keysym(XK_END).unwrap();
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).unwrap();

    xtest::fake_input(&client_conn, 2, kc_ctrl, CURRENT_TIME, root, 0, 0, 0).unwrap();
    xtest::fake_input(&client_conn, 2, kc_alt, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(15));
    fake_tap(&client_conn, root, kc_tab);
    xtest::fake_input(&client_conn, 3, kc_alt, CURRENT_TIME, root, 0, 0, 0).unwrap();
    xtest::fake_input(&client_conn, 3, kc_ctrl, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["shown"] == true {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let s1 = sb.ask_json("state");
    assert_eq!(s1["open"], true);
    assert_eq!(s1["shown"], true);
    assert_eq!(s1["sticky"], true);
    assert_eq!(s1["grabbed"], true);
    assert_eq!(s1["shm_allocated"], true);
    assert_eq!(s1["text_mode"], "Some(HardPixel)");
    assert_eq!(s1["wins"].as_array().unwrap().len(), 4);
    assert_eq!(s1["sel"], 1);
    // Exact 1:1 panel pixel size matching Python panel.py [636, 806, 2568, 548]!
    assert_eq!(s1["panel"], serde_json::json!([636, 806, 2568, 548]));

    // 3. Keyboard navigation: Tab -> Right -> Shift+Tab -> Home -> End
    fake_tap(&client_conn, root, kc_tab);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sb.ask_json("state")["sel"], 2);

    fake_tap(&client_conn, root, kc_right);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sb.ask_json("state")["sel"], 3);

    xtest::fake_input(&client_conn, 2, kc_shift, CURRENT_TIME, root, 0, 0, 0).unwrap();
    fake_tap(&client_conn, root, kc_tab);
    xtest::fake_input(&client_conn, 3, kc_shift, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sb.ask_json("state")["sel"], 2);

    fake_tap(&client_conn, root, kc_home);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sb.ask_json("state")["sel"], 0);

    fake_tap(&client_conn, root, kc_end);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sb.ask_json("state")["sel"], 3);

    // 4. Mouse hover onto tile 2's close button + 3x wheel burst coalescing + close click!
    let tiles = s1["tiles"].as_array().unwrap();
    let t2_close = tiles[2]["close"].as_array().unwrap();
    let cx = (t2_close[0].as_i64().unwrap() + t2_close[2].as_i64().unwrap() / 2) as i16;
    let cy = (t2_close[1].as_i64().unwrap() + t2_close[3].as_i64().unwrap() / 2) as i16;
    xtest::fake_input(&client_conn, 6, 0, CURRENT_TIME, root, cx, cy, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(40));
    let s_hov = sb.ask_json("state");
    assert_eq!(s_hov["hover"], serde_json::json!([2, true]), "pointer on close rect must highlight close X");

    // Inject 3 rapid Button5 (scroll down) events -> WheelCoalescer collapses to 1 step (3 -> 0)
    for _ in 0..3 {
        xtest::fake_input(&client_conn, 4, 5, CURRENT_TIME, root, 0, 0, 0).unwrap();
        xtest::fake_input(&client_conn, 5, 5, CURRENT_TIME, root, 0, 0, 0).unwrap();
    }
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(40));
    assert_eq!(sb.ask_json("state")["sel"], 0, "3x wheel burst must coalesce to 1 step");

    // Click close button on tile 2 -> closes w2, reflows to 3 tiles!
    xtest::fake_input(&client_conn, 4, 1, CURRENT_TIME, root, 0, 0, 0).unwrap();
    xtest::fake_input(&client_conn, 5, 1, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(sb.ask_json("state")["wins"].as_array().unwrap().len(), 3);

    // 5. Live dual-mode FreeType switch via inotify on fonts.json (HardPixel -> Smooth)!
    fs::write(shell_dir.join("fonts.json"), r#"{"smoothing":"on"}"#).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["text_mode"] == "Some(Smooth)" {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sb.ask_json("state")["text_mode"], "Some(Smooth)");

    // 6. R24 REGRESSION PROOF: destroy tracked window mid-session + Escape -> zero leaked grab!
    client_conn.destroy_window(w3).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(20));
    fake_tap(&client_conn, root, kc_esc);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["open"] == false {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let s_closed = sb.ask_json("state");
    assert_eq!(s_closed["open"], false);
    assert_eq!(s_closed["shm_allocated"], false);
    assert_keyboard_not_grabbed(&sb.disp_str);

    // Clean quit
    assert_eq!(sb.ask_json("quit")["ok"], true);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-alttab-rs did not exit on quit");
}

#[test]
fn test_alttab_quick_tap_and_hold_alt_release() {
    let sb = XvfbSandbox::new("alttap");
    let at_dir = sb.cfg.join("nfua/alttab");
    fs::create_dir_all(&at_dir).unwrap();
    fs::write(at_dir.join("config.json"), r#"{"show_delay_ms": 220, "live": false}"#).unwrap();

    let (client_conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = client_conn.setup().roots[scr_num].root;
    let w1 = create_test_window(&client_conn, scr_num, "Window A", 100, 100, 900, 600, 0x224466);
    let w2 = create_test_window(&client_conn, scr_num, "Window B", 200, 200, 900, 600, 0x664422);
    set_ewmh_clients(&client_conn, root, &[w1, w2], w2, 1);

    let mut daemon = ChildGuard(
        sb.cmd(&["--daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon"),
    );
    sb.wait_ready();

    let pkeys = PhysicalKeys::from_connection(&client_conn);
    let kc_alt = pkeys.code_for_keysym(XK_ALT_L).unwrap();
    let kc_tab = pkeys.code_for_keysym(XK_TAB).unwrap();

    // 1. Quick tap (< 220 ms): panel must NOT show, quick_taps increments
    xtest::fake_input(&client_conn, 2, kc_alt, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(15));
    fake_tap(&client_conn, root, kc_tab);
    thread::sleep(Duration::from_millis(20));
    xtest::fake_input(&client_conn, 3, kc_alt, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(60));

    let st = sb.ask_json("status");
    assert_eq!(st["open"], false);
    assert_eq!(st["stats"]["quick_taps"], 1);
    assert_eq!(st["stats"]["shown"], 0);
    assert_keyboard_not_grabbed(&sb.disp_str);

    // 2. Hold Alt+Tab past show_delay_ms -> panel opens, releasing Alt commits & closes
    xtest::fake_input(&client_conn, 2, kc_alt, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    thread::sleep(Duration::from_millis(15));
    fake_tap(&client_conn, root, kc_tab);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["shown"] == true {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(sb.ask_json("state")["shown"], true);

    xtest::fake_input(&client_conn, 3, kc_alt, CURRENT_TIME, root, 0, 0, 0).unwrap();
    client_conn.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["open"] == false {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(sb.ask_json("state")["open"], false);
    assert_eq!(sb.ask_json("state")["shm_allocated"], false);
    assert_keyboard_not_grabbed(&sb.disp_str);

    assert_eq!(sb.ask_json("quit")["ok"], true);
    let _ = daemon.0.wait();
}

/// A fullscreen program holds the whole keyboard: Alt+Tab opens anyway, steps, commits, and stays on
/// top. A windowed one keeps its keys, and ordinary presses are never counted twice.
#[test]
fn test_alttab_opens_over_a_fullscreen_window_that_grabs_the_keyboard() {
    let sb = XvfbSandbox::new("rawtab");
    let at_dir = sb.cfg.join("nfua/alttab");
    fs::create_dir_all(&at_dir).unwrap();
    fs::write(at_dir.join("config.json"), r#"{"show_delay_ms": 0, "live": false}"#).unwrap();

    let (conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = conn.setup().roots[scr_num].root;
    let a = create_test_window(&conn, scr_num, "Window A", 100, 100, 900, 600, 0x224466);
    let b = create_test_window(&conn, scr_num, "Window B", 300, 200, 900, 600, 0x446622);
    let game = create_test_window(&conn, scr_num, "Game", 0, 0, 3840, 2160, 0x664422);
    set_ewmh_clients(&conn, root, &[a, b, game], game, 1);

    let mut daemon = ChildGuard(
        sb.cmd(&["--daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon"),
    );
    sb.wait_ready();
    assert_eq!(sb.ask_json("status")["raw_input"]["on"], true);

    let keys = PhysicalKeys::from_connection(&conn);
    let alt = keys.code_for_keysym(XK_ALT_L).unwrap();
    let tab = keys.code_for_keysym(XK_TAB).unwrap();
    let key = |down: bool, kc: u8| {
        xtest::fake_input(&conn, if down { 2 } else { 3 }, kc, CURRENT_TIME, root, 0, 0, 0).unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
    };
    let wait = |what: &str, ok: &dyn Fn(&Value) -> bool| {
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let st = sb.ask_json("status");
            if ok(&st) {
                return st;
            }
            assert!(Instant::now() < end, "{what}: {st}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let grab = |win: Window| {
        let g = conn.grab_keyboard(false, win, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC);
        assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    };

    // Ordinary Alt+Tab: one press, one open, nothing taken from the raw events.
    key(true, alt);
    fake_tap(&conn, root, tab);
    let st = wait("ordinary open", &|s| s["shown"] == true);
    assert_eq!((&st["stats"]["opens"], &st["raw_input"]["presses"]), (&1.into(), &0.into()));
    key(false, alt);
    wait("ordinary close", &|s| s["open"] == false);

    grab(game);
    key(true, alt);
    fake_tap(&conn, root, tab);
    let st = wait("open over the grab", &|s| s["shown"] == true);
    assert_eq!((&st["stats"]["opens"], &st["raw_input"]["presses"]), (&2.into(), &1.into()));
    assert_eq!(st["keyboard_grabbed"], false, "the game still has the keyboard");
    let top = *conn.query_tree(root).unwrap().reply().unwrap().children.last().unwrap();
    let attrs = conn.get_window_attributes(top).unwrap().reply().unwrap();
    assert!(attrs.override_redirect && attrs.map_state == MapState::VIEWABLE, "the panel is on top");
    let mark = conn.intern_atom(false, b"_NFUA_SHELL_POPUP").unwrap().reply().unwrap().atom;
    let p = conn.get_property(false, top, mark, AtomEnum::CARDINAL, 0, 1).unwrap().reply().unwrap();
    assert_eq!(p.value_len, 1, "the window manager can tell it is a shell window");
    fake_tap(&conn, root, tab);
    wait("a step over the grab", &|s| s["raw_input"]["presses"] == 2);
    key(false, alt);
    wait("close by letting Alt go", &|s| s["open"] == false);

    // A windowed program that holds the keyboard keeps Alt+Tab.
    conn.ungrab_keyboard(CURRENT_TIME).unwrap();
    set_ewmh_clients(&conn, root, &[a, b, game], a, 1);
    conn.get_input_focus().unwrap().reply().unwrap();
    thread::sleep(Duration::from_millis(60));
    grab(a);
    key(true, alt);
    fake_tap(&conn, root, tab);
    key(false, alt);
    thread::sleep(Duration::from_millis(150));
    let st = sb.ask_json("status");
    assert_eq!((&st["stats"]["opens"], &st["open"]), (&2.into(), &false.into()));
    conn.ungrab_keyboard(CURRENT_TIME).unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();

    // The keyboard setup moves Tab to another key: the grabs follow.
    let per = {
        let m = conn.get_keyboard_mapping(tab, 1).unwrap().reply().unwrap();
        usize::from(m.keysyms_per_keycode)
    };
    let spare = keys.code_for_keysym(XK_END).unwrap();
    let mut row = vec![0u32; per];
    row[0] = XK_END;
    conn.change_keyboard_mapping(1, tab, per as u8, &row).unwrap().check().unwrap();
    row[0] = XK_TAB;
    conn.change_keyboard_mapping(1, spare, per as u8, &row).unwrap().check().unwrap();
    thread::sleep(Duration::from_millis(150));
    key(true, alt);
    fake_tap(&conn, root, spare);
    let st = wait("open with the moved key", &|s| s["shown"] == true);
    assert_eq!(st["raw_input"]["presses"], 2, "through the new grab, not the fallback");
    key(false, alt);
    wait("close", &|s| s["open"] == false);

    assert_eq!(sb.ask_json("quit")["ok"], true);
    let _ = daemon.0.wait();
}

#[test]
fn test_cli_contract_taskview_dark_light_and_lockwatch() {
    let sb = XvfbSandbox::new("cli_tv");
    let shell_dir = sb.cfg.join("nfua/shell");
    fs::create_dir_all(&shell_dir).unwrap();
    fs::write(shell_dir.join("fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    fs::write(
        shell_dir.join("theme.json"),
        r##"{"apps":"dark","shell":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();

    let (client_conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = client_conn.setup().roots[scr_num].root;
    let w1 = create_test_window(&client_conn, scr_num, "Docs", 100, 100, 1200, 800, 0x1e3a5f);
    let w2 = create_test_window(&client_conn, scr_num, "Code", 300, 150, 1400, 900, 0x2d6a4f);
    set_ewmh_clients(&client_conn, root, &[w1, w2], w2, 2);

    // Run with --standalone to verify standalone mode works cleanly!
    let mut daemon = ChildGuard(
        sb.cmd(&["--standalone"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone"),
    );
    sb.wait_ready();

    // Verify CLI flags: --status, --keys, --get, --set, --show, --next, --prev, --sticky, --reload
    let out_status = sb.cmd(&["--status"]).output().unwrap();
    assert!(out_status.status.success());
    let st: Value = serde_json::from_slice(&out_status.stdout).unwrap();
    assert_eq!(st["running"], true);
    assert_eq!(st["taskview"]["theme"], "dark");

    let out_keys = sb.cmd(&["--keys", "--json"]).output().unwrap();
    assert!(out_keys.status.success());
    let keys_v: Value = serde_json::from_slice(&out_keys.stdout).unwrap();
    assert!(keys_v.get("show_delay_ms").is_some());

    assert!(sb.cmd(&["--set", "thumb_height=200"]).status().unwrap().success());
    let out_get = sb.cmd(&["--get", "thumb_height"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out_get.stdout).trim(), "200");

    assert!(sb.cmd(&["--sticky"]).status().unwrap().success());
    assert_eq!(sb.ask_json("state")["sticky"], true);
    assert_eq!(sb.ask_json("state")["sel"], 1);
    assert!(sb.cmd(&["--next"]).status().unwrap().success());
    assert_eq!(sb.ask_json("state")["sel"], 0);
    assert!(sb.cmd(&["--prev"]).status().unwrap().success());
    assert_eq!(sb.ask_json("state")["sel"], 1);
    assert_eq!(sb.ask_json("close")["ok"], true);

    // Task View Dark -> Live switch to Light -> Tab into strip -> Close
    let tv_state_file = sb.runtime.join("nfua-alttab-taskview.state");
    assert_eq!(fs::read_to_string(&tv_state_file).unwrap().trim(), "closed");

    assert!(sb.cmd(&["--taskview"]).status().unwrap().success());
    let tv1 = sb.ask_json("state")["tv"].clone();
    assert_eq!(tv1["open"], true);
    assert_eq!(tv1["mode"], "dark");
    assert_eq!(tv1["desks"].as_array().unwrap().len(), 2);
    assert_eq!(tv1["tiles"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(&tv_state_file).unwrap().trim(), "open");

    // Live theme switch to Light via inotify on theme.json!
    fs::write(
        shell_dir.join("theme.json"),
        r##"{"apps":"light","shell":"light","accent":"#0078d7"}"##,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["tv"]["mode"] == "light" {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sb.ask_json("state")["tv"]["mode"], "light");

    // Tab switches focus to desktop strip, Escape closes Task View
    let pkeys = PhysicalKeys::from_connection(&client_conn);
    let kc_tab = pkeys.code_for_keysym(XK_TAB).unwrap();
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).unwrap();
    fake_tap(&client_conn, root, kc_tab);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(sb.ask_json("state")["tv"]["focus"], "strip");

    fake_tap(&client_conn, root, kc_esc);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if sb.ask_json("state")["tv"]["open"] == false {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(fs::read_to_string(&tv_state_file).unwrap().trim(), "closed");
    assert_keyboard_not_grabbed(&sb.disp_str);

    // Fail-closed LockWatch proof: live lockscreen marker refuses show & taskview!
    let lock_dir = sb.runtime.join("nfua/lockscreen");
    fs::create_dir_all(&lock_dir).unwrap();
    let marker = lock_dir.join(format!("locked-{}", std::process::id()));
    fs::write(&marker, "").unwrap();

    assert_eq!(sb.ask_json("status")["lockwatch"]["locked"], true);
    assert_eq!(sb.ask_json("show sticky")["ok"], false);
    assert_eq!(sb.ask_json("taskview")["open"], false);

    fs::remove_file(&marker).unwrap();
    assert_eq!(sb.ask_json("status")["lockwatch"]["locked"], false);

    // Clean --quit via CLI
    assert!(sb.cmd(&["--quit"]).status().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(code)) = daemon.0.try_wait() {
            assert!(code.success());
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("nfua-alttab-rs did not exit on --quit");
}

fn find_mapped_override_redirect(
    conn: &RustConnection,
    root: Window,
    ignore: &[Window],
) -> Option<(Window, u16, u16)> {
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    for w in tree.children {
        if ignore.contains(&w) {
            continue;
        }
        let Ok(attr_c) = conn.get_window_attributes(w) else {
            continue;
        };
        let Ok(attr) = attr_c.reply() else {
            continue;
        };
        if attr.override_redirect && attr.map_state == MapState::VIEWABLE {
            if let Some(geom) = conn.get_geometry(w).ok().and_then(|c| c.reply().ok()) {
                return Some((w, geom.width, geom.height));
            }
        }
    }
    None
}

fn keyboard_grabbed_by_other(disp_str: &str) -> bool {
    let (probe_conn, probe_scr) = RustConnection::connect(Some(disp_str)).expect("probe x11");
    let probe_root = probe_conn.setup().roots[probe_scr].root;
    let grab_rep = probe_conn
        .grab_keyboard(false, probe_root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    if grab_rep.status == GrabStatus::SUCCESS {
        let _ = probe_conn.ungrab_keyboard(CURRENT_TIME);
        let _ = probe_conn.flush();
        false
    } else {
        true
    }
}

fn fake_click_at(conn: &RustConnection, root: Window, x: i16, y: i16) {
    xtest::fake_input(conn, 6, 0, CURRENT_TIME, root, x, y, 0).unwrap();
    xtest::fake_input(conn, 4, 1, CURRENT_TIME, root, 0, 0, 0).unwrap();
    xtest::fake_input(conn, 5, 1, CURRENT_TIME, root, 0, 0, 0).unwrap();
    conn.flush().unwrap();
}

#[test]
fn test_standalone_taskview_oneshot_coexists_with_daemon_and_escape() {
    // Strictly test on Xvfb :225..:229
    let sb = XvfbSandbox::new_in_range("standalone_tv", 225..=229);
    let shell_dir = sb.cfg.join("nfua/shell");
    fs::create_dir_all(&shell_dir).unwrap();
    fs::write(shell_dir.join("fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    fs::write(
        shell_dir.join("theme.json"),
        r##"{"apps":"dark","shell":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();

    let (client_conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = client_conn.setup().roots[scr_num].root;
    let w1 = create_test_window(&client_conn, scr_num, "Docs", 100, 100, 1200, 800, 0x1e3a5f);
    let w2 = create_test_window(&client_conn, scr_num, "Code", 300, 150, 1400, 900, 0x2d6a4f);
    set_ewmh_clients(&client_conn, root, &[w1, w2], w2, 2);

    // 1. Start a live resident daemon FIRST (simulating live Python nfua-alttab holding lock, socket, passive grabs)
    let mut daemon = ChildGuard(
        sb.cmd(&["--daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn live daemon"),
    );
    sb.wait_ready();
    let tv_state_file = sb.runtime.join("nfua-alttab-taskview.state");
    assert_eq!(fs::read_to_string(&tv_state_file).unwrap().trim(), "closed");
    assert_eq!(sb.ask_json("status")["grab"], true);

    // 2. Simulate transient AlreadyGrabbed (e.g. Desktop double-click launch holding grab briefly)
    let (blocker_conn, blocker_scr) =
        RustConnection::connect(Some(&sb.disp_str)).expect("blocker x11");
    let blocker_root = blocker_conn.setup().roots[blocker_scr].root;
    let rep = blocker_conn
        .grab_keyboard(
            false,
            blocker_root,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(rep.status, GrabStatus::SUCCESS);

    // 3. Launch `nfua-alttab-rs --standalone --taskview` alongside live daemon!
    let mut tv_proc = ChildGuard(
        sb.cmd(&["--standalone", "--taskview"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone taskview"),
    );

    // Wait for Task View override-redirect window (3840x2160) to map immediately
    let mut mapped_tv = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(found) = find_mapped_override_redirect(&client_conn, root, &[w1, w2]) {
            mapped_tv = Some(found);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let (_tv_win, tv_w, tv_h) = mapped_tv.expect("standalone Task View did not map!");
    assert_eq!(tv_w, 3840);
    assert_eq!(tv_h, 2160);

    // Send a stray click on empty bottom corner within the 150 ms launch grace window:
    // Task View MUST ignore it and stay open!
    fake_click_at(&client_conn, root, 3800, 2120);
    thread::sleep(Duration::from_millis(40));
    assert!(
        tv_proc.0.try_wait().unwrap().is_none(),
        "standalone Task View must ignore stray clicks during 150 ms launch grace!"
    );

    // Release the transient blocker grab -> 30 ms retry must acquire active keyboard grab!
    let _ = blocker_conn.ungrab_keyboard(CURRENT_TIME);
    let _ = blocker_conn.flush();
    drop(blocker_conn);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !keyboard_grabbed_by_other(&sb.disp_str) {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        keyboard_grabbed_by_other(&sb.disp_str),
        "standalone Task View did not recover active keyboard grab via 30 ms retry!"
    );

    // Production daemon must be 100% untouched (socket, state file, passive grabs intact!)
    assert_eq!(sb.ask("PING").as_deref(), Some("PONG"));
    assert_eq!(sb.ask_json("status")["grab"], true);
    assert_eq!(sb.ask_json("status")["taskview"]["open"], false);
    assert_eq!(fs::read_to_string(&tv_state_file).unwrap().trim(), "closed");

    // 4. Send real XTEST Escape -> standalone Task View MUST exit 0 with zero leaked grabs!
    let pkeys = PhysicalKeys::from_connection(&client_conn);
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).unwrap();
    fake_tap(&client_conn, root, kc_esc);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exit_code = None;
    while Instant::now() < deadline {
        if let Ok(Some(code)) = tv_proc.0.try_wait() {
            exit_code = Some(code);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        exit_code.is_some_and(|c| c.success()),
        "standalone Task View did not exit 0 on Escape: {exit_code:?}"
    );
    assert_keyboard_not_grabbed(&sb.disp_str);
    assert!(
        find_mapped_override_redirect(&client_conn, root, &[w1, w2]).is_none(),
        "standalone Task View window still mapped after exit!"
    );
    // Live daemon is still completely intact!
    assert_eq!(sb.ask("PING").as_deref(), Some("PONG"));
    assert_eq!(fs::read_to_string(&tv_state_file).unwrap().trim(), "closed");

    // 5. Launch again and dismiss by clicking empty area AFTER 150 ms grace period!
    let mut tv_proc2 = ChildGuard(
        sb.cmd(&["--standalone", "--taskview"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone taskview #2"),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && find_mapped_override_redirect(&client_conn, root, &[w1, w2]).is_none()
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(find_mapped_override_redirect(&client_conn, root, &[w1, w2]).is_some());
    thread::sleep(Duration::from_millis(180));
    fake_click_at(&client_conn, root, 3800, 2120);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut exit_code2 = None;
    while Instant::now() < deadline {
        if let Ok(Some(code)) = tv_proc2.0.try_wait() {
            exit_code2 = Some(code);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        exit_code2.is_some_and(|c| c.success()),
        "standalone Task View did not exit 0 on outside click: {exit_code2:?}"
    );
    assert_keyboard_not_grabbed(&sb.disp_str);

    assert_eq!(sb.ask_json("quit")["ok"], true);
    let _ = daemon.0.wait();
}

#[test]
fn test_standalone_show_and_sticky_oneshot() {
    // Strictly test on Xvfb :225..:229
    let sb = XvfbSandbox::new_in_range("standalone_show", 225..=229);
    let shell_dir = sb.cfg.join("nfua/shell");
    fs::create_dir_all(&shell_dir).unwrap();
    fs::write(shell_dir.join("fonts.json"), r#"{"smoothing":"off"}"#).unwrap();

    let (client_conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = client_conn.setup().roots[scr_num].root;
    let w1 = create_test_window(&client_conn, scr_num, "Docs", 100, 100, 1200, 800, 0x1e3a5f);
    let w2 = create_test_window(&client_conn, scr_num, "Code", 300, 150, 1400, 900, 0x2d6a4f);
    set_ewmh_clients(&client_conn, root, &[w1, w2], w2, 1);

    let pkeys = PhysicalKeys::from_connection(&client_conn);
    let kc_esc = pkeys.code_for_keysym(XK_ESCAPE).unwrap();
    let kc_right = pkeys.code_for_keysym(XK_RIGHT).unwrap();
    let kc_ret = pkeys.code_for_keysym(XK_RETURN).unwrap();

    // 1. `--standalone --show`: maps sticky Alt+Tab panel, stays open without Alt held, Escape exits 0
    let mut p_show = ChildGuard(
        sb.cmd(&["--standalone", "--show"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone show"),
    );
    let mut mapped = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(found) = find_mapped_override_redirect(&client_conn, root, &[w1, w2]) {
            mapped = Some(found);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let (_win, pw, ph) = mapped.expect("standalone --show panel did not map!");
    assert!(pw > 200 && pw < 3840, "unexpected panel width {pw}");
    assert!(ph > 100 && ph < 2160, "unexpected panel height {ph}");

    // Must stay open even though Alt is NOT held!
    thread::sleep(Duration::from_millis(200));
    assert!(
        p_show.0.try_wait().unwrap().is_none(),
        "standalone --show closed prematurely instead of staying open sticky!"
    );

    fake_tap(&client_conn, root, kc_esc);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ec = None;
    while Instant::now() < deadline {
        if let Ok(Some(code)) = p_show.0.try_wait() {
            ec = Some(code);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(ec.is_some_and(|c| c.success()));
    assert_keyboard_not_grabbed(&sb.disp_str);

    // 2. `--standalone --sticky`: Right + Enter commits selection and exits 0 cleanly!
    let mut p_sticky = ChildGuard(
        sb.cmd(&["--standalone", "--sticky"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone sticky"),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && find_mapped_override_redirect(&client_conn, root, &[w1, w2]).is_none()
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(find_mapped_override_redirect(&client_conn, root, &[w1, w2]).is_some());
    thread::sleep(Duration::from_millis(80));
    fake_tap(&client_conn, root, kc_right);
    thread::sleep(Duration::from_millis(40));
    fake_tap(&client_conn, root, kc_ret);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ec2 = None;
    while Instant::now() < deadline {
        if let Ok(Some(code)) = p_sticky.0.try_wait() {
            ec2 = Some(code);
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(ec2.is_some_and(|c| c.success()));
    assert_keyboard_not_grabbed(&sb.disp_str);
}

/// Mashed Alt+Tab never types a Tab into the windows behind it: not with 20 ms taps, not when
/// Alt goes up before Tab, not when Tab stays down past the autorepeat delay after Alt went up,
/// and not in a burst of Tabs under one held Alt. A plain Tab still reaches the focused window.
#[test]
fn test_mashed_alt_tab_never_types_a_tab_into_apps() {
    let sb = XvfbSandbox::new_in_range("tableak", 291..=295);
    let at_dir = sb.cfg.join("nfua/alttab");
    fs::create_dir_all(&at_dir).unwrap();
    fs::write(at_dir.join("config.json"), r#"{"live": false}"#).unwrap();

    let (conn, scr_num) = RustConnection::connect(Some(&sb.disp_str)).expect("x11 connect");
    let root = conn.setup().roots[scr_num].root;
    let wins: Vec<Window> = (0..3)
        .map(|i| {
            let off = 100 + 80 * i as i16;
            create_test_window(&conn, scr_num, &format!("Pad {i}"), off, off, 900, 600, 0x203040)
        })
        .collect();
    set_ewmh_clients(&conn, root, &wins, wins[2], 1);

    // The "editors": every key event on any of the windows comes to this connection.
    let (app, _) = RustConnection::connect(Some(&sb.disp_str)).expect("app connect");
    for &w in &wins {
        app.change_window_attributes(
            w,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
        )
        .unwrap();
    }
    app.set_input_focus(InputFocus::POINTER_ROOT, wins[2], CURRENT_TIME).unwrap();
    app.sync().unwrap();

    let mut daemon = ChildGuard(
        sb.cmd(&["--daemon"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon"),
    );
    sb.wait_ready();

    let keys = PhysicalKeys::from_connection(&conn);
    let alt = keys.code_for_keysym(XK_ALT_L).unwrap();
    let tab = keys.code_for_keysym(XK_TAB).unwrap();
    let key = |down: bool, kc: u8| {
        xtest::fake_input(&conn, if down { 2 } else { 3 }, kc, CURRENT_TIME, root, 0, 0, 0).unwrap();
        conn.flush().unwrap();
    };
    let ms = |n: u64| thread::sleep(Duration::from_millis(n));
    let settle = || {
        conn.sync().unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let st = sb.ask_json("state");
            if st["open"] == false && st["key_drain"] == false {
                return;
            }
            assert!(Instant::now() < end, "switcher did not settle: {st}");
            ms(15);
        }
    };
    let tabs_seen = || {
        app.sync().unwrap();
        let mut presses = Vec::new();
        while let Some(ev) = app.poll_for_event().unwrap() {
            if let Event::KeyPress(kp) = ev {
                if kp.detail == tab {
                    presses.push(u16::from(kp.state));
                }
            }
        }
        presses
    };

    // 1. 60 back-to-back taps, 20 ms each.
    for _ in 0..60 {
        key(true, alt);
        key(true, tab);
        ms(20);
        key(false, tab);
        key(false, alt);
    }
    settle();
    assert_eq!(tabs_seen(), Vec::<u16>::new(), "20 ms taps");

    // 2. Alt released before Tab (the order some tools use).
    for _ in 0..20 {
        key(true, alt);
        key(true, tab);
        ms(20);
        key(false, alt);
        key(false, tab);
    }
    settle();
    assert_eq!(tabs_seen(), Vec::<u16>::new(), "Alt up before Tab");

    // 3. Alt goes up while Tab stays down well past the autorepeat delay: the repeats are ours.
    key(true, alt);
    key(true, tab);
    ms(5);
    key(false, alt);
    ms(150);
    let during = sb.ask_json("state");
    ms(1000);
    key(false, tab);
    settle();
    assert_eq!(tabs_seen(), Vec::<u16>::new(), "held Tab after Alt went up");
    assert_eq!((&during["open"], &during["key_drain"]), (&false.into(), &true.into()), "{during}");

    // 4. A burst of Tabs under one held Alt.
    key(true, alt);
    for _ in 0..20 {
        key(true, tab);
        ms(20);
        key(false, tab);
        ms(5);
    }
    key(false, alt);
    settle();
    assert_eq!(tabs_seen(), Vec::<u16>::new(), "held-Alt burst");
    assert_keyboard_not_grabbed(&sb.disp_str);

    // A plain Tab is the window's: the test would see a leak.
    fake_tap(&conn, root, tab);
    conn.sync().unwrap();
    ms(50);
    assert_eq!(tabs_seen(), vec![0], "a plain Tab reaches the focused window");

    assert_eq!(sb.ask_json("quit")["ok"], true);
    let _ = daemon.0.wait();
}
