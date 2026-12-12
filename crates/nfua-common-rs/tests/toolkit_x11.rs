//! Live X11 integration tests for the 6 shared toolkit modules in `nfua-common-rs`:
//! `window_geom`, `xcursor`, `wheel`, `clipboard`, `xdnd`, and `dialogs`.
//!
//! Strictly uses private `Xvfb :240..:244` with RAII teardown so zero Xvfb processes
//! ever remain after tests finish (even on panic).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, PropMode, SelectionNotifyEvent,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::dialogs::{
    self, AboutInfo, ConfirmOpts, UnsavedChoice, NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW,
};
use nfua_common_rs::shm_surface::{ShmSurface, XK_ESCAPE};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{
    self, apply_normal_hints, clamp_to_workarea, create_zero_flicker_window, query_outer_geometry,
    raise_and_activate, set_always_on_top, SavedGeom, WindowGeomStore,
};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};

struct XvfbGuard {
    child: Child,
    display: String,
}

impl XvfbGuard {
    fn start() -> Self {
        for d in 240..=244 {
            let lock = format!("/tmp/.X{d}-lock");
            let sock = format!("/tmp/.X11-unix/X{d}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            if let Ok(mut ch) = Command::new("Xvfb")
                .args([&format!(":{d}"), "-screen", "0", "1920x1080x24", "-noreset"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let deadline = Instant::now() + Duration::from_secs(4);
                let mut ready = false;
                while Instant::now() < deadline {
                    if Path::new(&sock).exists() {
                        ready = true;
                        break;
                    }
                    if ch.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                if ready {
                    return Self {
                        child: ch,
                        display: format!(":{d}"),
                    };
                }
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
        panic!("failed to acquire a free Xvfb display in :240..:244");
    }

    fn display(&self) -> &str {
        &self.display
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_pixel_rgb(surf: &ShmSurface, x: i32, y: i32) -> (u8, u8, u8) {
    let w = surf.width() as usize;
    let off = (y as usize * w + x as usize) * 4;
    let px = surf.pixels();
    (px[off + 2], px[off + 1], px[off])
}

#[test]
fn test_all_six_toolkit_modules_live_x11() {
    let xvfb = XvfbGuard::start();
    let disp = xvfb.display().to_string();
    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("connect Xvfb");
    let root = conn.setup().roots[screen_num].root;

    // -----------------------------------------------------------------------
    // 1. window_geom: zero-flicker creation, WM_NORMAL_HINTS, _NET_WORKAREA
    //    clamping, outer frame roundtrip (extents + reparented parent),
    //    set_always_on_top, raise_and_activate, and WindowGeomStore
    // -----------------------------------------------------------------------
    let net_workarea = conn
        .intern_atom(false, b"_NET_WORKAREA")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(
        PropMode::REPLACE,
        root,
        net_workarea,
        AtomEnum::CARDINAL,
        &[0, 48, 1920, 1000],
    )
    .unwrap();
    conn.sync().unwrap();

    assert_eq!(
        clamp_to_workarea(&conn, screen_num, 3000, -50, 2500, 100, 320, 240),
        (0, 48, 1920, 240)
    );

    let zfw = create_zero_flicker_window(
        &conn,
        screen_num,
        220,
        160,
        640,
        420,
        320,
        240,
        Some((1600, 900)),
        EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE,
    )
    .expect("create_zero_flicker_window");
    conn.map_window(zfw.window).unwrap();
    conn.sync().unwrap();

    // Verify WM_NORMAL_HINTS 18-word payload
    let nh_rep = conn
        .get_property(
            false,
            zfw.window,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        )
        .unwrap()
        .reply()
        .unwrap();
    let nh: Vec<u32> = nh_rep.value32().unwrap().collect();
    assert_eq!(nh.len(), 18);
    assert_eq!(nh[1], 220);
    assert_eq!(nh[2], 160);
    assert_eq!(nh[3], 640);
    assert_eq!(nh[4], 420);
    assert_eq!(nh[5], 320);
    assert_eq!(nh[6], 240);
    assert_eq!(nh[7], 1600);
    assert_eq!(nh[8], 900);
    assert_eq!(nh[17], 1); // NorthWestGravity

    // Verify unframed outer geometry
    assert_eq!(
        query_outer_geometry(&conn, root, zfw.window),
        Some((220, 160, 640, 420))
    );

    // Set synthetic _NET_FRAME_EXTENTS = [4, 4, 30, 4] and verify zero titlebar drift
    let net_frame_extents = conn
        .intern_atom(false, b"_NET_FRAME_EXTENTS")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.change_property32(
        PropMode::REPLACE,
        zfw.window,
        net_frame_extents,
        AtomEnum::CARDINAL,
        &[4, 4, 30, 4],
    )
    .unwrap();
    conn.sync().unwrap();
    assert_eq!(
        query_outer_geometry(&conn, root, zfw.window),
        Some((216, 130, 640, 420))
    );

    // Test reparented WM frame parent fallback when _NET_FRAME_EXTENTS is cleared
    conn.delete_property(zfw.window, net_frame_extents).unwrap();
    let fake_frame = create_zero_flicker_window(
        &conn,
        screen_num,
        300,
        200,
        648,
        452,
        100,
        100,
        None,
        EventMask::NO_EVENT,
    )
    .unwrap();
    conn.map_window(fake_frame.window).unwrap();
    conn.reparent_window(zfw.window, fake_frame.window, 4, 28)
        .unwrap();
    conn.sync().unwrap();
    assert_eq!(
        query_outer_geometry(&conn, root, zfw.window),
        Some((300, 200, 640, 420))
    );
    // Reparent back to root cleanly
    conn.reparent_window(zfw.window, root, 220, 160).unwrap();
    conn.destroy_window(fake_frame.window).unwrap();

    // Test set_always_on_top & raise_and_activate & apply_normal_hints
    set_always_on_top(&conn, root, zfw.window, true);
    let net_wm_state = conn
        .intern_atom(false, b"_NET_WM_STATE")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let net_wm_state_above = conn
        .intern_atom(false, b"_NET_WM_STATE_ABOVE")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let states: Vec<u32> = conn
        .get_property(false, zfw.window, net_wm_state, AtomEnum::ATOM, 0, 32)
        .unwrap()
        .reply()
        .unwrap()
        .value32()
        .unwrap()
        .collect();
    assert!(states.contains(&net_wm_state_above));
    set_always_on_top(&conn, root, zfw.window, false);
    raise_and_activate(&conn, root, zfw.window);
    apply_normal_hints(&conn, zfw.window, 220, 160, 640, 420, 300, 200, None);

    // Roundtrip through WindowGeomStore
    let tmp_dir = std::env::temp_dir().join(format!("nfua-rust-lab-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let store = WindowGeomStore::from_path(tmp_dir.join("windows.json"));
    let (ox, oy, ow, oh) = query_outer_geometry(&conn, root, zfw.window).unwrap();
    let saved = SavedGeom::new(ox, oy, ow, oh, false, 2.0);
    store.save("main", saved).unwrap();
    assert_eq!(store.load("main", 2.0), Some(saved));
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // -----------------------------------------------------------------------
    // 2. xcursor: HiDPI loading, caching, Arrow=NONE, Blank, release
    // -----------------------------------------------------------------------
    let mut cursors = CursorManager::new(&conn, screen_num, 2.0);
    assert!(cursors.size_px() >= 24);
    assert_eq!(cursors.current(), CursorKind::Arrow);
    assert_eq!(cursors.cached_count(), 0);

    let all_non_arrow = [
        CursorKind::Text,
        CursorKind::Pointer,
        CursorKind::Grab,
        CursorKind::Grabbing,
        CursorKind::Crosshair,
        CursorKind::ResizeEW,
        CursorKind::ResizeNS,
        CursorKind::ResizeNWSE,
        CursorKind::ResizeNESW,
        CursorKind::Wait,
        CursorKind::Blank,
    ];
    for &kind in &all_non_arrow {
        let cid = cursors.cursor_id(&conn, kind);
        assert_ne!(cid, x11rb::NONE, "expected non-zero Xcursor for {kind:?}");
        cursors.set(&conn, zfw.window, kind);
        assert_eq!(cursors.current(), kind);
        // Redundant call must not grow cache
        cursors.set(&conn, zfw.window, kind);
    }
    assert_eq!(cursors.cached_count(), all_non_arrow.len());
    cursors.set(&conn, zfw.window, CursorKind::Arrow);
    assert_eq!(cursors.current(), CursorKind::Arrow);
    assert_eq!(cursors.cursor_id(&conn, CursorKind::Arrow), x11rb::NONE);
    cursors.release(&conn);
    assert_eq!(cursors.cached_count(), 0);

    // -----------------------------------------------------------------------
    // 3. wheel: 3-event burst coalescing + instant direction reversal
    // -----------------------------------------------------------------------
    let mut wc = WheelCoalescer::new();
    let t0 = Instant::now();
    assert!(wc.accept_at(t0, 1, 10_000));
    assert!(!wc.accept_at(t0 + Duration::from_millis(3), 1, 10_003));
    assert!(!wc.accept_at(t0 + Duration::from_millis(6), 1, 10_006));
    assert!(wc.accept_at(t0 + Duration::from_millis(7), -1, 10_007));
    assert!(!wc.accept_at(t0 + Duration::from_millis(12), -1, 10_012));
    assert!(wc.accept_at(t0 + Duration::from_millis(60), -1, 10_060));

    // -----------------------------------------------------------------------
    // 4. clipboard: text, rich HTML, PNG, PRIMARY, TARGETS across 2 X11 clients
    // -----------------------------------------------------------------------
    let disp_clip = disp.clone();
    let stop_owner = Arc::new(AtomicBool::new(false));
    let stop_owner_bg = Arc::clone(&stop_owner);
    let ready_owner = Arc::new(AtomicBool::new(false));
    let ready_owner_bg = Arc::clone(&ready_owner);
    let png_sample = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let png_expected = png_sample.clone();

    let owner_thread = std::thread::spawn(move || {
        let (c1, sn1) = RustConnection::connect(Some(&disp_clip)).unwrap();
        let w1 = create_zero_flicker_window(
            &c1,
            sn1,
            0,
            0,
            64,
            64,
            16,
            16,
            None,
            EventMask::PROPERTY_CHANGE,
        )
        .unwrap();
        let mut cm = ClipboardManager::new(&c1).unwrap();

    // Self-owner fast path test
    cm.set_text(&c1, w1.window, "self-fast-path".into());
    assert!(cm.has_owner(&c1, w1.window));
    assert_eq!(
        cm.read_text(&c1, w1.window, false, Duration::from_millis(50)),
        Some("self-fast-path".to_string())
    );

    // Secret text fast path advertises x-kde-passwordManagerHint=secret
    cm.set_secret_text(&c1, w1.window, "wifi-pass-987".into());
    assert_eq!(
        cm.read_text(&c1, w1.window, false, Duration::from_millis(50)),
        Some("wifi-pass-987".to_string())
    );
    assert_eq!(
        cm.read_target(&c1, w1.window, false, cm.password_manager_hint, Duration::from_millis(50)),
        Some(b"secret".to_vec())
    );

        // Now advertise rich text on CLIPBOARD and plain text on PRIMARY
        cm.set_rich(
            &c1,
            w1.window,
            "Hello NFUA Привіт".into(),
            "<b>Hello NFUA</b>".into(),
        );
        cm.set_primary(&c1, w1.window, "primary-selection-text".into());
        ready_owner_bg.store(true, Ordering::Release);

        let mut switched_png = false;
        while !stop_owner_bg.load(Ordering::Acquire) {
            while let Ok(Some(ev)) = c1.poll_for_event() {
                match ev {
                    Event::SelectionRequest(req) => {
                        let handled = cm.handle_selection_request(&c1, &req);
                        assert!(handled);
                        // After serving text/html once, switch CLIPBOARD to PNG for phase 2
                        if !switched_png && req.target == cm.text_html {
                            switched_png = true;
                            cm.set_png(&c1, w1.window, png_sample.clone());
                        }
                    }
                    Event::SelectionClear(cl) => {
                        cm.handle_selection_clear(&cl);
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    let wait_dl = Instant::now() + Duration::from_secs(3);
    while !ready_owner.load(Ordering::Acquire) && Instant::now() < wait_dl {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ready_owner.load(Ordering::Acquire));

    let cm_reader = ClipboardManager::new(&conn).unwrap();
    assert!(cm_reader.has_owner(&conn, zfw.window));

    // Read TARGETS from Client 1
    let targets_raw = cm_reader
        .read_target(
            &conn,
            zfw.window,
            false,
            cm_reader.targets,
            Duration::from_millis(500),
        )
        .expect("read TARGETS");
    let advertised: Vec<u32> = targets_raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    assert!(advertised.contains(&cm_reader.utf8_string));
    assert!(advertised.contains(&cm_reader.text_html));

    // Read UTF-8 text from CLIPBOARD
    assert_eq!(
        cm_reader.read_text(&conn, zfw.window, false, Duration::from_millis(500)),
        Some("Hello NFUA Привіт".to_string())
    );
    // Read PRIMARY selection
    assert_eq!(
        cm_reader.read_text(&conn, zfw.window, true, Duration::from_millis(500)),
        Some("primary-selection-text".to_string())
    );
    // Read text/html (triggers owner switch to PNG)
    let html_bytes = cm_reader
        .read_target(
            &conn,
            zfw.window,
            false,
            cm_reader.text_html,
            Duration::from_millis(500),
        )
        .expect("read text/html");
    assert_eq!(html_bytes, b"<b>Hello NFUA</b>");

    // Read PNG from CLIPBOARD
    let got_png = cm_reader
        .read_target(
            &conn,
            zfw.window,
            false,
            cm_reader.image_png,
            Duration::from_millis(500),
        )
        .expect("read image/png");
    assert_eq!(got_png, png_expected);

    stop_owner.store(true, Ordering::Release);
    owner_thread.join().unwrap();

    // -----------------------------------------------------------------------
    // 5. xdnd: XdndAware=5, XdndEnter/Position/Status/Drop/SelectionNotify/Finished
    // -----------------------------------------------------------------------
    let mut xdnd = XdndTarget::new(&conn).unwrap();
    xdnd.advertise(&conn, zfw.window).unwrap();
    let aware_rep = conn
        .get_property(false, zfw.window, xdnd.xdnd_aware, AtomEnum::ATOM, 0, 1)
        .unwrap()
        .reply()
        .unwrap();
    let aware_ver: Vec<u32> = aware_rep.value32().unwrap().collect();
    assert_eq!(aware_ver, vec![5]);

    // Second client simulates XDND v5 drag source
    let (src_conn, src_sn) = RustConnection::connect(Some(&disp)).unwrap();
    let src_win = create_zero_flicker_window(
        &src_conn,
        src_sn,
        0,
        0,
        32,
        32,
        16,
        16,
        None,
        EventMask::PROPERTY_CHANGE,
    )
    .unwrap();
    let src_xdnd = XdndTarget::new(&src_conn).unwrap();
    src_conn
        .set_selection_owner(src_win.window, src_xdnd.xdnd_selection, x11rb::CURRENT_TIME)
        .unwrap();
    src_conn.sync().unwrap();

    // XdndEnter
    let enter_ev = ClientMessageEvent::new(
        32,
        zfw.window,
        src_xdnd.xdnd_enter,
        [src_win.window, 5 << 24, src_xdnd.text_uri_list, 0, 0],
    );
    assert_eq!(
        xdnd.handle_client_message(&conn, zfw.window, &enter_ev),
        XdndEvent::None
    );

    // XdndPosition -> target sends XdndStatus to src_win
    let pos_ev = ClientMessageEvent::new(
        32,
        zfw.window,
        src_xdnd.xdnd_position,
        [src_win.window, 0, (400u32 << 16) | 300u32, 0, src_xdnd.xdnd_action_copy],
    );
    assert_eq!(
        xdnd.handle_client_message(&conn, zfw.window, &pos_ev),
        XdndEvent::Hover {
            root_x: 400,
            root_y: 300
        }
    );
    // Verify src_win received XdndStatus with accept=1 and XdndActionCopy
    let mut got_status = false;
    let st_dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < st_dl && !got_status {
        while let Ok(Some(ev)) = src_conn.poll_for_event() {
            if let Event::ClientMessage(cm) = ev {
                if cm.type_ == src_xdnd.xdnd_status {
                    let d = cm.data.as_data32();
                    assert_eq!(d[0], zfw.window);
                    assert_eq!(d[1] & 1, 1);
                    assert_eq!(d[4], src_xdnd.xdnd_action_copy);
                    got_status = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(got_status, "drag source did not receive XdndStatus");

    // XdndDrop -> target calls convert_selection -> src_win answers SelectionRequest
    let drop_ev = ClientMessageEvent::new(
        32,
        zfw.window,
        src_xdnd.xdnd_drop,
        [src_win.window, 0, 0, 0, 0],
    );
    assert_eq!(
        xdnd.handle_client_message(&conn, zfw.window, &drop_ev),
        XdndEvent::DropRequested
    );

    let uri_payload =
        b"file:///tmp/demo%20file.txt\r\nfile://localhost/tmp/%D0%A2%D0%B5%D1%81%D1%82.png\r\n";
    let mut served_drop = false;
    let sd_dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < sd_dl && !served_drop {
        while let Ok(Some(ev)) = src_conn.poll_for_event() {
            if let Event::SelectionRequest(req) = ev {
                if req.selection == src_xdnd.xdnd_selection && req.target == src_xdnd.text_uri_list {
                    src_conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            req.property,
                            req.target,
                            uri_payload,
                        )
                        .unwrap();
                    let notify = SelectionNotifyEvent {
                        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: req.time,
                        requestor: req.requestor,
                        selection: req.selection,
                        target: req.target,
                        property: req.property,
                    };
                    src_conn
                        .send_event(false, req.requestor, EventMask::NO_EVENT, notify)
                        .unwrap();
                    src_conn.flush().unwrap();
                    served_drop = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(served_drop, "drag source never received SelectionRequest");

    let mut dropped_paths: Option<Vec<PathBuf>> = None;
    let dn_dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < dn_dl && dropped_paths.is_none() {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let Event::SelectionNotify(sn) = ev {
                if let Some(paths) = xdnd.handle_selection_notify(&conn, zfw.window, &sn) {
                    dropped_paths = Some(paths);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        dropped_paths,
        Some(vec![
            PathBuf::from("/tmp/demo file.txt"),
            PathBuf::from("/tmp/Тест.png"),
        ])
    );

    // Verify src_win received XdndFinished
    let mut got_finished = false;
    let fin_dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < fin_dl && !got_finished {
        while let Ok(Some(ev)) = src_conn.poll_for_event() {
            if let Event::ClientMessage(cm) = ev {
                if cm.type_ == src_xdnd.xdnd_finished {
                    let d = cm.data.as_data32();
                    assert_eq!(d[0], zfw.window);
                    assert_eq!(d[1] & 1, 1);
                    assert_eq!(d[2], src_xdnd.xdnd_action_copy);
                    got_finished = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(got_finished, "drag source did not receive XdndFinished");

    // -----------------------------------------------------------------------
    // 6. dialogs: Strict 90-degree sharp 3x3 NFUA logo pixel check +
    //    deterministic Light & Dark renders of all 4 dialogs + live modal close
    // -----------------------------------------------------------------------
    let mut logo_surf = ShmSurface::new(&conn);
    logo_surf.ensure_size(&conn, 128, 128);
    let bg = (32, 32, 32);
    logo_surf.clear(bg);
    dialogs::draw_nfua_logo_3x3(&mut logo_surf, 16, 16, 96);

    // For size=96: gap = 96/14 = 6, sq = (96 - 12)/3 = 28, total = 96, x0 = 16, y0 = 16
    let gap = 6;
    let sq = 28;
    let x0 = 16;
    let y0 = 16;
    for row in 0..3 {
        for col in 0..3 {
            let sx = x0 + col * (sq + gap);
            let sy = y0 + row * (sq + gap);
            let expected = if row == 1 && col == 1 {
                NFUA_LOGO_YELLOW
            } else {
                NFUA_LOGO_BLUE
            };
            // Verify ALL 4 exact outer corner pixels of EVERY square -> strictly 90-degree sharp (rx=0)!
            assert_eq!(read_pixel_rgb(&logo_surf, sx, sy), expected);
            assert_eq!(read_pixel_rgb(&logo_surf, sx + sq - 1, sy), expected);
            assert_eq!(read_pixel_rgb(&logo_surf, sx, sy + sq - 1), expected);
            assert_eq!(
                read_pixel_rgb(&logo_surf, sx + sq - 1, sy + sq - 1),
                expected
            );
            // Verify interior center pixel
            assert_eq!(
                read_pixel_rgb(&logo_surf, sx + sq / 2, sy + sq / 2),
                expected
            );
        }
    }
    // Verify gap pixels between squares are clean background
    assert_eq!(read_pixel_rgb(&logo_surf, x0 + sq + 2, y0 + 5), bg);
    assert_eq!(read_pixel_rgb(&logo_surf, x0 + 5, y0 + sq + 2), bg);
    logo_surf.release(&conn);

    // Render all 4 dialog types in Dark + Light at 200% HiDPI and verify non-blank output
    let mut text = TextEngine::new(None).expect("TextEngine");
    let mut surf = ShmSurface::new(&conn);
    for &light in &[false, true] {
        // Unsaved changes
        surf.ensure_size(&conn, 872, 320);
        dialogs::render_unsaved_changes_into(&mut surf, &mut text, 2.0, light, "notes.txt", 0, None);
        assert!(surf.pixels().as_chunks::<4>().0.iter().any(|p| p[0] != surf.pixels()[0]));

        // Confirm (normal & danger)
        let opts_norm = ConfirmOpts {
            title: "Confirm Action",
            heading: "Apply settings now?",
            body: "This updates the current profile immediately.",
            confirm_label: "Apply",
            cancel_label: "Cancel",
            danger: false,
        };
        surf.ensure_size(&conn, 920, 380);
        dialogs::render_confirm_into(&mut surf, &mut text, 2.0, light, &opts_norm, 0, None);
        assert!(surf.pixels().as_chunks::<4>().0.iter().any(|p| p[2] != surf.pixels()[2]));

        let opts_danger = ConfirmOpts {
            title: "Danger Confirm",
            heading: "Reset all preferences?",
            body: "All custom values will be discarded.",
            confirm_label: "Reset",
            cancel_label: "Cancel",
            danger: true,
        };
        dialogs::render_confirm_into(&mut surf, &mut text, 2.0, light, &opts_danger, 1, None);
        // Verify red danger accent bar at left edge
        assert_eq!(read_pixel_rgb(&surf, 2, 20), (209, 52, 56));

        // About (1:1 with nfua_common/qt/about.py)
        let about = AboutInfo {
            app_name: "Toolkit Demo",
            version: "2.0.0",
            summary: "Shared native HiDPI modal dialog verification.",
            bullets: &["Zero-flicker MIT-SHM rendering", "Strict 90-degree 3x3 emblem"],
            shortcuts: &[
                ("Ctrl+S", "Save document"),
                ("Ctrl+Q", "Quit application"),
                ("F1", "Open keyboard shortcuts"),
            ],
            footer: "NFUA OS Rust Toolkit",
        };
        surf.ensure_size(&conn, 1160, 1100);
        dialogs::render_about_into(&mut surf, &mut text, 2.0, light, &about, 0, false);
        // Verify sharp 3x3 NFUA logo is present inside rendered About dialog
        let mut saw_blue = false;
        let mut saw_yellow = false;
        for px in surf.pixels().as_chunks::<4>().0 {
            let rgb = (px[2], px[1], px[0]);
            if rgb == NFUA_LOGO_BLUE {
                saw_blue = true;
            } else if rgb == NFUA_LOGO_YELLOW {
                saw_yellow = true;
            }
            if saw_blue && saw_yellow {
                break;
            }
        }
        assert!(saw_blue && saw_yellow, "About dialog missing 3x3 NFUA logo");

        // Grouped shortcuts modal
        let sections: &[(&str, &[(&str, &str)])] = &[
            (
                "File",
                &[("Ctrl+N", "New document"), ("Ctrl+O", "Open file"), ("Ctrl+S", "Save file")],
            ),
            (
                "Navigation",
                &[("Ctrl+F", "Find text"), ("Ctrl+G", "Go to line")],
            ),
        ];
        surf.ensure_size(&conn, 1120, 960);
        dialogs::render_shortcuts_into(
            &mut surf,
            &mut text,
            2.0,
            light,
            "Keyboard Shortcuts",
            sections,
            0,
            false,
        );
        assert!(surf.pixels().as_chunks::<4>().0.iter().any(|p| p[0] != surf.pixels()[0]));
    }
    surf.release(&conn);

    // Live interactive modal check: open show_unsaved_changes_dialog while helper sends Esc
    let disp_modal = disp.clone();
    let parent_win = zfw.window;
    let esc_thread = std::thread::spawn(move || {
        let (c, sn) = RustConnection::connect(Some(&disp_modal)).unwrap();
        let r = c.setup().roots[sn].root;
        let pkeys = nfua_common_rs::shm_surface::PhysicalKeys::from_connection(&c);
        let esc_kc = pkeys.code_for_keysym(XK_ESCAPE).unwrap_or(9);
        let dl = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl {
            if let Ok(Ok(tree)) = c.query_tree(r).map(|ck| ck.reply()) {
                // Find the newly mapped dialog child window (distinct from parent_win)
                for &w in &tree.children {
                    if w != parent_win {
                        if let Ok(Ok(attr)) = c.get_window_attributes(w).map(|ck| ck.reply()) {
                            if attr.map_state == x11rb::protocol::xproto::MapState::VIEWABLE {
                                let _ = c.set_input_focus(
                                    x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
                                    w,
                                    x11rb::CURRENT_TIME,
                                );
                                let _ = x11rb::protocol::xtest::fake_input(
                                    &c,
                                    x11rb::protocol::xproto::KEY_PRESS_EVENT,
                                    esc_kc,
                                    0,
                                    r,
                                    0,
                                    0,
                                    0,
                                );
                                let _ = x11rb::protocol::xtest::fake_input(
                                    &c,
                                    x11rb::protocol::xproto::KEY_RELEASE_EVENT,
                                    esc_kc,
                                    0,
                                    r,
                                    0,
                                    0,
                                    0,
                                );
                                let _ = c.flush();
                                return;
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    });

    let mut parent_repaints = 0u32;
    let choice = dialogs::show_unsaved_changes_dialog(
        &conn,
        screen_num,
        zfw.window,
        &mut text,
        2.0,
        false,
        "draft.txt",
        &mut || {
            parent_repaints += 1;
        },
    );
    esc_thread.join().unwrap();
    assert_eq!(choice, UnsavedChoice::Cancel);
    assert!(parent_repaints >= 1, "on_parent_expose was not called on close");

    window_geom::set_wm_class(&conn, zfw.window, "nfua-test", "nfua-test");
    let _ = conn.free_gc(zfw.gc);
    let _ = conn.destroy_window(zfw.window);
    let _ = conn.flush();
}
