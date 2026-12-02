use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::text::{TextEngine, TextMode};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, GrabMode, GrabStatus};
use x11rb::rust_connection::RustConnection;

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn free_display() -> u32 {
    for d in 170..199 {
        if !PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            && !PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            return d;
        }
    }
    panic!("no free Xvfb display");
}

#[test]
fn test_context_menu_raii_ungrab_and_png_render_on_xvfb() {
    let disp_n = free_display();
    let disp = format!(":{disp_n}");
    let _xvfb = ProcGuard(Some(
        Command::new("Xvfb")
            .args([&disp, "-screen", "0", "1920x1080x24", "-dpi", "192", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    ));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists());

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("X11 connect");
    let mut text = TextEngine::new(None).expect("TextEngine");
    text.set_mode(TextMode::Smooth);
    let mut icons = IconLoader::new();

    let items = vec![
        MenuItem::submenu(
            "View",
            vec![
                MenuItem::action("view_large", "Large icons").with_mark(MenuMark::Radio),
                MenuItem::action("view_details", "Details"),
            ],
        ),
        MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("terminal", "Open Terminal Here").with_icon("utilities-terminal"),
        MenuItem::action("delete", "Delete").with_danger(),
    ];

    let shot = std::env::temp_dir().join(format!("nfua-rust-lab-ctx-{}.png", std::process::id()));
    context_menu::save_menu_png(&conn, &mut text, &mut icons, &items, Some(1), 2.0, &shot).unwrap();
    assert!(shot.is_file() && std::fs::metadata(&shot).unwrap().len() > 1500);
    let _ = std::fs::remove_file(&shot);

    // Show live modal menu briefly, let it dismiss cleanly, then prove ZERO leaked grabs!
    let res = context_menu::show_context_menu(
        &conn,
        screen_num,
        &mut text,
        &mut icons,
        &items,
        200,
        200,
        2.0,
        Some(Duration::from_millis(80)),
    );
    assert_eq!(res, None);

    // Independent X11 client must immediately succeed grabbing keyboard & pointer!
    let (conn2, scr2) = RustConnection::connect(Some(&disp)).expect("X11 client2");
    let root2 = conn2.setup().roots[scr2].root;
    let kg = conn2
        .grab_keyboard(true, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(kg.status, GrabStatus::SUCCESS, "keyboard grab leaked!");
    let _ = conn2.ungrab_keyboard(x11rb::CURRENT_TIME);

    let pg = conn2
        .grab_pointer(
            true,
            root2,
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
    assert_eq!(pg.status, GrabStatus::SUCCESS, "pointer grab leaked!");
    let _ = conn2.ungrab_pointer(x11rb::CURRENT_TIME);
}
