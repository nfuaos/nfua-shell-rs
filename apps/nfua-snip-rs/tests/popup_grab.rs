//! A popup (combobox dropdown / context menu) that holds an active pointer + keyboard
//! grab when the snip hotkey fires must not swallow the first snip.
mod common;

use common::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use x11rb::protocol::Event;

/// Mimics a toolkit popup: override-redirect window + active pointer & keyboard grab;
/// a button press outside the popup closes it (unmap + ungrab) and is consumed.
struct FakePopup {
    closed: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FakePopup {
    fn open(display: &str) -> Self {
        let (conn, sn) = RustConnection::connect(Some(display)).unwrap();
        let scr = &conn.setup().roots[sn];
        let win = conn.generate_id().unwrap();
        conn.create_window(
            scr.root_depth,
            win,
            scr.root,
            100,
            100,
            300,
            200,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            scr.root_visual,
            &xproto::CreateWindowAux::new()
                .background_pixel(0x0020_4080)
                .override_redirect(1)
                .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
        )
        .unwrap();
        conn.map_window(win).unwrap();
        conn.sync().unwrap();
        let gp = conn
            .grab_pointer(
                false,
                win,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(gp.status, GrabStatus::SUCCESS);
        let gk = conn
            .grab_keyboard(false, win, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(gk.status, GrabStatus::SUCCESS);
        let closed = Arc::new(AtomicBool::new(false));
        let closed2 = closed.clone();
        let handle = std::thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(10);
            while Instant::now() < dl {
                match conn.poll_for_event() {
                    Ok(Some(Event::ButtonPress(bp))) => {
                        let inside = (0..300).contains(&bp.event_x) && (0..200).contains(&bp.event_y);
                        if !inside {
                            let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
                            let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                            let _ = conn.unmap_window(win);
                            let _ = conn.sync();
                            closed2.store(true, Ordering::SeqCst);
                            // Keep the connection alive a bit like a real app would.
                            std::thread::sleep(Duration::from_millis(1500));
                            return;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                    Err(_) => return,
                }
            }
        });
        Self { closed, handle: Some(handle) }
    }
}

impl Drop for FakePopup {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn png_count(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn first_snip_under_open_popup_grab_captures_on_first_drag() {
    let mut env = HiddenXvfb::start("snip-popup");
    env.start_daemon();
    let (conn, _sn) = RustConnection::connect(Some(&env.display)).unwrap();
    xtest_move(&conn, 1000, 900);

    let popup = FakePopup::open(&env.display);
    let before = png_count(&env.shots);

    assert_eq!(
        ipc::ask(&env.sock(), "snip watcher -", Duration::from_secs(5)),
        AskResult::Reply("ok".into())
    );
    std::thread::sleep(Duration::from_millis(80));
    let st = env.status();
    assert_eq!(st["overlay_open"], Value::Bool(true), "overlay must open under a popup grab");

    // The user's very first drag on the overlay.
    xtest_move(&conn, 1200, 1000);
    std::thread::sleep(Duration::from_millis(40));
    xtest_btn(&conn, 1, true);
    std::thread::sleep(Duration::from_millis(60));
    for i in 1..=8 {
        xtest_move(&conn, 1200 + i * 50, 1000 + i * 40);
        std::thread::sleep(Duration::from_millis(20));
    }
    xtest_btn(&conn, 1, false);
    std::thread::sleep(Duration::from_millis(400));

    assert!(popup.closed.load(Ordering::SeqCst), "fake popup should have closed on outside click");
    let st = env.status();
    assert_eq!(st["overlay_open"], Value::Bool(false), "first drag must finish the snip");
    assert_eq!(png_count(&env.shots), before + 1, "first drag must save exactly one PNG");
    drop(popup);
}

fn wait_status(env: &HiddenXvfb, key: &str, want: &Value, ms: u64) -> bool {
    let dl = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < dl {
        if &env.status()[key] == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Wait until `path` is a regular file holding exactly `1` (the marker worker is async).
fn wait_marker(path: &Path, ms: u64) -> bool {
    let dl = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < dl {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
            && fs::read(path).is_ok_and(|b| b == b"1")
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

fn mkfifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo {}", path.display());
}

/// The ready marker a caller hands the daemon is written off the grab-owning thread, never
/// blocks on a FIFO, never follows a symlink; and the overlay never keeps a half grab.
#[test]
fn ready_marker_never_blocks_the_grab_owner_and_no_half_grab() {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let mut env = HiddenXvfb::start("snip-ready");
    env.start_daemon();
    let (conn, _sn) = RustConnection::connect(Some(&env.display)).unwrap();
    let phys = PhysicalKeys::from_connection(&conn);
    let kc_esc = phys.code_for_keysym(XK_ESCAPE).unwrap_or(9);
    xtest_move(&conn, 1000, 900);

    // 1. FIFO without a reader: a blocking open would hang the daemon with both grabs held.
    let fifo = env.root.join("ready.fifo");
    mkfifo(&fifo);
    let t0 = Instant::now();
    assert_eq!(
        ipc::ask(&env.sock(), &format!("snip test {}", fifo.display()), Duration::from_secs(12)),
        AskResult::Reply("ok".into())
    );
    assert!(wait_status(&env, "overlay_open", &Value::Bool(true), 2000));
    assert!(wait_marker(&fifo, 2000), "FIFO marker path was not replaced by a regular file");
    assert!(t0.elapsed() < Duration::from_secs(10));
    xtest_key(&conn, kc_esc, 30);
    assert!(wait_status(&env, "overlay_open", &Value::Bool(false), 2000), "Esc after FIFO marker");

    // 2. FIFO with a reader: opening it for writing would succeed, but nothing may be written
    //    into the pipe; the path is replaced instead.
    let fifo2 = env.root.join("ready2.fifo");
    mkfifo(&fifo2);
    let mut reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo2)
        .unwrap();
    assert_eq!(
        ipc::ask(&env.sock(), &format!("snip test {}", fifo2.display()), Duration::from_secs(12)),
        AskResult::Reply("ok".into())
    );
    assert!(wait_marker(&fifo2, 2000), "FIFO-with-reader marker path was not replaced");
    let mut buf = [0u8; 8];
    let got = std::io::Read::read(&mut reader, &mut buf);
    assert!(
        matches!(got, Ok(0)) || got.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
        "bytes were written into the FIFO: {got:?}"
    );
    drop(reader);
    xtest_key(&conn, kc_esc, 30);
    assert!(wait_status(&env, "overlay_open", &Value::Bool(false), 2000));

    // 3. Symlink: the target is never written; the link itself is replaced.
    let victim = env.root.join("victim.txt");
    fs::write(&victim, b"keep").unwrap();
    let link = env.root.join("ready.link");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    assert_eq!(
        ipc::ask(&env.sock(), &format!("snip test {}", link.display()), Duration::from_secs(12)),
        AskResult::Reply("ok".into())
    );
    assert!(wait_marker(&link, 2000), "symlink marker path was not replaced");
    assert_eq!(fs::read(&victim).unwrap(), b"keep", "the marker followed a symlink");
    assert!(!fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    xtest_key(&conn, kc_esc, 30);
    assert!(wait_status(&env, "overlay_open", &Value::Bool(false), 2000));

    // 4. A foreign pointer grab: snip must not keep the keyboard alone. Another client can
    //    take the keyboard while the overlay is open, and once the foreign grab goes away
    //    snip takes both together.
    let (c2, s2) = RustConnection::connect(Some(&env.display)).unwrap();
    let root2 = c2.setup().roots[s2].root;
    let g = c2
        .grab_pointer(
            false,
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
    assert_eq!(g.status, GrabStatus::SUCCESS);
    assert_eq!(
        ipc::ask(&env.sock(), "snip test -", Duration::from_secs(12)),
        AskResult::Reply("ok".into())
    );
    let st = env.status();
    assert_eq!(st["overlay_open"], Value::Bool(true));
    assert_eq!(st["grab_keyboard"], Value::Bool(false));
    assert_eq!(st["grab_pointer"], Value::Bool(false));
    let mut kbd_free = false;
    for _ in 0..20 {
        let r = c2
            .grab_keyboard(false, root2, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
            .unwrap()
            .reply()
            .unwrap();
        if r.status == GrabStatus::SUCCESS {
            kbd_free = true;
            let _ = c2.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = c2.sync();
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(kbd_free, "snip kept a keyboard half grab while the pointer was taken");
    let _ = c2.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = c2.sync();
    assert!(
        wait_status(&env, "grab_pointer", &Value::Bool(true), 2000),
        "background retry did not take both grabs"
    );
    assert_eq!(env.status()["grab_keyboard"], Value::Bool(true));
    xtest_key(&conn, kc_esc, 30);
    assert!(wait_status(&env, "overlay_open", &Value::Bool(false), 2000));
    let after = c2
        .grab_pointer(
            false,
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
    assert_eq!(after.status, GrabStatus::SUCCESS, "pointer grab leaked after Esc");
    let _ = c2.ungrab_pointer(x11rb::CURRENT_TIME);
    let _ = c2.sync();
}
