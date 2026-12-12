//! The daemon stays responsive while a copy is read, records nothing from excluded owners
//! whichever window has the focus, leaves the mouse alone during games and takes over a new
//! scale on every open. Hidden Xvfb and a private daemon only.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::peer::Peer;
use common::HiddenXvfb;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::{xtest, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const SPEC_ENV: &str = "NFUA_TEST_CLIP_WORKER_SOURCE";

/// Not a test of its own: the body of the source process, started by `Source::spawn`.
#[test]
#[ignore = "helper process of the other tests"]
fn worker_source_child() {
    let Ok(dir) = std::env::var(SPEC_ENV) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let spec = fs::read_to_string(dir.join("spec")).unwrap();
    let mut offers = Vec::new();
    let mut mute = Vec::new();
    for (n, line) in spec.lines().enumerate() {
        match line.strip_prefix('!') {
            Some(m) => mute.push(m.to_string()),
            None => offers.push((line.to_string(), fs::read(dir.join(n.to_string())).unwrap())),
        }
    }
    let peer = Peer::connect(&std::env::var("DISPLAY").unwrap());
    peer.claim();
    fs::write(dir.join("ready"), peer.win.to_string()).unwrap();
    peer.serve(&offers, &mute, 64 << 10);
}

struct Source(Child);

impl Source {
    /// Copy `offers` from a new process. A target starting with `!` is advertised, never answered.
    fn spawn(env: &HiddenXvfb, tag: &str, offers: &[(&str, &[u8])]) -> Self {
        let dir = env.root.join(format!("source-{tag}"));
        fs::create_dir_all(&dir).unwrap();
        let names: Vec<&str> = offers.iter().map(|(t, _)| *t).collect();
        for (n, (_, data)) in offers.iter().enumerate() {
            fs::write(dir.join(n.to_string()), data).unwrap();
        }
        fs::write(dir.join("spec"), names.join("\n")).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["worker_source_child", "--exact", "--ignored", "--test-threads=1"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &env.home)
            .env("DISPLAY", &env.display)
            .env(SPEC_ENV, &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ready = dir.join("ready");
        wait_for("source claims CLIPBOARD", || ready.exists());
        Self(child)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let dl = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < dl, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn stats(env: &HiddenXvfb) -> Value {
    let AskResult::Reply(s) = ipc::ask(&env.sock(), "STATS", Duration::from_secs(5)) else {
        panic!("STATS failed");
    };
    serde_json::from_str(&s).unwrap()
}

fn num(env: &HiddenXvfb, key: &str) -> u64 {
    stats(env)[key].as_u64().unwrap()
}

fn set_prop_str(conn: &RustConnection, win: Window, prop: u32, kind: u32, v: &[u8]) {
    conn.change_property8(PropMode::REPLACE, win, prop, kind, v)
        .unwrap();
}

fn atom(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
}

fn bare_window(conn: &RustConnection, parent: Window) -> Window {
    let w = conn.generate_id().unwrap();
    conn.create_window(
        0,
        w,
        parent,
        -40,
        -40,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .unwrap()
    .check()
    .unwrap();
    w
}

/// A text owner in its own thread. `setup` builds the window tree and returns the window that
/// owns `CLIPBOARD`; the owner keeps serving until the handle is finished.
struct TextOwner {
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TextOwner {
    fn start(
        display: &str,
        text: &str,
        setup: impl FnOnce(&RustConnection, Window) -> Window + Send + 'static,
    ) -> Self {
        let display = display.to_string();
        let text = text.to_string();
        let done = Arc::new(AtomicBool::new(false));
        let done_bg = done.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let (conn, scr) = RustConnection::connect(Some(&display)).unwrap();
            let root = conn.setup().roots[scr].root;
            let owner = setup(&conn, root);
            conn.sync().unwrap();
            let mut clip = ClipboardManager::new(&conn).unwrap();
            clip.set_text(&conn, owner, text);
            conn.sync().unwrap();
            tx.send(()).unwrap();
            while !done_bg.load(Ordering::Relaxed) {
                while let Ok(Some(ev)) = conn.poll_for_event() {
                    if let Event::SelectionRequest(req) = ev {
                        clip.handle_selection_request(&conn, &req);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Self {
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for TextOwner {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Mark `win` as the focused window the way a window manager does.
fn focus(conn: &RustConnection, root: Window, win: Window) {
    let active = atom(conn, "_NET_ACTIVE_WINDOW");
    conn.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[win])
        .unwrap();
    conn.sync().unwrap();
}

fn classed_window(conn: &RustConnection, root: Window, class: &[u8]) -> Window {
    let w = bare_window(conn, root);
    set_prop_str(conn, w, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into(), class);
    w
}

fn write_config(env: &HiddenXvfb, json: &str) {
    fs::write(env.cfg.join("nfua/clipboard/clipboard.json"), json).unwrap();
}

#[test]
fn excluded_owner_is_found_by_the_selection_owner_not_the_focus() {
    let mut env = HiddenXvfb::start("worker-owner");
    write_config(&env, r#"{"position":"screen","excluded_apps":["keepassxc"]}"#);
    env.spawn_daemon();
    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[scr].root;

    // 1. A password manager copies with a hidden child window while an editor has the focus.
    let editor = classed_window(&conn, root, b"gedit\0Gedit\0");
    focus(&conn, root, editor);
    {
        let _owner = TextOwner::start(&env.display, "hunter2", |c, root| {
            let top = classed_window(c, root, b"keepassxc\0KeePassXC\0");
            bare_window(c, top)
        });
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(num(&env, "captures"), 0, "the excluded owner was recorded");
    }

    // 2. The other way round: the password manager has the focus, an editor copies.
    let keepass = classed_window(&conn, root, b"keepassxc\0KeePassXC\0");
    focus(&conn, root, keepass);
    {
        let _owner = TextOwner::start(&env.display, "plain words", |c, root| {
            let top = classed_window(c, root, b"gedit\0Gedit\0");
            // `WM_CLIENT_LEADER` points at the classed window, like GTK's hidden owners do.
            let w = bare_window(c, root);
            let leader = atom(c, "WM_CLIENT_LEADER");
            c.change_property32(PropMode::REPLACE, w, leader, AtomEnum::WINDOW, &[top])
                .unwrap();
            w
        });
        wait_for("editor copy recorded", || num(&env, "captures") == 1);
    }
    assert_eq!(num(&env, "items"), 1);
}

#[test]
fn owner_without_any_property_is_traced_to_its_process() {
    let mut env = HiddenXvfb::start("worker-xres");
    // No class, no `_NET_WM_PID`: the server names the client, here this test process.
    let comm = fs::read_to_string("/proc/self/comm").unwrap().trim().to_lowercase();
    write_config(&env, &format!(r#"{{"position":"screen","excluded_apps":["{comm}"]}}"#));
    env.spawn_daemon();
    {
        let _owner = TextOwner::start(&env.display, "anonymous", bare_window);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(num(&env, "captures"), 0, "owner traced through X-Resource was recorded");
    }
    // The same anonymous owner is recorded once the process is no longer listed.
    write_config(&env, r#"{"position":"screen","excluded_apps":["someone-else"]}"#);
    std::thread::sleep(Duration::from_millis(300));
    let _owner = TextOwner::start(&env.display, "anonymous", bare_window);
    wait_for("copy recorded after the list changed", || num(&env, "captures") == 1);
}

#[test]
fn win_v_and_ipc_answer_while_a_slow_copy_is_read() {
    let mut env = HiddenXvfb::start("worker-slow");
    env.spawn_daemon();
    // Two picture formats advertised and never delivered: the reader waits for each in turn.
    let _src = Source::spawn(&env, "slow", &[("!image/png", b""), ("!image/webp", b"")]);
    std::thread::sleep(Duration::from_millis(300));
    let t_read = Instant::now();
    let mut worst = Duration::ZERO;
    let mut shown = false;
    while t_read.elapsed() < Duration::from_millis(2500) {
        let t = Instant::now();
        let st = stats(&env);
        worst = worst.max(t.elapsed());
        if !shown {
            let t = Instant::now();
            assert_eq!(
                ipc::ask(&env.sock(), "SHOW", Duration::from_secs(5)),
                AskResult::Reply("OK".into())
            );
            worst = worst.max(t.elapsed());
            shown = true;
        } else {
            assert_eq!(st["visible"], Value::Bool(true));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(worst < Duration::from_millis(500), "the daemon stalled for {worst:?}");
    assert_eq!(num(&env, "captures"), 0);
    let _ = ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2));
}

fn primary_owner(conn: &RustConnection) -> Window {
    conn.get_selection_owner(AtomEnum::PRIMARY.into()).unwrap().reply().unwrap().owner
}

fn middle_click(conn: &RustConnection, root: Window) {
    for kind in [
        x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
        x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
    ] {
        xtest::fake_input(conn, kind, 2, 0, root, 10, 10, 0).unwrap();
    }
    conn.sync().unwrap();
}

fn write_atomic(path: &Path, body: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body).unwrap();
    fs::rename(&tmp, path).unwrap();
}

#[test]
fn middle_click_guard_sleeps_during_game_mode() {
    let mut env = HiddenXvfb::start("worker-game");
    fs::create_dir_all(env.cfg.join("gtk-3.0")).unwrap();
    fs::write(
        env.cfg.join("gtk-3.0/settings.ini"),
        "[Settings]\ngtk-enable-primary-paste=false\n",
    )
    .unwrap();
    env.spawn_daemon();
    let st = stats(&env);
    assert_eq!(st["block_primary_paste"], Value::Bool(true));
    assert_eq!(st["raw_buttons"], Value::Bool(true));
    assert_eq!(st["game_mode"], Value::Bool(false));

    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[scr].root;
    let holder = bare_window(&conn, root);
    let take_primary = || {
        conn.set_selection_owner(holder, AtomEnum::PRIMARY.into(), x11rb::CURRENT_TIME)
            .unwrap();
        conn.sync().unwrap();
        assert_eq!(primary_owner(&conn), holder);
    };

    // Outside games a middle click still clears PRIMARY, so nothing gets pasted.
    take_primary();
    middle_click(&conn, root);
    wait_for("PRIMARY cleared", || primary_owner(&conn) == x11rb::NONE);

    // Game Mode on: the raw button subscription is gone, clicks never reach the daemon.
    let gm = env.runtime.join("nfua/gamemode");
    fs::create_dir_all(&gm).unwrap();
    write_atomic(&gm.join("sched.json"), r#"{"on":true,"game_pids":[1]}"#);
    wait_for("raw buttons dropped", || stats(&env)["raw_buttons"] == Value::Bool(false));
    assert_eq!(stats(&env)["game_mode"], Value::Bool(true));
    take_primary();
    middle_click(&conn, root);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(primary_owner(&conn), holder, "the daemon acted on a click during a game");

    // Game Mode off again: protection is back.
    write_atomic(&gm.join("sched.json"), r#"{"on":false,"game_pids":[]}"#);
    wait_for("raw buttons back", || stats(&env)["raw_buttons"] == Value::Bool(true));
    middle_click(&conn, root);
    wait_for("PRIMARY cleared again", || primary_owner(&conn) == x11rb::NONE);
}

#[test]
fn flyout_takes_over_a_changed_scale_on_the_next_open() {
    let mut env = HiddenXvfb::start("worker-scale");
    env.spawn_daemon();
    for txt in ["one", "two", "three"] {
        assert_eq!(
            ipc::ask(&env.sock(), &format!("ADD\t{txt}"), Duration::from_secs(2)),
            AskResult::Reply("OK".into())
        );
    }
    let open = |env: &HiddenXvfb| -> Value {
        assert_eq!(
            ipc::ask(&env.sock(), "SHOW", Duration::from_secs(3)),
            AskResult::Reply("OK".into())
        );
        let st = stats(env);
        assert_eq!(ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2)), AskResult::Reply("OK".into()));
        st
    };
    // The harness has no scale.json: the toolkit variable (2x) decides.
    let a = open(&env);
    assert_eq!(a["scale"].as_f64(), Some(2.0));
    let w2 = a["geometry"][2].as_i64().unwrap();

    // The desktop scale changes to 150% while the daemon runs.
    fs::write(env.cfg.join("nfua/shell/scale.json"), r#"{"scale": 1.5}"#).unwrap();
    let b = open(&env);
    assert_eq!(b["scale"].as_f64(), Some(1.5));
    assert_eq!(b["rescales"].as_u64(), Some(a["rescales"].as_u64().unwrap() + 1));
    let w15 = b["geometry"][2].as_i64().unwrap();
    // Same logical width, edges rounded once: 1.5 / 2 of the 200% width, within a pixel.
    assert!((w15 * 4 - w2 * 3).abs() <= 4, "{w2} at 200% vs {w15} at 150%");

    // Unchanged scale: nothing is thrown away on open.
    let c = open(&env);
    assert_eq!(c["rescales"], b["rescales"]);
}
