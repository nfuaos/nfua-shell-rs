//! Manual-QA regressions for the marker editor (own test binary, so its 4K Xvfb
//! does not run in parallel with the `integration_snip` tests).
mod common;

use common::*;

/// Mapped top-level windows of `root` as `(window, x, y, w, h)`, stacking order bottom → top.
fn mapped_toplevels(conn: &RustConnection, root: Window) -> Vec<(Window, i32, i32, u32, u32)> {
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let mut out = Vec::new();
    for w in tree.children {
        let Ok(attr) = conn.get_window_attributes(w).unwrap().reply() else {
            continue;
        };
        if attr.map_state != xproto::MapState::VIEWABLE {
            continue;
        }
        let g = conn.get_geometry(w).unwrap().reply().unwrap();
        out.push((w, g.x as i32, g.y as i32, g.width as u32, g.height as u32));
    }
    out
}

fn wm_class_of(conn: &RustConnection, w: Window) -> String {
    conn.get_property(false, w, xproto::AtomEnum::WM_CLASS, xproto::AtomEnum::STRING, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default()
}

fn wait_status(env: &HiddenXvfb, key: &str, want: &Value, ms: u64) -> bool {
    let dl = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < dl {
        if &env.status()[key] == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

fn decode_png_rgba(bytes: &[u8]) -> (Vec<u8>, u32, u32) {
    let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
    dec.set_transformations(png::Transformations::EXPAND);
    let mut reader = dec.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let ch = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        other => panic!("unexpected PNG colour type {other:?}"),
    };
    let mut rgba = Vec::with_capacity((info.width * info.height * 4) as usize);
    for px in buf[..info.buffer_size()].chunks_exact(ch) {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    (rgba, info.width, info.height)
}

/// Opening the overlay captures and dims a 4K frame before replying; a debug build
/// next to the other parallel 4K tests can need more than 5 s under load.
const OVERLAY_ASK: Duration = Duration::from_secs(12);

/// Manual-QA regressions (2026-12-03) in the marker editor:
/// 1. a quick flick (press, motion, release in one event batch) kept only its first dot;
/// 2. clicks on a pinned window were swallowed while the editor was open;
/// 3. Redo (Ctrl+Y) after Undo.
#[test]
fn test_editor_flick_tail_pinned_routing_and_redo() {
    let mut env = HiddenXvfb::start("snip-editor-qa");
    env.start_daemon();
    assert!(env.cmd().args(["--set", "marker_color=blue"]).output().unwrap().status.success());
    assert!(env.cmd().args(["--set", "marker_width=6"]).output().unwrap().status.success());
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let red_win = draw_red_backdrop(&conn, screen_num);
    let phys = PhysicalKeys::from_connection(&conn);
    let reader_clip = ClipboardManager::new(&conn).unwrap();
    let (reader_win, _) =
        create_popup_window(&conn, screen_num, -20, -20, 1, 1, EventMask::PROPERTY_CHANGE).unwrap();

    // --- A pinned window via the post-capture bar ---
    assert_eq!(
        ipc::ask(&env.sock(), "snipbar test -", OVERLAY_ASK),
        AskResult::Reply("ok".into())
    );
    assert!(wait_status(&env, "overlay_open", &Value::Bool(true), 2000));
    xtest_move(&conn, 250, 250);
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 450, 400);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 650, 550);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 1, false);
    assert!(wait_status(&env, "bar_open", &Value::Bool(true), 3000), "post-capture bar");
    let before = mapped_toplevels(&conn, root);
    let bar = *before
        .iter()
        .rfind(|w| w.4 < 200 && w.3 > 300)
        .expect("post-capture bar window");
    // First bar entry = "Pin on screen".
    xtest_move(&conn, (bar.1 + (bar.3 as i32) / 10) as i16, (bar.2 + bar.4 as i32 / 2) as i16);
    std::thread::sleep(Duration::from_millis(40));
    xtest_btn(&conn, 1, true);
    xtest_btn(&conn, 1, false);
    assert!(wait_status(&env, "pinned_count", &Value::from(1), 2000), "pin opened");
    let pin = *mapped_toplevels(&conn, root)
        .iter()
        .find(|w| w.3 == 401 && w.4 == 301)
        .expect("pinned 401x301 window");

    // --- Editor via right-drag elsewhere ---
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", OVERLAY_ASK),
        AskResult::Reply("ok".into())
    );
    assert!(wait_status(&env, "overlay_open", &Value::Bool(true), 2000));
    xtest_move(&conn, 1500, 700);
    xtest_btn(&conn, 3, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 1900, 900);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 2300, 1100);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 3, false);
    assert!(wait_status(&env, "editor_open", &Value::Bool(true), 3000), "editor opened");
    let ed = *mapped_toplevels(&conn, root)
        .iter()
        .find(|w| wm_class_of(&conn, w.0).contains("nfua-snip"))
        .expect("editor window");
    let (cx, cy) = (ed.1 + ed.3 as i32 / 2, ed.2 + ed.4 as i32 / 2 + 40);

    // 1. Quick flick: press + motion + release queued with ONE sync, so the daemon sees
    //    them in one batch. The stroke must reach the release point.
    let fake = |ty: u8, detail: u8, x: i16, y: i16| {
        xtest::fake_input(&conn, ty, detail, x11rb::CURRENT_TIME, x11rb::NONE, x, y, 0).unwrap();
    };
    xtest_move(&conn, (cx - 300) as i16, cy as i16);
    std::thread::sleep(Duration::from_millis(60));
    fake(xproto::BUTTON_PRESS_EVENT, 1, 0, 0);
    fake(xproto::MOTION_NOTIFY_EVENT, 0, cx as i16, cy as i16);
    fake(xproto::MOTION_NOTIFY_EVENT, 0, (cx + 300) as i16, cy as i16);
    fake(xproto::BUTTON_RELEASE_EVENT, 1, 0, 0);
    conn.sync().unwrap();
    std::thread::sleep(Duration::from_millis(900)); // live clipboard refresh is 500 ms
    assert_eq!(env.status()["editor_strokes"], Value::from(1));
    let png = reader_clip
        .read_target(&conn, reader_win, false, reader_clip.image_png, Duration::from_secs(2))
        .expect("editor keeps the annotated image on CLIPBOARD");
    let (rgba, iw, ih) = decode_png_rgba(&png);
    assert_eq!((iw, ih), (801, 401));
    let blue_cols = |x0: u32, x1: u32| {
        (0..ih)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let i = ((y * iw + x) * 4) as usize;
                rgba[i..i + 3] == [0x00, 0x63, 0xe1]
            })
            .count()
    };
    assert!(blue_cols(0, iw / 3) > 0, "stroke start");
    assert!(blue_cols(iw * 2 / 3, iw) > 0, "the flick's tail (release point) was dropped");

    // 2. A click on the pinned window must reach it while the editor is open.
    xtest_move(&conn, (pin.1 + 100) as i16, (pin.2 + 150) as i16);
    std::thread::sleep(Duration::from_millis(40));
    xtest_btn(&conn, 3, true);
    xtest_btn(&conn, 3, false);
    assert!(
        wait_status(&env, "pinned_count", &Value::from(0), 2000),
        "right-click on a pinned window was swallowed while the editor was open"
    );
    assert_eq!(env.status()["editor_open"], Value::Bool(true));

    // 3. Ctrl+Z then Ctrl+Y (the editor has keyboard focus).
    xtest_move(&conn, cx as i16, (cy + 60) as i16);
    let ctrl = phys.code_for_keysym(0xffe3).unwrap_or(37);
    let kz = phys.code_for_keysym(0x007a).unwrap_or(52);
    let ky = phys.code_for_keysym(0x0079).unwrap_or(29);
    let chord = |k: u8| {
        fake(xproto::KEY_PRESS_EVENT, ctrl, 0, 0);
        fake(xproto::KEY_PRESS_EVENT, k, 0, 0);
        fake(xproto::KEY_RELEASE_EVENT, k, 0, 0);
        fake(xproto::KEY_RELEASE_EVENT, ctrl, 0, 0);
        conn.sync().unwrap();
    };
    chord(kz);
    assert!(wait_status(&env, "editor_strokes", &Value::from(0), 2000), "Ctrl+Z");
    assert_eq!(env.status()["editor_can_redo"], Value::Bool(true));
    chord(ky);
    assert!(wait_status(&env, "editor_strokes", &Value::from(1), 2000), "Ctrl+Y redo");
    assert_eq!(env.status()["editor_can_redo"], Value::Bool(false));

    // With strokes on the canvas, Esc asks about unsaved changes; undo back to a clean
    // canvas so Esc closes the editor straight away.
    chord(kz);
    assert!(wait_status(&env, "editor_strokes", &Value::from(0), 2000), "Ctrl+Z before Esc");

    xtest_key(&conn, phys.code_for_keysym(XK_ESCAPE).unwrap_or(9), 30);
    assert!(wait_status(&env, "editor_open", &Value::Bool(false), 2000));

    let _ = conn.destroy_window(red_win);
    let _ = conn.destroy_window(reader_win);
    let _ = conn.flush();
}

