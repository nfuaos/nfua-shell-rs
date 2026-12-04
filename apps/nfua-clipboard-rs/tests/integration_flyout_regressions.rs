//! Regressions found in the manual flyout sweep: a tray flyout that grows must stay on screen,
//! and the keyboard focus follows a card that pin / unpin moves to the other group.
mod common;

use std::time::Duration;

use common::HiddenXvfb;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::shm_surface::{PhysicalKeys, XK_DOWN, XK_RETURN};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_MENU: u32 = 0xff67;

fn send_key(conn: &RustConnection, root: u32, kc: u8) {
    let _ = xtest::fake_input(conn, KEY_PRESS_EVENT, kc, 0, root, 0, 0, 0);
    let _ = xtest::fake_input(conn, KEY_RELEASE_EVENT, kc, 0, root, 0, 0, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(60));
}

fn send_click(conn: &RustConnection, root: u32, x: i16, y: i16) {
    let _ = xtest::fake_input(conn, MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(30));
    let _ = xtest::fake_input(conn, BUTTON_PRESS_EVENT, 1, 0, root, x, y, 0);
    let _ = xtest::fake_input(conn, BUTTON_RELEASE_EVENT, 1, 0, root, x, y, 0);
    let _ = conn.sync();
    std::thread::sleep(Duration::from_millis(80));
}

fn add(env: &HiddenXvfb, txt: &str) {
    assert_eq!(
        ipc::ask(&env.sock(), &format!("ADD\t{txt}"), Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
}

fn geom(st: &Value) -> (i64, i64, i64, i64) {
    let g = st["geometry"].as_array().expect("geometry");
    let v = |i: usize| g[i].as_i64().expect("int");
    (v(0), v(1), v(2), v(3))
}

#[test]
fn test_tray_flyout_growing_after_restore_stays_on_screen() {
    let mut env = HiddenXvfb::start("clip-grow");
    std::fs::write(
        env.cfg.join("nfua/clipboard/clipboard.json"),
        r#"{"position":"tray"}"#,
    )
    .unwrap();
    env.spawn_daemon();
    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[scr].root;
    let screen_h = i64::from(conn.setup().roots[scr].height_in_pixels);

    for n in 0..20 {
        add(&env, &format!("Grow test item {n}"));
    }
    assert_eq!(
        ipc::ask(&env.sock(), "PIN\t0", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "CLEAR", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(
        ipc::ask(&env.sock(), "SHOW", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let small = env.stats();
    let (x, y, w, h) = geom(&small);
    assert_eq!(small["items"].as_u64(), Some(1));
    assert_eq!(y + h, screen_h, "tray flyout sits flush on the bottom edge");

    // Click "Restore" in the header: the flyout grows to hold all 20 cards.
    send_click(&conn, root, (x + w - 80) as i16, (y + 46) as i16);
    let big = env.stats();
    let (_, by, _, bh) = geom(&big);
    assert_eq!(big["items"].as_u64(), Some(20), "Restore brings the 19 cleared cards back");
    assert!(bh > h, "flyout grew ({h} -> {bh})");
    assert!(by >= 0, "top edge stays on screen ({by})");
    assert!(by + bh <= screen_h, "bottom edge {} runs past the screen ({screen_h})", by + bh);

    let _ = ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2));
}

#[test]
fn test_keyboard_focus_follows_card_after_pin_from_menu() {
    let mut env = HiddenXvfb::start("clip-pinsel");
    env.spawn_daemon();
    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let root = conn.setup().roots[scr].root;
    let phys = PhysicalKeys::from_connection(&conn);
    let kc_down = phys.code_for_keysym(XK_DOWN).unwrap();
    let kc_ret = phys.code_for_keysym(XK_RETURN).unwrap();
    let kc_menu = phys.code_for_keysym(XK_MENU).expect("Menu key in the keymap");

    for n in 0..8 {
        add(&env, &format!("Pin focus item {n}"));
    }
    assert_eq!(
        ipc::ask(&env.sock(), "SHOW", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    for _ in 0..4 {
        send_key(&conn, root, kc_down);
    }
    let before = env.stats();
    assert_eq!(before["selected"].as_u64(), Some(4));
    let target = before["previews"][4][2].as_str().unwrap().to_string();

    // Menu key -> "Delete", "Pin", ... : Down twice lands on "Pin".
    send_key(&conn, root, kc_menu);
    std::thread::sleep(Duration::from_millis(250));
    send_key(&conn, root, kc_down);
    send_key(&conn, root, kc_down);
    send_key(&conn, root, kc_ret);
    std::thread::sleep(Duration::from_millis(250));

    let after = env.stats();
    assert_eq!(after["visible"], Value::Bool(true));
    assert_eq!(after["pinned"].as_u64(), Some(1), "the menu pinned the card");
    assert_eq!(after["previews"][0][1], Value::Bool(true));
    assert_eq!(after["previews"][0][2].as_str(), Some(target.as_str()));
    assert_eq!(
        after["selected"].as_u64(),
        Some(0),
        "focus must follow the pinned card to the top, not stay on its old slot"
    );
    assert_eq!(after["scroll"].as_i64(), Some(0), "the focused card is scrolled into view");

    let _ = ipc::ask(&env.sock(), "HIDE", Duration::from_secs(2));
}
