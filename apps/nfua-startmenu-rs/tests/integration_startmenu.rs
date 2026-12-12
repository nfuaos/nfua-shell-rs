use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static XVFB_PICK_LOCK: Mutex<()> = Mutex::new(());

use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, GrabMode, GrabStatus, MapState};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

struct TestEnv {
    tmp: PathBuf,
    display: String,
    xvfb: Child,
    children: Vec<Child>,
}

impl TestEnv {
    fn start(tag: &str) -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-test-startmenu-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("home/.config/nfua/shell")).unwrap();
        fs::create_dir_all(tmp.join("home/.config/nfua/frames")).unwrap();
        fs::create_dir_all(tmp.join("home/.local/share/applications")).unwrap();
        fs::create_dir_all(tmp.join("home/.local/share/icons/hicolor/48x48/apps")).unwrap();
        fs::create_dir_all(tmp.join("home/Documents")).unwrap();
        fs::create_dir_all(tmp.join("rt")).unwrap();
        // Private, so the app never falls back to the shared runtime dir.
        fs::set_permissions(tmp.join("rt"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();

        fs::write(
            tmp.join("home/.config/nfua/shell/theme.json"),
            r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
        )
        .unwrap();
        fs::write(
            tmp.join("home/.config/nfua/shell/fonts.json"),
            r#"{"smoothing":"off"}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("home/.config/nfua/frames/settings.json"),
            r#"{"corner_radius":8}"#,
        )
        .unwrap();
        fs::write(
            tmp.join("home/Documents/Нотатки_Київ.txt"),
            "Привіт Київ є і ї ґ\n",
        )
        .unwrap();

        let seed_apps = [
            ("nfua-explorer.desktop", "File Explorer", "folder", "System;"),
            ("nfua-settings.desktop", "Settings", "preferences-system", "Settings;"),
            ("nfua-games.desktop", "Game Library", "applications-games", "Game;"),
            ("nfua-calc.desktop", "Calculator", "accessories-calculator", "Utility;"),
            ("nfua-notepad.desktop", "Notepad", "accessories-text-editor", "Utility;"),
            ("nfua-paint.desktop", "Paint", "applications-graphics", "Graphics;"),
        ];
        for (fname, name, icon, cats) in seed_apps {
            fs::write(
                tmp.join("home/.local/share/applications").join(fname),
                format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon={icon}\nCategories={cats}\n"
                ),
            )
            .unwrap();
        }

        let _pick_guard = XVFB_PICK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut chosen = None;
        for d in 195..=299 {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                let child = Command::new("prlimit")
                    .args([
                        "--core=1:1",
                        "Xvfb",
                        &format!(":{d}"),
                        "-screen",
                        "0",
                        "3840x2160x24",
                        "-dpi",
                        "192",
                        "-noreset",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(mut ch) = child {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < deadline {
                        if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if ok {
                        chosen = Some((format!(":{d}"), ch));
                        break;
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        let (display, xvfb) = chosen.expect("failed to start private Xvfb :195..:299");
        Self {
            tmp,
            display,
            xvfb,
            children: Vec::new(),
        }
    }

    fn base_cmd(&self, bin: &str) -> Command {
        let mut c = Command::new("prlimit");
        c.args(["--core=1:1", bin])
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
            )
            .env("DISPLAY", &self.display)
            .env("HOME", self.tmp.join("home"))
            .env("XDG_CONFIG_HOME", self.tmp.join("home/.config"))
            .env("XDG_DATA_HOME", self.tmp.join("home/.local/share"))
            .env("XDG_CACHE_HOME", self.tmp.join("home/.cache"))
            .env("XDG_RUNTIME_DIR", self.tmp.join("rt"))
            .env("USER", "nfua")
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
            .env("NFUA_STARTMENU_DRYRUN", "1")
            .env("NFUA_STARTMENU_TEST", "1")
            .env("NFUA_LOCK_STATE", "unlocked")
            .env("NFUA_STARTMENU_ONLY_USER_APPS", "1")
            .env("NFUA_STARTMENU_SERVER", self.tmp.join("rt/sm.sock"))
            .env("NFUA_SEARCH_SOCKET", self.tmp.join("rt/searchd.sock"));
        c
    }

    fn sock(&self) -> PathBuf {
        self.tmp.join("rt/sm.sock")
    }

    fn status(&self, bin: &str) -> Value {
        let out = self.base_cmd(bin).arg("--status").output().unwrap();
        assert!(out.status.success(), "--status failed");
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for ch in self.children.iter_mut().rev() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        // Send SIGTERM to Xvfb first so it cleanly removes /tmp/.X<d>-lock & socket
        unsafe {
            libc::kill(self.xvfb.id() as libc::pid_t, libc::SIGTERM);
        }
        let dl = Instant::now() + Duration::from_millis(800);
        while Instant::now() < dl {
            if self.xvfb.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.xvfb.try_wait().ok().flatten().is_none() {
            let _ = self.xvfb.kill();
            let _ = self.xvfb.wait();
        }
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn ask_sock(sock: &Path, line: &str) -> String {
    let mut s = UnixStream::connect(sock).expect("connect socket");
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    writeln!(s, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    out.trim().to_string()
}

fn write_tiny_png(path: &Path) {
    let file = fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(file, 4, 4);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().unwrap();
    let px = [0x00, 0xaa, 0xff, 0xff].repeat(16);
    w.write_image_data(&px).unwrap();
}

fn xtest_click(conn: &RustConnection, x: i16, y: i16, btn: u8) {
    conn.xtest_fake_input(6, 0, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(4, btn, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    conn.xtest_fake_input(5, btn, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(45));
}

fn xtest_key(conn: &RustConnection, kc: u8) {
    conn.xtest_fake_input(2, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(18));
    conn.xtest_fake_input(3, kc, 0, x11rb::NONE, 0, 0, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
}

fn keycode_for_sym(conn: &RustConnection, sym: u32) -> u8 {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc - min_kc + 1;
    let rep = conn.get_keyboard_mapping(min_kc, count).unwrap().reply().unwrap();
    let per = rep.keysyms_per_keycode as usize;
    for i in 0..count as usize {
        if rep.keysyms.get(i * per).copied() == Some(sym) {
            return min_kc + i as u8;
        }
    }
    panic!("keysym {sym:#x} not found in Xvfb keymap");
}

/// One `/proc/<pid>/status` memory line (`VmRSS`, `RssAnon`, `RssShmem`, ...) in MB.
fn status_mb(pid: u32, key: &str) -> f64 {
    let raw = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    for ln in raw.lines() {
        if let Some(rest) = ln.strip_prefix(key).and_then(|r| r.strip_prefix(':')) {
            let kb: f64 = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0);
            return kb / 1024.0;
        }
    }
    panic!("{key} missing from /proc/{pid}/status");
}

#[derive(Debug, Clone, Copy)]
struct Mem {
    rss: f64,
    anon: f64,
    shmem: f64,
}

fn read_mem(pid: u32) -> Mem {
    Mem {
        rss: status_mb(pid, "VmRSS"),
        anon: status_mb(pid, "RssAnon"),
        shmem: status_mb(pid, "RssShmem"),
    }
}

#[test]
fn test_startmenu_classic_modern_r17_xtest_folders_search_and_raii_ungrab() {
    let mut env = TestEnv::start("full");
    let sm_bin = env!("CARGO_BIN_EXE_nfua-startmenu-rs");

    let child = env
        .base_cmd(sm_bin)
        .arg("--daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-startmenu-rs");
    let daemon_pid = child.id();
    env.children.push(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if env.sock().exists() && ask_sock(&env.sock(), "PING") == "PONG" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    // Warm baseline: one open + hide loads the text engine, cursors and the Classic icons
    // that stay resident by design, so later growth is measured against a hidden, warmed menu.
    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(ask_sock(&env.sock(), "HIDE"), "OK");
    std::thread::sleep(Duration::from_millis(120));
    let warm = read_mem(daemon_pid);

    // 1. R17 Zero-Delay App & Icon Reload while hidden!
    write_tiny_png(&env.tmp.join("home/.local/share/icons/hicolor/48x48/apps/fresh-app.png"));
    fs::write(
        env.tmp.join("home/.local/share/applications/fresh-app.desktop"),
        "[Desktop Entry]\nType=Application\nName=Fresh App Київ\nExec=true\nIcon=fresh-app\nCategories=Development;\n",
    )
    .unwrap();

    let mut saw_fresh = false;
    for _ in 0..40 {
        if ask_sock(&env.sock(), "LIST_APPS").contains("fresh-app.desktop") {
            saw_fresh = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_fresh, "R17 failed: new .desktop app not picked up via inotify while hidden");

    // 2. CLI contract: --keys, --pin, --is-pinned, --unpin, --reload
    let keys_out = env.base_cmd(sm_bin).arg("--keys").output().unwrap();
    assert!(keys_out.status.success());
    let keys_s = String::from_utf8_lossy(&keys_out.stdout);
    assert!(keys_s.contains("layout"));
    assert!(keys_s.contains("size_preset"));
    assert!(keys_s.contains("modern_show_recent"));

    assert!(env.base_cmd(sm_bin).args(["--pin", "fresh-app.desktop"]).status().unwrap().success());
    assert!(env.base_cmd(sm_bin).args(["--is-pinned", "fresh-app.desktop"]).status().unwrap().success());
    assert!(env.base_cmd(sm_bin).args(["--unpin", "fresh-app.desktop"]).status().unwrap().success());
    assert!(!env.base_cmd(sm_bin).args(["--is-pinned", "fresh-app.desktop"]).status().unwrap().success());
    assert!(env.base_cmd(sm_bin).arg("--reload").status().unwrap().success());

    // 3. Show Classic 2-Column & live X11 xtest click on "All Programs" -> "Back"
    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(60));
    let st = env.status(sm_bin);
    assert_eq!(st["open"], true);
    assert_eq!(st["layout"], "classic");
    assert_eq!(st["page"], "home");
    assert!(st["catalog_reloads"].as_u64().unwrap_or(0) >= 1);
    let rect = st["rect"].as_array().unwrap();
    let rx = rect[0].as_i64().unwrap() as i16;
    let ry = rect[1].as_i64().unwrap() as i16;
    let rw = rect[2].as_i64().unwrap() as i16;
    let rh = rect[3].as_i64().unwrap() as i16;
    // Exact 407x490 @ 200% = 814x980!
    assert_eq!((rw, rh), (814, 980));

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    // Click "All Programs" row (logical x=80, y=422 -> physical x=160, y=844 inside window)
    xtest_click(&conn, rx + 160, ry + 844, 1);
    let st_all = env.status(sm_bin);
    assert_eq!(st_all["page"], "all_programs", "xtest click on All Programs must switch page");

    // Click "Back" at the same row
    xtest_click(&conn, rx + 160, ry + 844, 1);
    let st_back = env.status(sm_bin);
    assert_eq!(st_back["page"], "home", "xtest click on Back must return to Home");

    // 4. Live X11 xtest typing for instant search + Escape clear + Escape hide
    for ch in *b"calc" {
        let kc = keycode_for_sym(&conn, ch as u32);
        xtest_key(&conn, kc);
    }
    let st_typed = env.status(sm_bin);
    assert_eq!(st_typed["page"], "search");
    assert_eq!(st_typed["search_query"], "calc");
    assert!(st_typed["search_hits"].as_u64().unwrap_or(0) >= 1);

    // First Escape clears search query & returns to Home
    let esc_kc = keycode_for_sym(&conn, 0xff1b);
    xtest_key(&conn, esc_kc);
    let st_cleared = env.status(sm_bin);
    assert_eq!(st_cleared["open"], true);
    assert_eq!(st_cleared["page"], "home");
    assert_eq!(st_cleared["search_query"], "");

    // Second Escape closes Start Menu cleanly!
    xtest_key(&conn, esc_kc);
    std::thread::sleep(Duration::from_millis(60));
    let st_closed = env.status(sm_bin);
    assert_eq!(st_closed["open"], false);

    // 5. Live Latin + Ukrainian search over Unix socket to searchd
    let searchd_sock = env.tmp.join("rt/searchd.sock");
    let _ = fs::remove_file(&searchd_sock);
    let listener = std::os::unix::net::UnixListener::bind(&searchd_sock).unwrap();
    let searchd_thread = std::thread::spawn(move || {
        for mut s in listener.incoming().take(2).flatten() {
            let mut line = String::new();
            let mut br = BufReader::new(s.try_clone().unwrap());
            if br.read_line(&mut line).is_ok() {
                let resp = r#"{"ok":true,"results":[{"kind":"file","title":"Нотатки Київ є і ї ґ.txt","subtitle":"Documents","path":"/tmp/notes.txt","icon":"text-x-generic"}]}"#;
                let _ = writeln!(s, "{resp}");
            }
        }
    });
    assert_eq!(ask_sock(&env.sock(), "SEARCH Київ"), "OK");
    let st_s = env.status(sm_bin);
    assert_eq!(st_s["page"], "search");
    assert_eq!(st_s["search_from_searchd"], true);
    assert!(st_s["search_hits"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(ask_sock(&env.sock(), "SEARCH notes"), "OK");
    let st_en = env.status(sm_bin);
    assert_eq!(st_en["search_from_searchd"], true);
    let _ = searchd_thread.join();

    // 6. Beta 1.3 R36 Modern Grid + 2x2 Pinned Folders + Full-grid toggle via xtest!
    assert!(env.base_cmd(sm_bin).args(["--set", "layout", "modern"]).status().unwrap().success());
    assert!(env
        .base_cmd(sm_bin)
        .args([
            "--set",
            "pinned_folders",
            r#"[{"id":"folder-1","name":"Utilities","apps":["nfua-calc.desktop","nfua-notepad.desktop"]}]"#
        ])
        .status()
        .unwrap()
        .success());
    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(60));
    let st_mod = env.status(sm_bin);
    assert_eq!(st_mod["layout"], "modern");
    assert_eq!(st_mod["pinned_folders_count"], 1);
    let mrect = st_mod["rect"].as_array().unwrap();
    let mx = mrect[0].as_i64().unwrap() as i16;
    let my = mrect[1].as_i64().unwrap() as i16;
    let mw = mrect[2].as_i64().unwrap() as i16;
    let mh = mrect[3].as_i64().unwrap() as i16;
    // Exact 620x640 @ 200% = 1240x1280!
    assert_eq!((mw, mh), (1240, 1280));

    // Open folder via IPC + close via Escape xtest
    assert_eq!(ask_sock(&env.sock(), "FOLDER_OPEN folder-1"), "OK");
    let st_fld = env.status(sm_bin);
    assert_eq!(st_fld["open_folder"], "folder-1");
    xtest_key(&conn, esc_kc);
    let st_fld_closed = env.status(sm_bin);
    assert!(st_fld_closed["open_folder"].is_null());

    // Toggle Full-grid live via --set modern_show_recent=false & verify
    assert!(env
        .base_cmd(sm_bin)
        .args(["--set", "modern_show_recent", "false"])
        .status()
        .unwrap()
        .success());
    let st_fg = env.status(sm_bin);
    assert_eq!(st_fg["modern_show_recent"], false);

    // Send 3 rapid scroll wheel events via xtest (WheelCoalescer must handle cleanly)
    for _ in 0..3 {
        conn.xtest_fake_input(4, 5, 0, x11rb::NONE, mx + mw / 2, my + mh / 2, 0).unwrap();
        conn.xtest_fake_input(5, 5, 0, x11rb::NONE, mx + mw / 2, my + mh / 2, 0).unwrap();
    }
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(40));

    let open = read_mem(daemon_pid);

    // 7. Hide & prove RAII keyboard + pointer ungrab + SHM buffer dropped on hide!
    assert_eq!(ask_sock(&env.sock(), "HIDE"), "OK");
    std::thread::sleep(Duration::from_millis(80));
    let reply = conn
        .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        reply.status,
        GrabStatus::SUCCESS,
        "keyboard grab leaked after startmenu hide!"
    );
    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
    let ptr_reply = conn
        .grab_pointer(
            false,
            root,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        ptr_reply.status,
        GrabStatus::SUCCESS,
        "pointer grab leaked after startmenu hide!"
    );
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = conn.flush();

    let idle = read_mem(daemon_pid);
    eprintln!("startmenu memory MB: warm={warm:?} open={open:?} idle={idle:?}");
    // The menu's pixels live in MIT-SHM (SysV) segments, counted in RssShmem: hiding must
    // detach them all, back to the warmed hidden level.
    assert!(
        idle.rss < open.rss && idle.shmem < open.shmem,
        "ShmSurface::release did not reclaim memory on hide (open={open:?}, idle={idle:?})"
    );
    assert!(
        idle.shmem <= warm.shmem + 0.5,
        "SHM still attached after hide (warm={:.2} MB, idle={:.2} MB)",
        warm.shmem,
        idle.shmem
    );
    // Heap growth across the whole session (Modern layout with its larger icon set at 2x,
    // folders, search, a catalog reload) after hide trims the heap. Code pages of the debug
    // binary and mapped fonts are file-backed and excluded, so this does not creep as features
    // are added. Measured ~0.3 MB; one 2x menu frame is ~6 MB of pixels, so 4 MB still catches
    // a frame buffer kept on the heap after hide.
    let grown = idle.anon - warm.anon;
    assert!(
        grown < 4.0,
        "hidden heap grew {grown:.2} MB over the warmed baseline (warm={warm:?}, idle={idle:?})"
    );

    // 8. Standalone --shot check
    let shot = env.tmp.join("standalone.png");
    let st_out = env
        .base_cmd(sm_bin)
        .args(["--standalone", "--dry-run", "--shot", shot.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(st_out.status.success());
    assert!(shot.is_file() && fs::metadata(&shot).unwrap().len() > 1000);

    // 9. Clean quit
    assert!(env.base_cmd(sm_bin).arg("--quit").status().unwrap().success());
}

fn find_mapped_popup_rect(conn: &RustConnection, root: u32) -> Option<(u32, i16, i16, u16, u16)> {
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    for &w in tree.children.iter().rev() {
        let Ok(Ok(attrs)) = conn.get_window_attributes(w).map(|c| c.reply()) else {
            continue;
        };
        if attrs.map_state == MapState::VIEWABLE && attrs.override_redirect {
            if let Ok(Ok(g)) = conn.get_geometry(w).map(|c| c.reply()) {
                if g.width >= 300 && g.height >= 300 {
                    return Some((w, g.x, g.y, g.width, g.height));
                }
            }
        }
    }
    None
}

fn assert_no_leaked_grabs(conn: &RustConnection, root: u32, ctx: &str) {
    let kb = conn
        .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        kb.status,
        GrabStatus::SUCCESS,
        "keyboard grab leaked ({ctx})"
    );
    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);

    let ptr = conn
        .grab_pointer(
            false,
            root,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        ptr.status,
        GrabStatus::SUCCESS,
        "pointer grab leaked ({ctx})"
    );
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

#[test]
fn test_startmenu_standalone_interactive_grace_grab_retry_and_escape() {
    let env = TestEnv::start("standalone");
    let sm_bin = env!("CARGO_BIN_EXE_nfua-startmenu-rs");
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    // Seed a sentinel production state file to verify --standalone NEVER touches it!
    let state_file = env.tmp.join("rt/nfua-startmenu.state");
    fs::write(&state_file, "closed\n").unwrap();

    // --- PART A: Classic --standalone (without --shot) with transient AlreadyGrabbed,
    // 200 ms launch grace window, >500 ms stay-open, XTest typing/navigation, Escape exit ---

    // Hold a transient pointer grab on root (simulating Desktop icon double-click!)
    let pre_grab = conn
        .grab_pointer(
            false,
            root,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(pre_grab.status, GrabStatus::SUCCESS);
    let _ = conn.flush();

    let launched = Instant::now();
    let mut child = env
        .base_cmd(sm_bin)
        .args(["--standalone", "--dry-run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-startmenu-rs --standalone");

    // Hold transient pointer grab for 90 ms while Start Menu launches & maps
    std::thread::sleep(Duration::from_millis(90));
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = conn.flush();

    // Verify mapped popup window appeared and did NOT vanish on launch!
    let mut popup_rect = None;
    let map_dl = Instant::now() + Duration::from_secs(2);
    while Instant::now() < map_dl {
        if let Some(r) = find_mapped_popup_rect(&conn, root) {
            popup_rect = Some(r);
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let (_win, _wx, _wy, ww, wh) = popup_rect.expect("--standalone popup window never mapped");
    assert_eq!((ww, wh), (814, 980), "Classic 407x490 @ 200% must be 814x980");

    // Immediately fire an outside click DURING the 200 ms launch grace window
    // (simulating Desktop double-click stray click/release): MUST NOT dismiss!
    if launched.elapsed() < Duration::from_millis(150) {
        xtest_click(&conn, 3400, 120, 1);
    }

    // Wait until >550 ms total elapsed since spawn -> MUST still be open rock-solid!
    while launched.elapsed() < Duration::from_millis(560) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "nfua-startmenu-rs --standalone vanished before 560 ms!"
    );

    // Verify Start Menu successfully retried and acquired BOTH keyboard AND pointer grabs!
    let kb_check = conn
        .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    if kb_check.status == GrabStatus::SUCCESS {
        let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        panic!("expected --standalone to hold active keyboard grab");
    }
    let ptr_check = conn
        .grab_pointer(
            false,
            root,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap();
    if ptr_check.status == GrabStatus::SUCCESS {
        let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
        panic!("expected --standalone to retry & hold active pointer grab after transient AlreadyGrabbed");
    }

    // Live XTest typing ("calc") + Down navigation -> must stay open!
    for ch in *b"calc" {
        let kc = keycode_for_sym(&conn, ch as u32);
        xtest_key(&conn, kc);
    }
    let down_kc = keycode_for_sym(&conn, 0xff54);
    xtest_key(&conn, down_kc);
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        child.try_wait().unwrap().is_none(),
        "--standalone exited unexpectedly while typing/navigating"
    );

    // First Escape clears search query (stays open!)
    let esc_kc = keycode_for_sym(&conn, 0xff1b);
    xtest_key(&conn, esc_kc);
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        child.try_wait().unwrap().is_none(),
        "first Escape should only clear search query, not exit"
    );

    // Second Escape closes Start Menu cleanly with exit code 0!
    xtest_key(&conn, esc_kc);
    let exit_dl = Instant::now() + Duration::from_secs(2);
    let mut status = None;
    while Instant::now() < exit_dl {
        if let Some(st) = child.try_wait().unwrap() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("--standalone did not exit on Escape");
    }
    assert!(
        status.unwrap().success(),
        "--standalone must exit 0 on Escape"
    );
    assert_no_leaked_grabs(&conn, root, "after Classic --standalone Escape exit");
    assert_eq!(
        fs::read_to_string(&state_file).unwrap(),
        "closed\n",
        "--standalone must never clobber production nfua-startmenu.state"
    );
    assert!(
        !env.sock().exists(),
        "--standalone must never create production Unix socket"
    );

    // --- PART B: Modern R36 --standalone --layout modern + click-outside after 200 ms grace ---
    let mut mod_child = env
        .base_cmd(sm_bin)
        .args(["--standalone", "--dry-run", "--layout", "modern"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-startmenu-rs --standalone --layout modern");

    let mod_dl = Instant::now() + Duration::from_secs(2);
    let mut mod_rect = None;
    while Instant::now() < mod_dl {
        if let Some(r) = find_mapped_popup_rect(&conn, root) {
            mod_rect = Some(r);
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let (_mw_id, _mx, _my, mw, mh) = mod_rect.expect("Modern --standalone popup never mapped");
    assert_eq!(
        (mw, mh),
        (1240, 1280),
        "Modern 620x640 @ 200% must be 1240x1280"
    );

    // Wait past 200 ms launch grace window, verify still open, then click outside -> clean exit 0!
    std::thread::sleep(Duration::from_millis(280));
    assert!(
        mod_child.try_wait().unwrap().is_none(),
        "Modern --standalone vanished prematurely"
    );

    xtest_click(&conn, 3500, 120, 1);
    let mod_exit_dl = Instant::now() + Duration::from_secs(2);
    let mut mod_status = None;
    while Instant::now() < mod_exit_dl {
        if let Some(st) = mod_child.try_wait().unwrap() {
            mod_status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if mod_status.is_none() {
        let _ = mod_child.kill();
        let _ = mod_child.wait();
        panic!("Modern --standalone did not exit on outside click after grace window");
    }
    assert!(
        mod_status.unwrap().success(),
        "Modern --standalone must exit 0 on outside click"
    );
    assert_no_leaked_grabs(&conn, root, "after Modern --standalone outside click exit");
}

fn xtest_move(conn: &RustConnection, x: i16, y: i16) {
    conn.xtest_fake_input(6, 0, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
}

#[test]
fn test_startmenu_hover_flyouts_end_to_end() {
    let sm_bin = env!("CARGO_BIN_EXE_nfua-startmenu-rs");
    let mut env = TestEnv::start("hover-flyouts");

    let daemon = env
        .base_cmd(sm_bin)
        .arg("--daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-startmenu-rs --daemon");
    env.children.push(daemon);

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if env.sock().exists() && ask_sock(&env.sock(), "PING") == "PONG" {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    // Open Classic Start Menu
    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(80));
    let st = env.status(sm_bin);
    assert_eq!(st["open"], true);
    assert_eq!(st["layout"], "classic");
    assert_eq!(st["page"], "home");
    let rect = st["rect"].as_array().unwrap();
    let rx = rect[0].as_i64().unwrap() as i16;
    let ry = rect[1].as_i64().unwrap() as i16;
    let rw = rect[2].as_i64().unwrap() as i16;

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    // 1. Hover over `All Programs ▸` (NO click!) -> switches to all_programs after hover_ms (50 ms)
    xtest_move(&conn, rx + 160, ry + 844);
    std::thread::sleep(Duration::from_millis(120));
    let st_all = env.status(sm_bin);
    assert_eq!(
        st_all["page"], "all_programs",
        "hovering All Programs for > hover_ms must switch to all_programs"
    );

    // 2. Hover over first category folder row in All Programs -> opens folder flyout!
    xtest_move(&conn, rx + 160, ry + 32);
    std::thread::sleep(Duration::from_millis(120));
    let st_folder = env.status(sm_bin);
    let fld_name = st_folder["open_flyout"].as_str().unwrap_or("");
    assert!(
        fld_name.starts_with("folder:"),
        "hovering All Programs category must open folder flyout, got: {st_folder}"
    );

    // 3. Hover back over `◂ Back` -> returns to Home and closes folder flyout!
    xtest_move(&conn, rx + 160, ry + 844);
    std::thread::sleep(Duration::from_millis(120));
    let st_home = env.status(sm_bin);
    assert_eq!(
        st_home["page"], "home",
        "hovering Back for > hover_ms must return to home"
    );
    assert!(st_home["open_flyout"].is_null());

    // 4. Hover over `Control Panel ▸` -> opens Control Panel flyout flush to right edge!
    xtest_move(&conn, rx + 660, ry + 508);
    std::thread::sleep(Duration::from_millis(120));
    let st_cp = env.status(sm_bin);
    assert_eq!(st_cp["open_flyout"], "control_panel");
    let frect = st_cp["flyout_rect"].as_array().unwrap();
    let fx = frect[0].as_i64().unwrap() as i16;
    let fy = frect[1].as_i64().unwrap() as i16;
    assert_eq!(
        fx,
        rx + rw,
        "Control Panel flyout must sit flush to right edge of Start Menu"
    );

    // 5. Move diagonally across Settings briefly (15 ms < 50 ms) into the open Control Panel flyout!
    xtest_move(&conn, rx + 780, ry + 572);
    std::thread::sleep(Duration::from_millis(15));
    xtest_move(&conn, fx + 80, fy + 80);
    std::thread::sleep(Duration::from_millis(90));
    let st_in_fly = env.status(sm_bin);
    assert_eq!(
        st_in_fly["open_flyout"], "control_panel",
        "moving diagonally into flyout must keep flyout alive"
    );
    assert!(
        st_in_fly["flyout_hovered"].is_u64(),
        "moving inside flyout must track hovered row: {st_in_fly}"
    );

    // 6. Move onto `Recent Items ▸` -> switches flyout cleanly to recent_items!
    xtest_move(&conn, rx + 660, ry + 372);
    std::thread::sleep(Duration::from_millis(120));
    let st_rec = env.status(sm_bin);
    assert_eq!(st_rec["open_flyout"], "recent_items");

    // 7. Move onto `Power ▸` split arrow -> switches flyout cleanly to power!
    xtest_move(&conn, rx + 712, ry + 934);
    std::thread::sleep(Duration::from_millis(120));
    let st_pwr = env.status(sm_bin);
    assert_eq!(st_pwr["open_flyout"], "power");

    // 8. Press Escape -> closes ONLY flyout, Start Menu remains open!
    let esc_kc = keycode_for_sym(&conn, 0xff1b);
    xtest_key(&conn, esc_kc);
    std::thread::sleep(Duration::from_millis(50));
    let st_esc = env.status(sm_bin);
    assert_eq!(st_esc["open"], true, "first Escape must keep Start Menu open");
    assert!(
        st_esc["open_flyout"].is_null(),
        "first Escape must close open flyout"
    );

    // 9. Re-open Control Panel flyout on hover, then move onto Settings (non-flyout row) -> dismisses!
    xtest_move(&conn, rx + 660, ry + 508);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(env.status(sm_bin)["open_flyout"], "control_panel");
    xtest_move(&conn, rx + 660, ry + 572);
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        env.status(sm_bin)["open_flyout"].is_null(),
        "moving onto non-flyout row must dismiss flyout after hover_ms"
    );

    // 10. Open Power flyout on hover & click its first item -> executes action & closes BOTH!
    xtest_move(&conn, rx + 712, ry + 934);
    std::thread::sleep(Duration::from_millis(120));
    let st_pwr2 = env.status(sm_bin);
    assert_eq!(st_pwr2["open_flyout"], "power");
    let prect = st_pwr2["flyout_rect"].as_array().unwrap();
    let px = prect[0].as_i64().unwrap() as i16 + 60;
    let py = prect[1].as_i64().unwrap() as i16 + 30;
    xtest_click(&conn, px, py, 1);
    std::thread::sleep(Duration::from_millis(60));
    let st_done = env.status(sm_bin);
    assert_eq!(st_done["open"], false, "clicking flyout item must close Start Menu");
    assert!(st_done["open_flyout"].is_null());
    assert!(
        st_done["last_action"]
            .as_str()
            .unwrap_or("")
            .starts_with("power:"),
        "clicking power flyout item must execute power action, got: {st_done}"
    );

    assert_no_leaked_grabs(&conn, root, "after flyout item click & close");
    assert_eq!(ask_sock(&env.sock(), "QUIT"), "OK");
}

/// Over a fullscreen window the classic menu opens right above the Start button, centred over it or in the
/// corner as the taskbar is aligned, flush with the taskbar, on top, and marked for the window manager.
#[test]
fn test_classic_menu_sits_above_the_start_button_over_fullscreen() {
    let env = TestEnv::start("anchor");
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let scr = conn.setup().roots[screen_num].clone();
    let game = conn.generate_id().unwrap();
    conn.create_window(
        scr.root_depth,
        game,
        scr.root,
        0,
        0,
        3840,
        2160,
        0,
        x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
        scr.root_visual,
        &x11rb::protocol::xproto::CreateWindowAux::new().background_pixel(0x204060),
    )
    .unwrap();
    conn.map_window(game).unwrap();
    conn.flush().unwrap();
    let dir = env.tmp.join("rt/nfua/taskbar");
    fs::create_dir_all(&dir).unwrap();
    // 407 logical pixels wide at 200 %; the centred Start button's middle is at 1650.
    for (alignment, start_x, want_x) in [("center", 1596, 1650 - 407), ("left", 0, 0)] {
        fs::write(
            dir.join("geometry.json"),
            format!(
                r#"{{"edge":"bottom","alignment":"{alignment}","look":"modern","monitor":[0,0,3840,2160],
                "rect":[0,2040,3840,120],"shown_rect":[0,2040,3840,120],"workarea":[0,0,3840,2040],
                "parts":{{"start":[{start_x},2040,108,120]}}}}"#
            ),
        )
        .unwrap();

        let mut child = env
            .base_cmd(env!("CARGO_BIN_EXE_nfua-startmenu-rs"))
            .env("NFUA_TASKBAR_GEOMETRY_FILE", dir.join("geometry.json"))
            .args(["--standalone", "--dry-run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        let (win, x, y, w, h) = loop {
            if let Some(r) = find_mapped_popup_rect(&conn, scr.root) {
                break r;
            }
            assert!(Instant::now() < end, "the menu never appeared");
            std::thread::sleep(Duration::from_millis(15));
        };
        let tree = conn.query_tree(scr.root).unwrap().reply().unwrap();
        let mark = conn.intern_atom(false, b"_NFUA_SHELL_POPUP").unwrap().reply().unwrap().atom;
        let marked = conn
            .get_property(false, win, mark, x11rb::protocol::xproto::AtomEnum::CARDINAL, 0, 1)
            .unwrap()
            .reply()
            .unwrap();
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!((w, x, i32::from(y) + i32::from(h)), (814, want_x, 2040), "{alignment}");
        assert_eq!(tree.children.last(), Some(&win));
        assert_eq!(marked.value_len, 1);
        let end = Instant::now() + Duration::from_secs(3);
        while find_mapped_popup_rect(&conn, scr.root).is_some() {
            assert!(Instant::now() < end, "the menu stayed after its process ended");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

fn xtest_button_down(conn: &RustConnection, x: i16, y: i16, btn: u8) {
    conn.xtest_fake_input(6, 0, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    conn.xtest_fake_input(4, btn, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(25));
}

fn xtest_button_up(conn: &RustConnection, x: i16, y: i16, btn: u8) {
    conn.xtest_fake_input(6, 0, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    conn.xtest_fake_input(5, btn, 0, x11rb::NONE, x, y, 0).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(45));
}

#[test]
fn test_startmenu_mouse_up_launch_and_classic_pin_drag_reorder() {
    let sm_bin = env!("CARGO_BIN_EXE_nfua-startmenu-rs");
    let mut env = TestEnv::start("pin-drag");

    // Seed config with 3 pinned apps in Classic layout
    let sm_cfg_dir = env.tmp.join("home/.config/nfua/startmenu");
    fs::create_dir_all(&sm_cfg_dir).unwrap();
    let sm_cfg_path = sm_cfg_dir.join("config.json");
    fs::write(
        &sm_cfg_path,
        r#"{"layout":"classic","pinned":["nfua-explorer.desktop","nfua-games.desktop","nfua-calc.desktop"]}"#,
    )
    .unwrap();

    let daemon = env
        .base_cmd(sm_bin)
        .arg("--daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-startmenu-rs --daemon");
    env.children.push(daemon);

    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if env.sock().exists() && ask_sock(&env.sock(), "PING") == "PONG" {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(80));
    let st = env.status(sm_bin);
    assert_eq!(st["open"], true);
    assert_eq!(st["layout"], "classic");
    assert_eq!(
        st["pinned"],
        serde_json::json!(["nfua-explorer.desktop", "nfua-games.desktop", "nfua-calc.desktop"])
    );
    let rect = st["rect"].as_array().unwrap();
    let rx = rect[0].as_i64().unwrap() as i16;
    let ry = rect[1].as_i64().unwrap() as i16;
    // At 200% scale: list_y = 10, row_height = 32 -> 64 physical px per row.
    // Row 0 center: y = 10 + 32 = 42; Row 1 center: 106; Row 2 center: 170; below Row 2: 200.
    let row0_y = ry + 42;
    let row1_y = ry + 106;
    let below_row2_y = ry + 196;
    let list_cx = rx + 160;

    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;

    // 1. ButtonPress alone on Pinned row 0 MUST NOT launch or close Start Menu!
    xtest_button_down(&conn, list_cx, row0_y, 1);
    std::thread::sleep(Duration::from_millis(50));
    let st_down = env.status(sm_bin);
    assert_eq!(st_down["open"], true, "mouse-down must NOT launch or close Start Menu");
    assert_eq!(st_down["last_action"], "", "mouse-down must NOT trigger launch action");

    // Drag sideways onto right pane (out of valid pinned drop zone) and release -> cancels cleanly!
    xtest_move(&conn, rx + 650, row0_y);
    std::thread::sleep(Duration::from_millis(30));
    xtest_button_up(&conn, rx + 650, row0_y, 1);
    let st_cancel = env.status(sm_bin);
    assert_eq!(st_cancel["open"], true, "out-of-pane drag release must keep menu open");
    assert_eq!(st_cancel["last_action"], "");
    assert_eq!(
        st_cancel["pinned"],
        serde_json::json!(["nfua-explorer.desktop", "nfua-games.desktop", "nfua-calc.desktop"])
    );

    // 2. Press on Pinned row 0 (nfua-explorer), drag below row 2 (nfua-calc), release -> reorders & persists!
    xtest_button_down(&conn, list_cx, row0_y, 1);
    for step_y in [row0_y + 24, row1_y, below_row2_y] {
        xtest_move(&conn, list_cx, step_y);
        std::thread::sleep(Duration::from_millis(20));
    }
    xtest_button_up(&conn, list_cx, below_row2_y, 1);

    let st_reordered = env.status(sm_bin);
    assert_eq!(st_reordered["open"], true, "drag reorder must keep Start Menu open");
    assert_eq!(
        st_reordered["pinned"],
        serde_json::json!(["nfua-games.desktop", "nfua-calc.desktop", "nfua-explorer.desktop"]),
        "drag reorder must move row 0 to bottom of pinned list"
    );
    assert_eq!(st_reordered["last_action"], "reorder_pin:nfua-explorer.desktop");

    // Verify immediate persistence on disk AND across HIDE + SHOW!
    let disk_cfg: Value = serde_json::from_str(&fs::read_to_string(&sm_cfg_path).unwrap()).unwrap();
    assert_eq!(
        disk_cfg["pinned"],
        serde_json::json!(["nfua-games.desktop", "nfua-calc.desktop", "nfua-explorer.desktop"]),
        "reordered pinned list must persist to config.json immediately"
    );
    assert_eq!(ask_sock(&env.sock(), "HIDE"), "OK");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    std::thread::sleep(Duration::from_millis(70));
    let st_reopened = env.status(sm_bin);
    assert_eq!(
        st_reopened["pinned"],
        serde_json::json!(["nfua-games.desktop", "nfua-calc.desktop", "nfua-explorer.desktop"])
    );

    // 3. Drag row 0 (nfua-games) + press Escape mid-drag + release -> cancels drag, keeps order, stays open!
    let esc_kc = keycode_for_sym(&conn, 0xff1b);
    xtest_button_down(&conn, list_cx, row0_y, 1);
    xtest_move(&conn, list_cx, below_row2_y);
    std::thread::sleep(Duration::from_millis(25));
    xtest_key(&conn, esc_kc);
    std::thread::sleep(Duration::from_millis(25));
    xtest_button_up(&conn, list_cx, below_row2_y, 1);
    let st_esc = env.status(sm_bin);
    assert_eq!(st_esc["open"], true, "Escape during drag must only cancel drag, not close menu");
    assert_eq!(
        st_esc["pinned"],
        serde_json::json!(["nfua-games.desktop", "nfua-calc.desktop", "nfua-explorer.desktop"]),
        "Escape during drag must preserve original pinned order"
    );

    // 4. Plain click (press + release on same row without drag) on row 0 launches nfua-games.desktop!
    xtest_click(&conn, list_cx, row0_y, 1);
    std::thread::sleep(Duration::from_millis(60));
    let st_launched = env.status(sm_bin);
    assert_eq!(st_launched["open"], false, "mouse-up click on pinned app must launch and close menu");
    assert_eq!(st_launched["last_action"], "launch:nfua-games.desktop");

    assert_no_leaked_grabs(&conn, root, "after mouse-up launch and pin drag reorder");
    assert_eq!(ask_sock(&env.sock(), "QUIT"), "OK");
}

fn read_png_pixel(path: &Path, x: u32, y: u32) -> (u8, u8, u8) {
    let f = fs::File::open(path).expect("open shot png");
    let dec = png::Decoder::new(std::io::BufReader::new(f));
    let mut rdr = dec.read_info().expect("read png info");
    let mut buf = vec![0u8; rdr.output_buffer_size()];
    let info = rdr.next_frame(&mut buf).expect("decode png");
    let off = ((y * info.width + x) * 4) as usize;
    (buf[off], buf[off + 1], buf[off + 2])
}

#[test]
fn test_startmenu_live_1click_theme_reload_classic_and_modern_without_restart() {
    use nfua_common_rs::themes_gallery::{apply_theme_to_config_dir, find_theme};

    let mut env = TestEnv::start("themes-live");
    let sm_bin = env!("CARGO_BIN_EXE_nfua-startmenu-rs");
    let cfg_root = env.tmp.join("home/.config/nfua");

    let child = env
        .base_cmd(sm_bin)
        .arg("--daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nfua-startmenu-rs");
    env.children.push(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if env.sock().exists() && ask_sock(&env.sock(), "PING") == "PONG" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ask_sock(&env.sock(), "PING"), "PONG");

    // 1. Open Classic 2-pane Start Menu while default dark theme is active
    assert_eq!(ask_sock(&env.sock(), "SHOW"), "OK");
    let shot_default = env.tmp.join("shot-default.png");
    assert_eq!(ask_sock(&env.sock(), &format!("SHOT {}", shot_default.display())), "OK");
    assert_eq!(read_png_pixel(&shot_default, 460, 40), (0x2b, 0x2b, 0x2b));
    assert_eq!(read_png_pixel(&shot_default, 760, 40), (0x22, 0x22, 0x22));

    // 2. Apply Warm Cream 1-click theme while Start Menu stays open -> live inotify reload!
    let warm = find_theme("warm-cream").unwrap();
    apply_theme_to_config_dir(warm, &cfg_root).unwrap();
    let mut reloaded_warm = false;
    for _ in 0..50 {
        let st = env.status(sm_bin);
        if st["theme"] == "light" && st["ui_style"] == "modern" {
            reloaded_warm = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(reloaded_warm, "shell/theme.json change must live-reload into running daemon");

    let shot_warm = env.tmp.join("shot-warm.png");
    assert_eq!(ask_sock(&env.sock(), &format!("SHOT {}", shot_warm.display())), "OK");
    assert_eq!(
        read_png_pixel(&shot_warm, 460, 40),
        warm.surface_bg,
        "Classic 2-pane Start Menu must immediately paint Warm Cream left_bg without restart"
    );
    assert_ne!(
        read_png_pixel(&shot_warm, 760, 40),
        (0xe6, 0xe6, 0xe6),
        "Classic 2-pane Start Menu right_bg must adopt Warm Cream without restart"
    );

    // 3. Apply Esports Stealth (dark + ui_style=classic) -> live inotify reload updates Classic + Modern!
    let stealth = find_theme("esports-stealth").unwrap();
    apply_theme_to_config_dir(stealth, &cfg_root).unwrap();
    let mut reloaded_stealth = false;
    for _ in 0..50 {
        let st = env.status(sm_bin);
        if st["theme"] == "dark" && st["ui_style"] == "classic" {
            reloaded_stealth = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(reloaded_stealth, "esports-stealth must live-reload into running daemon");

    let shot_stealth_classic = env.tmp.join("shot-stealth-classic.png");
    assert_eq!(
        ask_sock(&env.sock(), &format!("SHOT {}", shot_stealth_classic.display())),
        "OK"
    );
    assert_eq!(
        read_png_pixel(&shot_stealth_classic, 460, 40),
        stealth.card_bg,
        "Classic 2-pane Start Menu must immediately paint Esports Stealth left_bg"
    );
    assert_eq!(
        read_png_pixel(&shot_stealth_classic, 760, 40),
        stealth.surface_bg,
        "Classic 2-pane Start Menu must immediately paint Esports Stealth right_bg"
    );

    // Switch layout to Modern live and verify Esports Stealth modern colors too
    assert!(
        ask_sock(&env.sock(), r#"SET layout "modern""#).starts_with("OK"),
        "SET layout modern must succeed"
    );
    let shot_stealth_modern = env.tmp.join("shot-stealth-modern.png");
    assert_eq!(
        ask_sock(&env.sock(), &format!("SHOT {}", shot_stealth_modern.display())),
        "OK"
    );
    assert_eq!(
        read_png_pixel(&shot_stealth_modern, 16, 80),
        stealth.surface_bg,
        "Modern Start Menu canvas must paint Esports Stealth even when ui_style=classic"
    );
    assert_eq!(
        read_png_pixel(&shot_stealth_modern, 600, 46),
        stealth.card_bg,
        "Modern Start Menu search card must paint Esports Stealth even when ui_style=classic"
    );

    assert_eq!(ask_sock(&env.sock(), "QUIT"), "OK");
}