/// A dirty editor gets Esc: the unsaved-changes prompt opens and runs its own loop. While it
/// is open the daemon must keep answering its socket (STATUS within the normal timeout,
/// captures refused with a clean "ERR busy") and keep serving the CLIPBOARD image it owns.
/// Then the prompt closes cleanly: Esc = Cancel keeps the editor, N = Don't Save closes it.
#[test]
fn test_dirty_editor_prompt_keeps_ipc_and_clipboard_alive() {
    let mut env = HiddenXvfb::start("snip-editor-prompt");
    env.start_daemon();
    let (conn, screen_num) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let red_win = draw_red_backdrop(&conn, screen_num);
    let phys = PhysicalKeys::from_connection(&conn);
    let reader_clip = ClipboardManager::new(&conn).unwrap();
    let (reader_win, _) =
        create_popup_window(&conn, screen_num, -20, -20, 1, 1, EventMask::PROPERTY_CHANGE).unwrap();
    let kc_esc = phys.code_for_keysym(XK_ESCAPE).unwrap_or(9);

    // Editor via right-drag.
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", OVERLAY_ASK),
        AskResult::Reply("ok".into())
    );
    assert!(wait_status(&env, "overlay_open", &Value::Bool(true), 2000));
    xtest_move(&conn, 1500, 700);
    xtest_btn(&conn, 3, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 1900, 900);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, 2300, 1100);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 3, false);
    assert!(wait_status(&env, "editor_open", &Value::Bool(true), 3000), "editor opened");
    let ed = *mapped_toplevels(&conn, root)
        .iter()
        .find(|w| wm_class_of(&conn, w.0).contains("nfua-snip"))
        .expect("editor window");
    let (cx, cy) = (ed.1 + ed.3 as i32 / 2, ed.2 + ed.4 as i32 / 2 + 40);

    // One stroke makes the editor dirty.
    xtest_move(&conn, (cx - 200) as i16, cy as i16);
    std::thread::sleep(Duration::from_millis(40));
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, cx as i16, cy as i16);
    std::thread::sleep(Duration::from_millis(30));
    xtest_move(&conn, (cx + 200) as i16, cy as i16);
    std::thread::sleep(Duration::from_millis(30));
    xtest_btn(&conn, 1, false);
    assert!(wait_status(&env, "editor_strokes", &Value::from(1), 2000), "stroke drawn");
    xtest_move(&conn, cx as i16, (cy + 60) as i16);

    // Esc on a dirty editor opens the prompt; STATUS keeps answering (env.status() panics
    // after its 2 s timeout, so every poll here is the regression check).
    xtest_key(&conn, kc_esc, 30);
    assert!(
        wait_status(&env, "prompt_open", &Value::Bool(true), 3000),
        "unsaved-changes prompt did not open"
    );
    let st = env.status();
    assert_eq!(st["editor_open"], Value::Bool(true));
    assert_eq!(st["editor_strokes"], Value::from(1));

    let t0 = Instant::now();
    assert_eq!(
        ipc::ask(&env.sock(), "PING", Duration::from_secs(2)),
        AskResult::Reply("PONG".into())
    );
    for verb in ["snip test -", "quicksave", "pickcolor test -"] {
        assert_eq!(
            ipc::ask(&env.sock(), verb, Duration::from_secs(2)),
            AskResult::Reply("ERR busy".into()),
            "{verb} while the prompt is open"
        );
    }
    assert!(t0.elapsed() < Duration::from_secs(2), "socket replies were slow: {:?}", t0.elapsed());
    // GET still works off the live settings file.
    let AskResult::Reply(g) = ipc::ask(&env.sock(), "GET png_quality", Duration::from_secs(2)) else {
        panic!("GET failed while the prompt is open");
    };
    assert!(g.starts_with("OK "), "{g}");

    // The daemon owns CLIPBOARD; a paste while the prompt is open must be answered live.
    let png = reader_clip
        .read_target(&conn, reader_win, false, reader_clip.image_png, Duration::from_secs(2))
        .expect("CLIPBOARD paste was not answered while the prompt was open");
    assert_eq!(png_dimensions(&png), (801, 401));

    // Esc in the prompt = Cancel: the editor stays, strokes intact.
    std::thread::sleep(Duration::from_millis(150));
    xtest_key(&conn, kc_esc, 30);
    assert!(
        wait_status(&env, "prompt_open", &Value::Bool(false), 2000),
        "Esc did not cancel the prompt"
    );
    let st = env.status();
    assert_eq!(st["editor_open"], Value::Bool(true));
    assert_eq!(st["editor_strokes"], Value::from(1));

    // Esc on the editor again, then N = Don't Save: the editor closes.
    std::thread::sleep(Duration::from_millis(150));
    xtest_key(&conn, kc_esc, 30);
    assert!(wait_status(&env, "prompt_open", &Value::Bool(true), 3000), "prompt reopened");
    std::thread::sleep(Duration::from_millis(150));
    let kc_n = phys.code_for_keysym(0x006e).unwrap_or(57);
    xtest_key(&conn, kc_n, 30);
    assert!(
        wait_status(&env, "editor_open", &Value::Bool(false), 2000),
        "Don't Save did not close the editor"
    );
    assert_eq!(env.status()["prompt_open"], Value::Bool(false));
    // Captures work again once the prompt is gone.
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", OVERLAY_ASK),
        AskResult::Reply("ok".into())
    );
    assert!(wait_status(&env, "overlay_open", &Value::Bool(true), 2000));
    xtest_key(&conn, kc_esc, 30);
    assert!(wait_status(&env, "overlay_open", &Value::Bool(false), 2000));

    let _ = conn.destroy_window(red_win);
    let _ = conn.destroy_window(reader_win);
    let _ = conn.flush();
}
