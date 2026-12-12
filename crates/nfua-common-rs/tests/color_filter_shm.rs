use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::a11y::{self, ColorVisionMode};
use nfua_common_rs::shm_surface::{create_popup_window, ShmSurface};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, ImageFormat};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct ProcGuard(Option<Child>);
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            stop_child(&mut c);
        }
    }
}

/// Stop our own child by its PID: SIGTERM first so an Xvfb removes its own lock file and
/// socket; SIGKILL only if it hangs, and then remove the lock (and socket) that still names its
/// PID. A SIGKILLed server cannot clean up, and stale locks use up the hidden display range of
/// every later test run.
fn stop_child(c: &mut Child) {
    let pid = c.id();
    // SAFETY: plain kill(2) on the PID of our own child, which is not reaped yet.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if c.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = c.kill();
    let _ = c.wait();
    let Ok(rd) = std::fs::read_dir("/tmp") else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(n) = name.to_str().and_then(|s| s.strip_prefix(".X")?.strip_suffix("-lock")) else { continue };
        if std::fs::read_to_string(e.path()).ok().and_then(|t| t.trim().parse::<u32>().ok()) == Some(pid) {
            let _ = std::fs::remove_file(e.path());
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{n}"));
        }
    }
}

fn free_display() -> u32 {
    for d in 240..280 {
        if !PathBuf::from(format!("/tmp/.X{d}-lock")).exists()
            && !PathBuf::from(format!("/tmp/.X11-unix/X{d}")).exists()
        {
            return d;
        }
    }
    panic!("no free Xvfb display");
}

#[test]
fn shm_surface_present_applies_daltonize_when_color_filter_enabled_and_preserves_backbuffer() {
    let disp_n = free_display();
    let disp = format!(":{disp_n}");
    let _xvfb = ProcGuard(Some(
        Command::new("Xvfb")
            .args([&disp, "-screen", "0", "320x240x24", "-nolisten", "tcp"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    ));
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(xsock.exists());

    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("X11 connect");
    let depth = conn.setup().roots[screen_num].root_depth;
    let (win, gc) = create_popup_window(&conn, screen_num, 0, 0, 64, 64, EventMask::EXPOSURE).unwrap();
    conn.map_window(win).unwrap();
    conn.sync().unwrap();

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, 64, 64);
    surf.clear((220, 40, 40));

    // Off -> exact pixel present
    a11y::set_color_filter(ColorVisionMode::Off, 100);
    surf.present(&conn, win, gc, depth).unwrap();
    let img_off = conn
        .get_image(ImageFormat::Z_PIXMAP, win, 16, 16, 1, 1, !0u32)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!((img_off.data[2], img_off.data[1], img_off.data[0]), (220, 40, 40));

    // Grayscale -> presented image filtered, CPU backing buffer untouched so repeated present is idempotent
    a11y::set_color_filter(ColorVisionMode::Grayscale, 100);
    surf.present(&conn, win, gc, depth).unwrap();
    let img_gray = conn
        .get_image(ImageFormat::Z_PIXMAP, win, 16, 16, 1, 1, !0u32)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(img_gray.data[2], img_gray.data[1]);
    assert_eq!(img_gray.data[1], img_gray.data[0]);
    let b = surf.pixels();
    assert_eq!((b[2], b[1], b[0]), (220, 40, 40), "backbuffer must not be mutated in place");

    a11y::set_color_filter(ColorVisionMode::Off, 100);
    surf.release(&conn);
}
