//! Milestone 2 live tests: selective compositing, snapping, window memory, keys, menu, polish.

use super::*;

mod mixed_dpi;
use serde_json::json;
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::sync::{ConnectionExt as _, Int64};
use x11rb::protocol::xfixes::ConnectionExt as _;

const ALT: u32 = 0xffe9;
const CTRL: u32 = 0xffe3;
const SUPER: u32 = 0xffeb;
const NUM_LOCK: u32 = 0xff7f;
const LEFT: u32 = 0xff51;
const UP: u32 = 0xff52;
const RIGHT: u32 = 0xff53;
const DOWN: u32 = 0xff54;
const F4: u32 = 0xffc1;
const DELETE: u32 = 0xffff;
const ESCAPE: u32 = 0xff1b;
const RETURN: u32 = 0xff0d;

impl Lab {
    fn atom(&self, name: &str) -> u32 {
        self.conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
    }

    pub(crate) fn key(&self, sym: u32, down: bool) {
        let min = self.conn.setup().min_keycode;
        let n = self.conn.setup().max_keycode - min + 1;
        let map = self.conn.get_keyboard_mapping(min, n).unwrap().reply().unwrap();
        let per = usize::from(map.keysyms_per_keycode);
        let code = map.keysyms.chunks(per).position(|c| c[0] == sym).expect("key on this keyboard");
        let kind = if down { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT };
        xtest::fake_input(&self.conn, kind, min + code as u8, CURRENT_TIME, self.root, 0, 0, 0).unwrap();
        self.conn.sync().unwrap();
    }

    /// Press the keys in order, release them in reverse.
    fn chord(&self, syms: &[u32]) {
        syms.iter().for_each(|&s| self.key(s, true));
        syms.iter().rev().for_each(|&s| self.key(s, false));
        self.settle();
    }

    fn class(&self, win: Window, instance: &str, class: &str) {
        let v = format!("{instance}\0{class}\0");
        self.conn
            .change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, v.as_bytes())
            .unwrap();
    }

    fn client_status(&self, win: Window) -> Value {
        let st = self.status();
        st["clients"].as_array().unwrap().iter().find(|c| c["window"] == win).cloned().unwrap_or(Value::Null)
    }

    /// Only a redirected window has a pixmap that can be named; this asks the server, not the WM.
    fn redirected(&self, win: Window) -> bool {
        let p = self.conn.generate_id().unwrap();
        let ok = self.conn.composite_name_window_pixmap(win, p).unwrap().check().is_ok();
        if ok {
            self.conn.free_pixmap(p).unwrap();
        }
        ok
    }

    fn fill(&self, win: Window, colour: u32) {
        let gc = self.conn.generate_id().unwrap();
        self.conn.create_gc(gc, win, &CreateGCAux::new().foreground(colour)).unwrap();
        let all = Rectangle { x: 0, y: 0, width: 4000, height: 3000 };
        self.conn.poly_fill_rectangle(win, gc, &[all]).unwrap();
        self.conn.free_gc(gc).unwrap();
        self.conn.sync().unwrap();
    }

    fn child(&self, parent: Window, w: u16, h: u16) -> Window {
        let c = self.conn.generate_id().unwrap();
        self.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT, c, parent, 0, 0, w, h, 0, WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT, &CreateWindowAux::new().background_pixel(0x0000ff),
            )
            .unwrap();
        self.conn.map_window(c).unwrap();
        c
    }

    /// Announce `n` frame counters on `win` (two = the extended protocol) and return them.
    fn counters(&self, win: Window, n: usize) -> Vec<u32> {
        self.conn.sync_initialize(3, 1).unwrap().reply().unwrap();
        let ids: Vec<u32> = (0..n)
            .map(|_| {
                let id = self.conn.generate_id().unwrap();
                self.conn.sync_create_counter(id, Int64 { hi: 0, lo: 0 }).unwrap();
                id
            })
            .collect();
        let prop = self.atom("_NET_WM_SYNC_REQUEST_COUNTER");
        self.conn.change_property32(PropMode::REPLACE, win, prop, AtomEnum::CARDINAL, &ids).unwrap();
        ids
    }

    fn count(&self, counter: u32, value: u32) {
        self.conn.sync_set_counter(counter, Int64 { hi: 0, lo: value }).unwrap();
        self.conn.sync().unwrap();
    }

    /// An embedding client with the full signature, 800x600 at 400,300: `(window, child, counters)`.
    fn embedder(&self, n: usize) -> (Window, Window, Vec<u32>) {
        self.conn.composite_query_version(0, 4).unwrap().reply().unwrap();
        let win = self.raw_window(400, 300, 800, 600);
        self.user_position(win, 400, 300);
        let counters = self.counters(win, n);
        let kid = self.child(win, 800, 600);
        self.map_managed(win);
        (win, kid, counters)
    }
}

// -------------------------------------------------------------------------------------------------
// Selective compositing
// -------------------------------------------------------------------------------------------------

#[test]
fn signature_client_is_redirected_and_released_for_fullscreen() {
    let lab = Lab::new("composite");
    let plain = lab.normal(2400, 300, 600, 400);
    let (win, kid, counters) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    assert_eq!(lab.client_status(win)["composite"], "manual");
    assert!(!lab.redirected(plain), "everything else stays direct");
    assert!(!lab.redirected(lab.parent(win)) && !lab.redirected(lab.parent(plain)), "root children too");
    until("the first picture", || lab.pixel(800, 700) == 0x0000ff);

    // While the counter is odd nothing half-painted is shown; the even value shows the frame.
    // (The safety fallback is 50 ms, so only a late look could see the first colour.)
    lab.count(counters[1], 1);
    lab.fill(kid, 0xffffff);
    lab.fill(kid, 0x123456);
    lab.count(counters[1], 2);
    until("the finished frame", || lab.pixel(800, 700) == 0x123456);
    assert_eq!(lab.pixel(400, 600), 0x4c4e51, "the border is not painted over");

    // A client that never finishes its frame is shown by the fallback.
    lab.count(counters[1], 3);
    lab.fill(kid, 0x654321);
    until("the fallback", || lab.pixel(800, 700) == 0x654321);
    lab.count(counters[1], 4);

    // Fullscreen: direct at once. The pixel is there right after drawing, with no WM in between.
    let full = lab.a._NET_WM_STATE_FULLSCREEN;
    lab.change_state(win, 1, full, 0);
    assert!(!lab.redirected(win), "a fullscreen window is never redirected");
    assert_eq!(lab.client_status(win)["composite"], Value::Null);
    lab.conn.configure_window(kid, &ConfigureWindowAux::new().width(3840).height(2160)).unwrap();
    lab.settle();
    assert!(!lab.redirected(win));
    signal(&lab.wms[0], libc::SIGSTOP);
    for colour in [0x00aa11, 0x22bb00] {
        lab.fill(kid, colour);
        assert_eq!(lab.pixel(1900, 1000), colour, "direct drawing");
    }
    signal(&lab.wms[0], libc::SIGCONT);

    // And back.
    lab.conn.configure_window(kid, &ConfigureWindowAux::new().width(800).height(600)).unwrap();
    lab.change_state(win, 0, full, 0);
    until("the redirect after fullscreen", || lab.redirected(win));
    lab.fill(kid, 0x778899);
    until("the window picture", || lab.pixel(800, 700) == 0x778899);

    // Minimizing, switching desktops and withdrawing end it too; it returns with the window.
    lab.message(win, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert_eq!(lab.client_status(win)["composite"], Value::Null);
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    until("the redirect after restoring", || lab.redirected(win));
    lab.conn.unmap_window(win).unwrap();
    until("withdrawal", || !lab.client_list().contains(&win));
    lab.map_managed(win);
    until("the redirect after remapping", || lab.redirected(win));
}

/// The point of it all: a client that clears and then paints must never be seen half-painted.
#[test]
fn half_painted_frames_never_reach_the_screen() {
    let lab = Lab::new("flicker");
    let (win, kid, counters) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    let mut value = 0;
    // How often a second connection sees the cleared window while 40 frames are painted.
    let mut blanks = || {
        lab.fill(kid, 0x2244aa);
        until("a settled picture", || lab.pixel(800, 700) == 0x2244aa);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let (conn, _) = x11rb::connect(Some(&lab.display)).unwrap();
                let mut seen = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let img = conn.get_image(ImageFormat::Z_PIXMAP, lab.root, 800, 700, 1, 1, !0).unwrap().reply();
                    seen += usize::from(img.unwrap().data[..3] == [0xff; 3]);
                }
                seen
            });
            for _ in 0..40 {
                lab.count(counters[1], value + 1);
                lab.fill(kid, 0xffffff);
                sleep(Duration::from_millis(6));
                lab.fill(kid, 0x2244aa);
                value += 2;
                lab.count(counters[1], value);
                sleep(Duration::from_millis(2));
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            watch.join().unwrap()
        })
    };
    assert_eq!(blanks(), 0, "frame-synced");
    assert!(lab.cli(&["--set", "selective_composite_auto", "false"]).status.success());
    until("direct drawing", || !lab.redirected(win));
    assert!(blanks() > 0, "the same client flickers without it, so the check can see it");
}

/// An embedded child paints on its own: it has cleared and not yet repainted when the parent's counter says
/// "finished", and does the same again while the counter rests. The gap may never be seen.
#[test]
fn a_child_repainting_across_the_counter_is_never_seen_half_painted() {
    for backend in ["copy", "glx", "present"] {
        repaint_across_the_counter(backend);
    }
}

fn repaint_across_the_counter(backend: &str) {
    const BLANK: u32 = 0xffffff;
    let lab = Lab::with("settle", json!({"selective_composite_backend": backend}));
    let (win, kid, counters) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    // Returns how long the cleared window really stood there.
    let repaint = |between: &dyn Fn()| {
        let start = Instant::now();
        lab.fill(kid, BLANK);
        between();
        // As long as the two passes of a real web view are apart.
        sleep(Duration::from_millis(8));
        lab.fill(kid, 0x2244aa);
        start.elapsed()
    };
    let mut value = 0;
    let mut round = || {
        lab.fill(kid, 0x2244aa);
        until("a settled picture", || lab.pixel(800, 890) == 0x2244aa);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let (conn, _) = x11rb::connect(Some(&lab.display)).unwrap();
                let mut seen = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // Near the lower edge, which such clients paint last.
                    let img = conn.get_image(ImageFormat::Z_PIXMAP, lab.root, 800, 890, 1, 1, !0).unwrap().reply();
                    seen += usize::from(img.unwrap().data[..3] == [0xff; 3]);
                }
                seen
            });
            let mut slowest = Duration::ZERO;
            for i in 0..40u32 {
                lab.count(counters[1], value + 1);
                value += 2;
                slowest = slowest.max(repaint(&|| lab.count(counters[1], value)));
                let answered = answers(&lab, win, value);
                assert_eq!(answered.last().map(|a| a.0), Some(value));
                if i % 2 == 0 {
                    sleep(Duration::from_millis(18));
                    slowest = slowest.max(repaint(&|| ()));
                    sleep(Duration::from_millis(18));
                }
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            (watch.join().unwrap(), slowest)
        })
    };
    // A machine too busy to keep the client's own timing proves nothing: try again.
    let fair = (0..5).map(|_| round()).find(|(_, slowest)| *slowest < Duration::from_millis(12));
    assert_eq!(fair.expect("a round with the intended timing").0, 0, "{backend}");
}

/// Counter values answered with `_NET_WM_FRAME_DRAWN` on `win`, each with its arrival time.
fn answers(lab: &Lab, win: Window, until_value: u32) -> Vec<(u32, Instant)> {
    let (drawn, timings) = (lab.atom("_NET_WM_FRAME_DRAWN"), lab.atom("_NET_WM_FRAME_TIMINGS"));
    let (mut got, mut timed) = (Vec::new(), 0);
    let end = Instant::now() + Duration::from_secs(5);
    while timed < until_value {
        assert!(Instant::now() < end, "no answer for frame {until_value}, got {got:?}");
        let Some(Event::ClientMessage(m)) = lab.conn.poll_for_event().unwrap() else {
            sleep(Duration::from_millis(1));
            continue;
        };
        let d = m.data.as_data32();
        if m.window == win && m.type_ == drawn {
            assert!((d[2], d[3]) != (0, 0) && d[1] == 0, "timestamp and high half: {d:?}");
            got.push((d[0], Instant::now()));
        } else if m.window == win && m.type_ == timings {
            assert_eq!(got.last().map(|g| g.0), Some(d[0]), "timings follow the same frame");
            timed = d[0];
        }
    }
    got
}

/// `_NET_WM_FRAME_DRAWN` in `_NET_SUPPORTED` makes toolkits wait for it after every frame, so it has to
/// reach every window with an extended counter and not only the redirected ones.
#[test]
fn every_finished_frame_is_answered_for_every_kind_of_window() {
    let mut lab = Lab::new("framedrawn");
    let supported = lab.prop32(lab.root, lab.a._NET_SUPPORTED);
    for name in ["_NET_WM_FRAME_DRAWN", "_NET_WM_FRAME_TIMINGS"] {
        assert!(supported.contains(&lab.atom(name)), "{name}");
    }
    let (redirected, kid, rc) = lab.embedder(2);
    until("the redirect", || lab.redirected(redirected));
    let plain = lab.raw_window(2000, 300, 300, 200);
    let pc = lab.counters(plain, 2);
    lab.map_managed(plain);
    // A menu: never managed, already finished its first frame before it is mapped.
    let menu = lab.raw_window(2000, 900, 300, 200);
    lab.conn.change_window_attributes(menu, &ChangeWindowAttributesAux::new().override_redirect(1)).unwrap();
    let mc = lab.counters(menu, 2);
    lab.count(mc[1], 2);
    lab.map(menu);
    assert_eq!(answers(&lab, menu, 2)[0].0, 2, "a frame from before the map");
    assert!(!lab.client_list().contains(&menu));
    // Embedded somewhere else than in one of our frames.
    let host = lab.normal(2600, 300, 400, 300);
    let plug = lab.raw_window(0, 0, 200, 100);
    let gc = lab.counters(plug, 2);
    lab.conn.reparent_window(plug, host, 0, 0).unwrap();
    lab.map(plug);
    lab.settle();

    for (win, counter) in [(redirected, rc[1]), (plain, pc[1]), (menu, mc[1]), (plug, gc[1])] {
        lab.count(counter, 5);
        if win == redirected {
            lab.fill(kid, 0x123456);
        }
        lab.settle();
        lab.count(counter, 6);
        let first = answers(&lab, win, 6);
        assert!(first.iter().all(|a| a.0 == 6), "nothing is answered while painting: {first:?}");
        // A client that draws as fast as it is let: held to the display's pace, not slower.
        let start = Instant::now();
        for v in (8..=26).step_by(2) {
            lab.count(counter, v - 1);
            if win == redirected {
                lab.fill(kid, v);
            }
            lab.count(counter, v);
            answers(&lab, win, v);
        }
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_millis(600), "10 frames: {took:?}");
    }

    // The WM goes away: whoever still waits is let go.
    lab.count(mc[1], 28);
    lab.events();
    lab.stop_wm(0);
    answers(&lab, menu, 28);
}

/// The wanted backend where it works, plain copies by the server where it does not.
#[test]
fn every_backend_shows_finished_frames_or_falls_back_to_copies() {
    let check = |lab: &Lab, backend: &str| {
        let (win, kid, counters) = lab.embedder(2);
        until("the redirect", || lab.redirected(win));
        let st = lab.client_status(win);
        assert_eq!((&st["composite"], &st["backend"]), (&json!("manual"), &json!(backend)));
        assert_eq!(st["vblank"], backend != "copy");
        for v in [2, 4, 6] {
            lab.count(counters[1], v - 1);
            lab.fill(kid, 0xffffff);
            lab.fill(kid, 0x102030 * v);
            lab.count(counters[1], v);
            answers(lab, win, v);
            until("the finished frame", || lab.pixel(800, 700) == 0x102030 * v);
        }
    };
    let wants = |backend: &str| json!({"selective_composite_backend": backend});
    check(&Lab::new("auto"), "present");
    check(&Lab::with("copy", wants("copy")), "copy");
    check(&Lab::with("present", wants("present")), "present");
    // Present needs XFixes regions here.
    for (tag, extension, backend) in [
        ("nopresent", "XFIXES", "present"), ("noauto", "XFIXES", "auto"), ("noglx", "GLX", "glx"),
    ] {
        let mut lab = Lab::server(tag, &["-extension", extension]);
        lab.configure(wants(backend));
        lab.start_wm(&[]);
        check(&lab, "copy");
    }
}

/// The OpenGL way, with the software renderer. Needs one that can use pixmaps as textures.
#[test]
fn frames_are_shown_through_opengl() {
    let lab = Lab::with("glx", json!({"selective_composite_backend": "glx"}));
    let plain = lab.normal(2400, 300, 600, 400);
    let maps = || fs::read_to_string(format!("/proc/{}/maps", lab.wms[0].id())).unwrap();
    assert!(!maps().contains("libGL"), "nothing is loaded before the first redirect");
    let (win, kid, counters) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    assert_eq!(lab.client_status(plain)["backend"], Value::Null);
    if lab.client_status(win)["backend"] != "glx" {
        eprintln!("NOT TESTED: no usable GLX on the private server");
        return;
    }
    assert!(maps().contains("libGL"));

    // Whole frames only, the right way up, without touching the border.
    let paint = |gc: u32, colour: u32, r: Rectangle| {
        lab.conn.change_gc(gc, &ChangeGCAux::new().foreground(colour)).unwrap();
        lab.conn.poly_fill_rectangle(kid, gc, &[r]).unwrap();
    };
    let gc = lab.conn.generate_id().unwrap();
    lab.conn.create_gc(gc, kid, &CreateGCAux::new()).unwrap();
    let corner = |x, y| Rectangle { x, y, width: 100, height: 100 };
    for v in [2, 4, 6] {
        lab.count(counters[1], v - 1);
        lab.fill(kid, 0xffffff);
        lab.fill(kid, 0x102030 * v);
        paint(gc, 0xaa0000, corner(0, 0));
        paint(gc, 0x00bb00, corner(700, 500));
        lab.count(counters[1], v);
        answers(&lab, win, v);
        until("the finished frame", || lab.pixel(800, 700) == 0x102030 * v);
        assert_eq!((lab.pixel(410, 370), lab.pixel(1190, 950)), (0xaa0000, 0x00bb00));
        assert_eq!(lab.pixel(400, 600), 0x4c4e51, "the border");
    }
    // A small change leaves the rest alone.
    paint(gc, 0x0000cc, corner(0, 500));
    lab.conn.sync().unwrap();
    until("the changed part", || lab.pixel(410, 950) == 0x0000cc);
    assert_eq!((lab.pixel(410, 370), lab.pixel(800, 700)), (0xaa0000, 0x102030 * 6));

    // Uncovered parts come from the last finished frame, not from what the client is painting.
    let over = lab.normal(700, 600, 300, 300);
    assert_eq!(lab.pixel(800, 700), 0x008000);
    lab.conn.destroy_window(over).unwrap();
    until("the uncovered part", || lab.pixel(800, 700) == 0x102030 * 6 && lab.pixel(705, 605) == 0x102030 * 6);

    // Many sizes in a row: every one is shown, nothing stays behind on the server.
    let resources = || {
        use x11rb::protocol::res::ConnectionExt as _;
        lab.conn.res_query_version(1, 2).unwrap().reply().unwrap();
        let all = lab.conn.res_query_clients().unwrap().reply().unwrap().clients;
        let of = |c: &x11rb::protocol::res::Client| {
            let used = lab.conn.res_query_client_resources(c.resource_base).unwrap().reply().unwrap().types;
            used.iter().map(|t| t.count).sum::<u32>()
        };
        all.iter().filter(|c| c.resource_base != lab.conn.setup().resource_id_base).map(of).sum::<u32>()
    };
    let resize = |w: u32, h: u32, colour: u32| {
        lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [0xc00, 0, 0, w, h]);
        lab.conn.configure_window(kid, &ConfigureWindowAux::new().width(w).height(h)).unwrap();
        lab.fill(kid, colour);
        let (right, bottom) = (402 + w as i32 - 3, 362 + h as i32 - 3);
        until("the new size", || lab.pixel(right, bottom) == colour && lab.pixel(410, 370) == colour);
    };
    resize(1000, 700, 0x996633);
    resize(800, 600, 0x336699);
    let before = resources();
    for i in 0..10u32 {
        resize(900 + 10 * i, 650, 0x100000 + i);
    }
    resize(800, 600, 0x336699);
    until("no leftovers", || resources() <= before);
    assert_eq!(lab.client_status(win)["backend"], "glx");

    // Fullscreen is direct; afterwards it starts over.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert!(!lab.redirected(win));
    assert_eq!(lab.client_status(win)["backend"], Value::Null);
    lab.change_state(win, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    until("the redirect after fullscreen", || lab.redirected(win));
    lab.fill(kid, 0x778899);
    until("the window picture", || lab.pixel(800, 700) == 0x778899);
    assert_eq!(lab.client_status(win)["backend"], "glx");

    // The setting works on windows that are already there.
    for backend in ["present", "copy", "glx", "auto"] {
        assert!(lab.cli(&["--set", "selective_composite_backend", backend]).status.success());
        let now = if backend == "auto" { "present" } else { backend };
        until("the other backend", || lab.redirected(win) && lab.client_status(win)["backend"] == now);
        lab.fill(kid, 0x445566);
        until("its first frame", || lab.pixel(800, 700) == 0x445566);
        lab.fill(kid, 0x778899);
        until("its next frame", || lab.pixel(800, 700) == 0x778899);
    }
}

/// A frame touches only what changed on the screen. The rest of the target keeps even what somebody else
/// painted there.
#[test]
fn only_the_changed_part_is_shown_again() {
    for backend in ["auto", "copy"] {
        let lab = Lab::with("dirty", json!({"selective_composite_backend": backend}));
        let (win, kid, counters) = lab.embedder(2);
        until("the redirect", || lab.redirected(win));
        lab.fill(kid, 0x2244aa);
        until("the first picture", || lab.pixel(800, 700) == 0x2244aa);
        sleep(Duration::from_millis(150));
        // The target is the lowest window in the frame.
        let back = lab.conn.query_tree(lab.parent(win)).unwrap().reply().unwrap().children[0];
        assert_ne!(back, win);
        let paint = |w: Window, colour: u32, x: i16, y: i16| {
            let gc = lab.conn.generate_id().unwrap();
            lab.conn.create_gc(gc, w, &CreateGCAux::new().foreground(colour)).unwrap();
            lab.conn.poly_fill_rectangle(w, gc, &[Rectangle { x, y, width: 50, height: 50 }]).unwrap();
            lab.conn.free_gc(gc).unwrap();
            lab.conn.sync().unwrap();
        };
        paint(back, 0xff00ff, 600, 400);
        let (left, top, ..) = lab.inner(win);
        let at = |x: i32, y: i32| lab.pixel(left + x, top + y);
        assert_eq!(at(620, 420), 0xff00ff, "the mark is visible");
        for v in 1..=10u32 {
            lab.count(counters[1], 2 * v - 1);
            paint(kid, 0x101010 * v, 20, 20);
            // Two frames close together: the second carries the part of the first as well.
            lab.count(counters[1], 2 * v);
            paint(kid, 0x080808 * v, 120, 20);
            until("the changed parts", || at(30, 30) == 0x101010 * v && at(130, 30) == 0x080808 * v);
            assert_eq!(at(620, 420), 0xff00ff, "{backend}: frame {v} left the rest of the window alone");
        }
        lab.fill(kid, 0x2244aa);
        until("a whole frame", || at(620, 420) == 0x2244aa && at(30, 30) == 0x2244aa);
    }
}

/// The server's own clears are a blank picture between two passes of a client with a full-size child.
#[test]
fn the_server_does_not_clear_redirected_embedders() {
    let lab = Lab::new("noclear");
    // Whether clearing `w` at this place of it changes what was painted there.
    let cleared = |w: Window, x: i16, y: i16| {
        lab.fill(w, 0x654321);
        lab.conn.clear_area(false, w, x, y, 10, 10).unwrap();
        let img = lab.conn.get_image(ImageFormat::Z_PIXMAP, w, x, y, 1, 1, !0).unwrap().reply().unwrap();
        img.data[..3] != [0x21, 0x43, 0x65]
    };
    let (win, kid, _) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    lab.settle();
    assert!(!cleared(kid, 100, 100), "the embedded child");
    // Leave a strip of the client itself visible; the child still counts as filling it.
    lab.conn.configure_window(kid, &ConfigureWindowAux::new().height(570)).unwrap();
    lab.settle();
    assert!(lab.redirected(win) && !cleared(win, 100, 585), "the client");
    // One that comes later, and a small one that is none of our business.
    let (late, small) = (lab.child(win, 800, 600), lab.child(win, 80, 60));
    lab.settle();
    until("the late child", || !cleared(late, 100, 100));
    assert!(cleared(small, 10, 10));

    // Not redirected, or redirected only because it is listed: untouched.
    let plain = lab.normal(2000, 300, 300, 200);
    assert!(cleared(plain, 100, 100));
    assert!(lab.cli(&["--set", "selective_composite_classes", "tool"]).status.success());
    let listed = lab.raw_window(2000, 900, 300, 200);
    lab.class(listed, "tool", "Tool");
    lab.map_managed(listed);
    until("the listed class", || lab.redirected(listed));
    lab.settle();
    assert!(cleared(listed, 100, 100));
}

/// A client can resize itself past the window manager. The cached off-screen pixmap has to follow.
#[test]
fn a_pixmap_replaced_behind_the_window_managers_back_is_let_go() {
    for backend in ["present", "copy", "glx"] {
        let lab = Lab::with("bypass", json!({"selective_composite_backend": backend}));
        let (win, kid, _) = lab.embedder(2);
        until("the redirect", || lab.redirected(win));
        lab.fill(kid, 0x2244aa);
        until("the first picture", || lab.pixel(800, 700) == 0x2244aa);
        let direct = |on: u32| {
            let aux = ChangeWindowAttributesAux::new().override_redirect(on);
            lab.conn.change_window_attributes(win, &aux).unwrap();
        };
        // There and back again: the size ends as it was, the pixmap is another one.
        direct(1);
        for (w, colour) in [(700, 0x336699), (800, 0x996633)] {
            lab.conn.configure_window(win, &ConfigureWindowAux::new().width(w)).unwrap();
            lab.settle();
            lab.fill(kid, colour);
            until("the new pixmap", || lab.pixel(800, 700) == colour);
        }
        direct(0);
        // Withdrawn and mapped again by the client.
        lab.conn.unmap_window(win).unwrap();
        until("the withdrawal", || !lab.client_list().contains(&win));
        lab.map_managed(win);
        until("the redirect after the remap", || lab.redirected(win));
        lab.fill(kid, 0x778899);
        let (x, y, w, h) = lab.inner(win);
        until("the picture after the remap", || lab.pixel(x + w / 2, y + h / 2) == 0x778899);
        lab.settle();
    }
}

/// The server throws out the OpenGL connection: the window goes on with copies, the window manager with it.
#[test]
fn a_lost_opengl_connection_is_survived() {
    use x11rb::protocol::res::{ClientIdSpec, ConnectionExt as _};
    // With the connection lost between two frames, and in the middle of many.
    for busy in [false, true] {
        let mut lab = Lab::with("glxlost", json!({"selective_composite_backend": "glx"}));
        let (win, kid, _) = lab.embedder(2);
        until("the redirect", || lab.redirected(win));
        if lab.client_status(win)["backend"] != "glx" {
            eprintln!("NOT TESTED: no usable GLX on the private server");
            return;
        }
        lab.fill(kid, 0x123456);
        until("a frame", || lab.pixel(800, 700) == 0x123456);
        // Connections of the window manager's process: the one that owns the frame, and the other one.
        lab.conn.res_query_version(1, 2).unwrap().reply().unwrap();
        let mask = !lab.conn.setup().resource_id_mask;
        let spec = ClientIdSpec { client: 0, mask: x11rb::protocol::res::ClientIdMask::LOCAL_CLIENT_PID };
        let ids = lab.conn.res_query_client_ids(&[spec]).unwrap().reply().unwrap().ids;
        let (pid, main) = (lab.wms[0].id(), lab.parent(win) & mask);
        let others: Vec<u32> =
            ids.iter().filter(|i| i.value == [pid]).map(|i| i.spec.client & mask).filter(|&b| b != main).collect();
        assert_eq!(others.len(), 1, "one connection for OpenGL");
        for i in 0..40 {
            if busy {
                lab.fill(kid, 0x010101 * i);
                sleep(Duration::from_millis(3));
            }
            if i == 20 {
                // Xlib's first resource is the default graphics context.
                lab.conn.kill_client(others[0]).unwrap().check().unwrap();
            }
        }
        lab.fill(kid, 0x654321);
        until("a frame without OpenGL", || lab.pixel(800, 700) == 0x654321);
        assert_eq!(lab.client_status(win)["backend"], "copy");
        // Resizing, other backends and asking for OpenGL again are all fine.
        lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [0xc00, 0, 0, 900, 650]);
        lab.conn.configure_window(kid, &ConfigureWindowAux::new().width(900).height(650)).unwrap();
        for (backend, now) in [("present", "present"), ("glx", "copy")] {
            assert!(lab.cli(&["--set", "selective_composite_backend", backend]).status.success());
            until("the other backend", || lab.redirected(win) && lab.client_status(win)["backend"] == now);
            lab.fill(kid, 0x445566);
            until("its frame", || lab.pixel(800, 700) == 0x445566);
            lab.fill(kid, 0x778899);
            until("its next frame", || lab.pixel(800, 700) == 0x778899);
        }
        signal(&lab.wms[0], libc::SIGTERM);
        assert_eq!(wait_exit(&mut lab.wms[0], Duration::from_secs(5)), Some(0), "a clean end");
        assert!(!lab.redirected(win));
    }
}

/// With OpenGL in use the window manager still lets go of everything, and never outlives its server.
#[test]
fn opengl_frames_do_not_stand_in_the_way_of_a_clean_end() {
    let mut lab = Lab::with("glxend", json!({"selective_composite_backend": "glx"}));
    let (win, kid, _) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    lab.fill(kid, 0x123456);
    until("a frame", || lab.pixel(800, 700) == 0x123456);
    lab.stop_wm(0);
    assert!(!lab.redirected(win));
    lab.start_wm(&[]);
    until("the redirect by the next WM", || lab.redirected(win));
    lab.fill(kid, 0x654321);
    until("a frame by the next WM", || lab.pixel(800, 700) == 0x654321);
    // Not SIGKILL: that would leave the display's lock file behind.
    signal(&lab.xvfb, libc::SIGTERM);
    assert!(wait_exit(&mut lab.wms[1], Duration::from_secs(5)).is_some(), "ends with the server");
}


#[test]
fn only_the_full_signature_or_a_listed_class_matches() {
    let mut lab = Lab::new("signature");
    lab.conn.composite_query_version(0, 4).unwrap().reply().unwrap();
    // Full-size child without a counter; counter without a child.
    let bare = lab.raw_window(100, 100, 400, 300);
    lab.child(bare, 400, 300);
    lab.map_managed(bare);
    let alone = lab.raw_window(600, 100, 400, 300);
    lab.class(alone, "tool", "Tool");
    lab.counters(alone, 1);
    lab.map_managed(alone);
    let small = lab.child(alone, 200, 300);
    lab.settle();
    assert!(!lab.redirected(bare) && !lab.redirected(alone));

    // The embedded window grows later, and goes again.
    lab.conn.configure_window(small, &ConfigureWindowAux::new().width(400)).unwrap();
    until("the late child to count", || lab.redirected(alone));
    lab.conn.unmap_window(small).unwrap();
    until("the redirect to end with it", || !lab.redirected(alone));
    lab.conn.map_window(small).unwrap();
    until("the child again", || lab.redirected(alone));

    // The client asks for direct drawing.
    let bypass = lab.atom("_NET_WM_BYPASS_COMPOSITOR");
    lab.conn.change_property32(PropMode::REPLACE, alone, bypass, AtomEnum::CARDINAL, &[1]).unwrap();
    until("bypass", || !lab.redirected(alone));
    lab.conn.delete_property(alone, bypass).unwrap();
    until("no bypass", || lab.redirected(alone));

    // Borderless and as large as the monitor: treated like fullscreen.
    let m = lab.a._MOTIF_WM_HINTS;
    lab.conn.change_property32(PropMode::REPLACE, alone, m, m, &[2, 0, 0, 0, 0]).unwrap();
    for w in [alone, small] {
        let aux = ConfigureWindowAux::new().x(0).y(0).width(3840).height(2160);
        lab.conn.configure_window(w, &aux).unwrap();
    }
    until("direct drawing in borderless mode", || lab.inner(alone) == (0, 0, 3840, 2160) && !lab.redirected(alone));
    let aux = ConfigureWindowAux::new().x(600).y(100).width(400).height(300);
    lab.conn.configure_window(alone, &aux).unwrap();
    until("a window again", || lab.redirected(alone));

    // Automatic detection off, then the class list.
    assert!(lab.cli(&["--set", "selective_composite_auto", "false"]).status.success());
    until("auto off", || !lab.redirected(alone));
    assert!(lab.cli(&["--set", "selective_composite_classes", "tool"]).status.success());
    until("the listed class", || lab.redirected(alone) && !lab.redirected(bare));

    // The WM going away leaves nothing redirected, cleanly or not.
    lab.stop_wm(0);
    assert!(!lab.redirected(alone));
    lab.start_wm(&[]);
    until("the redirect by the next WM", || lab.redirected(alone));
    signal(&lab.wms[1], libc::SIGKILL);
    until("the server to clean up", || !lab.redirected(alone));
}

#[test]
fn redirected_window_survives_covering_resizing_and_other_depths() {
    let lab = Lab::new("expose");
    let (win, kid, counters) = lab.embedder(1);
    let sync = lab.atom("_NET_WM_SYNC_REQUEST");
    lab.conn
        .change_property32(PropMode::REPLACE, win, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &[sync])
        .unwrap();
    until("the redirect", || lab.redirected(win));
    lab.fill(kid, 0x336699);
    until("the picture", || lab.pixel(800, 700) == 0x336699);

    // Covered and uncovered: the copy target is repaired from the pixmap.
    let over = lab.normal(700, 600, 300, 300);
    assert_eq!(lab.pixel(800, 700), 0x008000);
    lab.conn.destroy_window(over).unwrap();
    until("the uncovered part", || lab.pixel(800, 700) == 0x336699 && lab.pixel(705, 605) == 0x336699);

    // A resize announces itself to the client, then shows the new size.
    lab.events();
    lab.message(win, lab.a._NET_MOVERESIZE_WINDOW, [0xc00, 0, 0, 1000, 700]);
    let asked = lab.events().into_iter().find_map(|e| match e {
        Event::ClientMessage(m) if m.data.as_data32()[0] == sync => Some(m.data.as_data32()),
        _ => None,
    });
    let d = asked.expect("_NET_WM_SYNC_REQUEST");
    assert_eq!((d[2], d[3], d[4]), (1, 0, 0), "next value of the basic counter");
    lab.conn.configure_window(kid, &ConfigureWindowAux::new().width(1000).height(700)).unwrap();
    lab.fill(kid, 0x996633);
    lab.count(counters[0], d[2]);
    until("the new size", || lab.pixel(1400, 1060) == 0x996633 && lab.pixel(410, 370) == 0x996633);
    assert_eq!(lab.outer(win), (400, 300, 1004, 764));

    // A 32-bit client in the 24-bit frame goes through a format conversion.
    let deep = lab.conn.setup().roots[0].allowed_depths.iter().find(|d| d.depth == 32).expect("32-bit visuals");
    let visual = deep.visuals[0].visual_id;
    let (map, argb) = (lab.conn.generate_id().unwrap(), lab.conn.generate_id().unwrap());
    lab.conn.create_colormap(ColormapAlloc::NONE, map, lab.root, visual).unwrap();
    let aux = CreateWindowAux::new().colormap(map).border_pixel(0).background_pixel(0x80ff_0000);
    lab.conn
        .create_window(32, argb, lab.root, 2000, 300, 400, 300, 0, WindowClass::INPUT_OUTPUT, visual, &aux)
        .unwrap();
    lab.user_position(argb, 2000, 300);
    lab.counters(argb, 1);
    let kid = lab.conn.generate_id().unwrap();
    lab.conn
        .create_window(32, kid, argb, 0, 0, 400, 300, 0, WindowClass::INPUT_OUTPUT, visual, &aux)
        .unwrap();
    lab.conn.map_window(kid).unwrap();
    lab.map_managed(argb);
    until("the converted picture", || lab.redirected(argb) && lab.pixel(2200, 500) == 0xff0000);
    lab.fill(kid, 0x8000_ff00);
    until("converted updates", || lab.pixel(2200, 500) == 0x00ff00);

    // Sudden death of a redirected client leaves the WM fine.
    lab.conn.destroy_window(argb).unwrap();
    until("cleanup", || lab.client_list() == [win]);
    assert!(lab.redirected(win));
}

// -------------------------------------------------------------------------------------------------
// Snapping, resize ring
// -------------------------------------------------------------------------------------------------

#[test]
fn super_arrows_snap_and_restore_exactly() {
    let lab = Lab::with("snapkeys", json!({"key_bindings": true}));
    lab.dock();
    let win = lab.normal(400, 300, 800, 600);
    let floating = (400, 300, 804, 664);
    let press = |k: u32, want: (i32, i32, i32, i32)| {
        lab.chord(&[SUPER, k]);
        assert_eq!(lab.outer(win), want, "key {k:#x}");
    };
    press(LEFT, (0, 0, 1920, 2080));
    assert_eq!(lab.inner(win), (2, 62, 1916, 2016), "borders stay");
    press(LEFT, (1920, 0, 1920, 2080)); // one monitor: around to the other side
    press(LEFT, floating);
    press(RIGHT, (1920, 0, 1920, 2080));
    press(UP, (1920, 0, 1920, 1040));
    press(LEFT, (0, 0, 1920, 1040));
    press(UP, (0, 0, 3840, 2080));
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
    press(DOWN, floating);
    press(UP, (0, 0, 3840, 2080));
    press(RIGHT, (1920, 0, 1920, 2080));
    assert!(!lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
    press(DOWN, (1920, 1040, 1920, 1040));

    // Fullscreen and back keeps the zone; a client's own request does not break it.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    press(LEFT, (0, 0, 3840, 2160));
    lab.change_state(win, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.conn.configure_window(win, &ConfigureWindowAux::new().x(5).y(5).width(300).height(300)).unwrap();
    lab.settle();
    assert_eq!(lab.outer(win), (1920, 1040, 1920, 1040));

    lab.chord(&[SUPER, DOWN]);
    assert_eq!(lab.prop32(win, lab.a.WM_STATE)[0], 3, "minimized from the bottom quarter");
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.outer(win), (1920, 1040, 1920, 1040));

    // A fixed-size window does not snap.
    let fixed = lab.raw_window(100, 100, 300, 200);
    let mut h = WmSizeHints::new();
    h.position = Some((WmSizeHintsSpecification::UserSpecified, 100, 100));
    (h.min_size, h.max_size) = (Some((300, 200)), Some((300, 200)));
    h.set_normal_hints(&lab.conn, fixed).unwrap();
    lab.map_managed(fixed);
    for k in [LEFT, RIGHT, UP] {
        lab.chord(&[SUPER, k]);
        assert_eq!(lab.outer(fixed), (100, 100, 304, 264));
    }
}

#[test]
fn snapped_window_survives_a_wm_restart() {
    let mut lab = Lab::with("snaprestart", json!({"key_bindings": true}));
    let dock = lab.dock();
    let win = lab.normal(400, 300, 800, 600);
    lab.chord(&[SUPER, LEFT]);
    lab.start_wm(&["--replace"]);
    until("adoption", || lab.client_list().len() == 2 && lab.client_list().contains(&dock));
    lab.settle();
    assert_eq!(lab.outer(win), (0, 0, 1920, 2080));
    until("the new key grabs", || {
        lab.chord(&[SUPER, RIGHT]);
        lab.outer(win) == (400, 300, 804, 664)
    });
}

#[test]
fn dragging_to_edges_snaps_with_a_preview_and_back() {
    let lab = Lab::new("dragsnap");
    lab.dock();
    let win = lab.normal(1000, 700, 800, 600);
    let accent = 0x0078d7;
    let carry = |from: (i32, i32), to: (i32, i32)| {
        lab.pointer(from.0, from.1);
        lab.button(1, true);
        lab.settle();
        lab.pointer((from.0 + to.0) / 2, (from.1 + to.1) / 2);
        lab.pointer(to.0, to.1);
        lab.settle();
    };
    let drop = || {
        lab.button(1, false);
        lab.settle();
    };

    carry((1300, 732), (0, 1000));
    // The outline of the left half: 3 logical px, sharp corners, empty inside.
    for (x, y) in [(0, 0), (5, 1500), (1919, 2079), (1914, 1500), (1000, 5)] {
        assert_eq!(lab.pixel(x, y), accent, "preview at {x},{y}");
    }
    assert_ne!(lab.pixel(1000, 1800), accent);
    assert_ne!(lab.pixel(1913, 1800), accent);
    drop();
    assert_eq!(lab.outer(win), (0, 0, 1920, 2080));
    assert_ne!(lab.pixel(1000, 5), accent, "the preview is gone");

    // Dragging away gives the old size back, centred under the pointer.
    carry((300, 30), (1500, 900));
    let o = lab.outer(win);
    assert_eq!((o.2, o.3), (804, 664));
    assert_eq!(o.0 + o.2 / 2, 1500);
    drop();
    assert_eq!(lab.outer(win), o);

    // Corner, top edge.
    carry((o.0 + 300, o.1 + 30), (3839, 0));
    drop();
    assert_eq!(lab.outer(win), (1920, 0, 1920, 1040));
    carry((2500, 30), (1200, 0));
    assert_eq!(lab.pixel(3839, 1000), accent);
    drop();
    assert_eq!(lab.outer(win), (0, 0, 3840, 2080));
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_HORZ));

    // Leaving the edge before letting go does nothing; neither does anything with the option off.
    lab.change_state(win, 0, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    let o = lab.outer(win);
    assert_eq!((o.2, o.3), (804, 664));
    carry((o.0 + 300, o.1 + 30), (0, 1000));
    assert_eq!(lab.pixel(1000, 5), accent);
    lab.pointer(900, 1000);
    lab.settle();
    assert_ne!(lab.pixel(1000, 5), accent);
    drop();
    let o = lab.outer(win);
    assert_eq!((o.2, o.3), (804, 664));
    assert!(lab.cli(&["--set", "edge_snap", "false"]).status.success());
    carry((o.0 + 300, o.1 + 30), (0, 1000));
    drop();
    assert_eq!((lab.outer(win).2, lab.outer(win).3), (804, 664));
}

#[test]
fn frames_resize_from_six_logical_pixels_outside() {
    let lab = Lab::new("ring");
    let below = lab.normal(1150, 200, 800, 900);
    let win = lab.normal(400, 300, 800, 600);
    assert_eq!(lab.active(), win);
    // 10 px right of the frame, over another window: the ring belongs to the upper one.
    lab.drag((1213, 600), (1313, 600));
    assert_eq!(lab.outer(win), (400, 300, 904, 664));
    assert_eq!(lab.active(), win);
    lab.drag((390, 290), (340, 240));
    assert_eq!(lab.outer(win), (350, 250, 954, 714), "top-left corner");
    lab.drag((800, 974), (800, 1074));
    assert_eq!(lab.outer(win), (350, 250, 954, 814));
    // 13 px outside is beyond it: that click is for the window below.
    lab.click(1304 + 13, 600);
    assert_eq!(lab.active(), below);
    // Raised above, the other window covers the ring.
    lab.drag((1304 + 6, 600), (1500, 600));
    assert_eq!(lab.outer(win), (350, 250, 954, 814));
    // No ring around maximized windows, and none left behind.
    let kids = || lab.conn.query_tree(lab.root).unwrap().reply().unwrap().children;
    let rings = || {
        let all = kids().into_iter().filter(|&w| {
            let a = lab.conn.get_window_attributes(w).unwrap().reply().unwrap();
            a.class == WindowClass::INPUT_ONLY && a.map_state == MapState::VIEWABLE && lab.inner(w).2 > 1
        });
        all.count()
    };
    assert_eq!(rings(), 2);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    assert_eq!(rings(), 1);
    lab.message(below, lab.a.WM_CHANGE_STATE, [3, 0, 0, 0, 0]);
    assert_eq!(rings(), 0);
}

// -------------------------------------------------------------------------------------------------
// Window memory
// -------------------------------------------------------------------------------------------------

#[test]
fn window_memory_saves_on_unmap_and_restores_on_the_next_map() {
    let mut lab = Lab::new("memory");
    lab.dock();
    let file = lab.dir.join("config/nfua/wm/window-memory.json");
    let open = |lab: &Lab| {
        let w = lab.raw_window(0, 0, 640, 480);
        lab.class(w, "notes", "Notes");
        lab.map_managed(w);
        w
    };
    let first = open(&lab);
    lab.message(first, lab.a._NET_MOVERESIZE_WINDOW, [0xf00, 1234, 567, 900, 700]);
    let want = (1234, 567, 904, 764);
    assert_eq!(lab.outer(first), want);
    // Maximized at the end: the normal geometry is what counts.
    let (h, v) = (lab.a._NET_WM_STATE_MAXIMIZED_HORZ, lab.a._NET_WM_STATE_MAXIMIZED_VERT);
    lab.change_state(first, 1, h, v);
    lab.conn.unmap_window(first).unwrap();
    until("the file", || fs::read_to_string(&file).is_ok_and(|t| t.contains("1234")));
    let second = open(&lab);
    assert_eq!(lab.outer(second), want);
    // Another one of the same class steps aside.
    let third = open(&lab);
    assert_eq!(lab.outer(third), (1234 + 62, 567 + 62, 904, 764));

    // An explicit user position wins; dialogs and other classes are not touched.
    let asked = lab.raw_window(50, 60, 640, 480);
    lab.class(asked, "notes", "Notes");
    lab.user_position(asked, 50, 60);
    lab.map_managed(asked);
    assert_eq!(lab.outer(asked), (50, 60, 644, 544));
    let dialog = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DIALOG, 0, 0, 300, 200);
    lab.class(dialog, "notes", "Notes");
    lab.map_managed(dialog);
    assert_eq!((lab.outer(dialog).2, lab.outer(dialog).3), (304, 264));
    for w in [asked, third, second, dialog] {
        lab.conn.destroy_window(w).unwrap();
    }
    until("all closed", || lab.client_list().len() == 1);

    // `second` was closed last. A new WM reads it from the file, and a place off the screen is pulled
    // back into the workarea.
    lab.stop_wm(0);
    let mut saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["windows"]["notes"]["x"], 1234);
    for (k, v) in [("x", 3700), ("y", 2000), ("w", 900), ("h", 700)] {
        saved["windows"]["notes"][k] = json!(v);
    }
    fs::write(&file, saved.to_string()).unwrap();
    lab.start_wm(&[]);
    let again = open(&lab);
    assert_eq!(lab.outer(again), (3840 - 904, 2080 - 764, 904, 764));

    assert!(lab.cli(&["--set", "window_memory", "false"]).status.success());
    let plain = open(&lab);
    assert_eq!((lab.outer(plain).2, lab.outer(plain).3), (644, 544));
}

// -------------------------------------------------------------------------------------------------
// Keys, raw input, menu
// -------------------------------------------------------------------------------------------------

#[test]
fn alt_f4_sends_wm_delete_window() {
    let lab = Lab::with("altf4", json!({"key_bindings": true}));
    assert_eq!(lab.status()["key_conflicts"], json!([]));
    let desk = lab.typed(lab.a._NET_WM_WINDOW_TYPE_DESKTOP, 0, 0, 3840, 2160);
    lab.map_managed(desk);
    let win = lab.raw_window(400, 300, 400, 300);
    let set = |w| {
        let p = [lab.a.WM_DELETE_WINDOW];
        lab.conn.change_property32(PropMode::REPLACE, w, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &p).unwrap();
    };
    set(win);
    set(desk);
    lab.map_managed(win);
    let asked = |w: Window| {
        lab.events()
            .iter()
            .filter(|e| matches!(e, Event::ClientMessage(m) if m.window == w
                && m.data.as_data32()[0] == lab.a.WM_DELETE_WINDOW))
            .count()
    };
    lab.events();
    lab.chord(&[ALT, F4]);
    assert_eq!(asked(win), 1);
    assert!(lab.viewable(win), "graceful: the client decides");
    assert!(lab.shutdown_dialog_calls().is_empty(), "a window of its own: no Shut Down box");
    // Num Lock on.
    lab.chord(&[NUM_LOCK]);
    lab.chord(&[ALT, F4]);
    assert_eq!(asked(win), 1);
    lab.chord(&[CTRL, ALT, F4]);
    assert_eq!(asked(win), 0, "another chord");
    // The desktop window is never closed.
    lab.conn.destroy_window(win).unwrap();
    until("focus on the desktop", || lab.active() == desk);
    lab.chord(&[ALT, F4]);
    assert_eq!(asked(desk), 0);
    assert!(lab.viewable(desk));
    // Alt+F4 on the desktop opens the Shut Down box instead, once per press.
    until("the Shut Down box", || lab.shutdown_dialog_calls() == ["--shutdown-dialog"]);
}

#[test]
fn desktop_keys_and_harness_default() {
    let lab = Lab::new("deskkeys");
    let win = lab.normal(400, 300, 800, 600);
    lab.chord(&[SUPER, 0x64]);
    assert!(lab.viewable(win), "a test harness gets no global keys unless it asks");
    assert_eq!(lab.status()["raw_input"], true, "Ctrl+Alt+Del is watched without being asked for");
    assert!(lab.cli(&["--set", "key_bindings", "true"]).status.success());
    lab.settle();
    lab.chord(&[SUPER, 0x64]);
    assert!(!lab.viewable(win));
    lab.chord(&[SUPER, 0x64]);
    assert!(lab.viewable(win));
    let desk = || lab.prop32(lab.root, lab.a._NET_CURRENT_DESKTOP)[0];
    lab.chord(&[SUPER, CTRL, LEFT]);
    assert_eq!(desk(), 0);
    lab.chord(&[SUPER, CTRL, RIGHT]);
    lab.chord(&[SUPER, CTRL, RIGHT]);
    assert_eq!(desk(), 2);
    lab.chord(&[SUPER, CTRL, LEFT]);
    assert_eq!(desk(), 1);
    // A key another program holds is reported, the rest works.
    assert!(lab.cli(&["--set", "key_bindings", "false"]).status.success());
    let min = lab.conn.setup().min_keycode;
    let map = lab.conn.get_keyboard_mapping(min, lab.conn.setup().max_keycode - min + 1).unwrap().reply().unwrap();
    let f4 = map.keysyms.chunks(map.keysyms_per_keycode.into()).position(|c| c[0] == F4).unwrap() as u8 + min;
    lab.settle();
    lab.conn.grab_key(false, lab.root, ModMask::M1, f4, GrabMode::ASYNC, GrabMode::ASYNC).unwrap().check().unwrap();
    assert!(lab.cli(&["--set", "key_bindings", "true"]).status.success());
    assert_eq!(lab.status()["key_conflicts"], json!(["Alt+F4"]));

    // Desktop switching served by the session's hotkeys is no conflict, and only one program has it.
    assert!(lab.cli(&["--set", "key_bindings", "false"]).status.success());
    lab.conn.ungrab_key(f4, lab.root, ModMask::ANY).unwrap().check().unwrap();
    let left = map.keysyms.chunks(map.keysyms_per_keycode.into()).position(|c| c[0] == LEFT).unwrap() as u8 + min;
    let mods = ModMask::M4 | ModMask::CONTROL;
    lab.conn.grab_key(false, lab.root, mods, left, GrabMode::ASYNC, GrabMode::ASYNC).unwrap().check().unwrap();
    assert!(lab.cli(&["--set", "key_bindings", "true"]).status.success());
    let st = lab.status();
    assert_eq!((&st["key_conflicts"], &st["keys_left_to_hotkeys"]), (&json!([]), &json!(["Super+Ctrl+Left"])));
    let caps = mods | ModMask::LOCK;
    lab.conn.grab_key(false, lab.root, caps, left, GrabMode::ASYNC, GrabMode::ASYNC).unwrap().check().unwrap();
    lab.chord(&[SUPER, CTRL, RIGHT]);
    assert_eq!(desk(), 2);
}

#[test]
fn raw_hooks_work_over_a_keyboard_grab() {
    let lab = Lab::bare("raw");
    // Stand-ins that only write down how they were called.
    let bin = lab.dir.join("home/.local/bin");
    fs::create_dir_all(&bin).unwrap();
    let log = lab.dir.join("calls");
    for name in ["nfua-cad", "nfua-startmenu"] {
        let f = bin.join(name);
        fs::write(&f, format!("#!/bin/sh\necho {name} \"$@\" >> '{}'\n", log.display())).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut lab = lab;
    fs::create_dir_all(lab.dir.join("config/nfua/wm")).unwrap();
    fs::write(lab.dir.join("config/nfua/wm/config.json"), r#"{"raw_input_hooks": true}"#).unwrap();
    let child = spawn(lab.command(&[]).env("NFUA_LOCK_STATE", "unlocked"));
    lab.wms.push(child);
    until("the watcher", || lab.status()["raw_input"] == true);
    let calls = || fs::read_to_string(&log).unwrap_or_default().lines().map(str::to_string).collect::<Vec<_>>();

    let win = lab.normal(0, 0, 800, 600);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    let g = lab.conn.grab_keyboard(false, win, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC);
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    lab.chord(&[CTRL, ALT, DELETE]);
    until("the security window", || calls() == ["nfua-cad --show"]);
    lab.chord(&[SUPER]);
    until("the start menu", || calls().len() == 2);
    assert_eq!(calls()[1], "nfua-startmenu --toggle");
    // Not taps: Super+key, Super+click, Ctrl+Super.
    lab.chord(&[SUPER, LEFT]);
    lab.key(SUPER, true);
    lab.button(1, true);
    lab.button(1, false);
    lab.key(SUPER, false);
    lab.chord(&[CTRL, SUPER]);
    lab.chord(&[CTRL, DELETE]);
    lab.settle();
    sleep(Duration::from_millis(150));
    assert_eq!(calls().len(), 2, "{:?}", calls());

    // Switched off, only the Super tap goes.
    assert!(lab.cli(&["--set", "raw_input_hooks", "false"]).status.success());
    until("the setting", || lab.cli(&["--get", "raw_input_hooks"]).stdout.starts_with(b"false"));
    lab.settle();
    assert_eq!(lab.status()["raw_input"], true);
    lab.chord(&[SUPER]);
    lab.chord(&[CTRL, ALT, DELETE]);
    until("the security window again", || calls().len() > 2);
    sleep(Duration::from_millis(150));
    assert_eq!(calls()[2..], ["nfua-cad --show"]);
}

#[test]
fn window_menu_opens_by_mouse_and_key_while_the_wm_keeps_working() {
    let lab = Lab::with("menu", json!({"key_bindings": true}));
    let win = lab.normal(1000, 700, 800, 600);
    let popups = || {
        let kids = lab.conn.query_tree(lab.root).unwrap().reply().unwrap().children;
        kids.into_iter()
            .filter(|&w| {
                let Ok(a) = lab.conn.get_window_attributes(w).unwrap().reply() else { return false };
                a.override_redirect && a.save_under && a.map_state == MapState::VIEWABLE
            })
            .count()
    };
    // The menu holds the keyboard once another grab is refused.
    let grabbed = || {
        let g = lab.conn.grab_keyboard(false, lab.root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC);
        let got = g.unwrap().reply().unwrap().status == GrabStatus::SUCCESS;
        if got {
            lab.conn.ungrab_keyboard(CURRENT_TIME).unwrap();
            lab.conn.sync().unwrap();
        }
        !got
    };
    let wait_open = || until("the open menu", || popups() == 1 && grabbed());

    lab.pointer(1300, 732);
    lab.button(3, true);
    lab.button(3, false);
    wait_open();
    // New windows are still managed meanwhile.
    let other = lab.normal(100, 100, 300, 200);
    assert!(lab.viewable(other));
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    // Restore is greyed out, so the first two entries reachable are Minimize and Maximize.
    for k in [DOWN, DOWN, RETURN] {
        lab.chord(&[k]);
    }
    until("maximize from the menu", || lab.outer(win) == (0, 0, 3840, 2160));
    until("the closed menu", || popups() == 0);

    lab.chord(&[ALT, 0x20]);
    wait_open();
    lab.chord(&[ESCAPE]);
    until("escape", || popups() == 0);
    lab.settle();
    lab.chord(&[ALT, 0x20]);
    wait_open();
    lab.chord(&[DOWN]);
    lab.chord(&[RETURN]);
    until("restore from the menu", || lab.outer(win) == (1000, 700, 804, 664));
    // A window closed under its open menu.
    lab.chord(&[ALT, 0x20]);
    wait_open();
    lab.conn.destroy_window(win).unwrap();
    until("the window to go", || lab.client_list() == [other]);
    lab.chord(&[DOWN]);
    lab.chord(&[RETURN]);
    until("the menu of the closed window", || popups() == 0);
    lab.settle();
    assert_eq!(lab.client_list(), [other]);
}

// -------------------------------------------------------------------------------------------------
// Icons, ping, cursor, live scale
// -------------------------------------------------------------------------------------------------

#[test]
fn client_icon_appears_in_the_title_bar() {
    let lab = Lab::new("icon");
    let win = lab.normal(400, 300, 800, 600);
    assert_eq!(lab.pixel(430, 333), 0x000000);
    let prop = lab.atom("_NET_WM_ICON");
    let icon = |sizes: &[(u32, u32)]| {
        let mut v = Vec::new();
        for &(side, colour) in sizes {
            v.extend([side, side]);
            v.extend(vec![0xff00_0000 | colour; (side * side) as usize]);
        }
        lab.conn.change_property32(PropMode::REPLACE, win, prop, AtomEnum::CARDINAL, &v).unwrap();
        lab.settle();
    };
    icon(&[(16, 0xff0000), (48, 0x22cc44), (128, 0x0000ff)]);
    // 16 logical px at 200 %, 8 in from the border, centred; the 48 px picture is the closest above.
    for (x, y) in [(418, 316), (449, 347)] {
        assert_eq!(lab.pixel(x, y), 0x22cc44, "{x},{y}");
    }
    assert_eq!((lab.pixel(417, 333), lab.pixel(450, 333)), (0, 0));
    icon(&[]);
    assert_eq!(lab.pixel(430, 333), 0x000000);
}

#[test]
fn unanswered_ping_marks_the_window_and_an_answer_clears_it() {
    let lab = Lab::new("ping");
    let ping = lab.atom("_NET_WM_PING");
    let win = lab.raw_window(400, 300, 400, 300);
    let p = [lab.a.WM_DELETE_WINDOW, ping];
    lab.conn.change_property32(PropMode::REPLACE, win, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &p).unwrap();
    lab.map_managed(win);
    lab.events();
    lab.message(win, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    let m = lab.events().into_iter().find_map(|e| match e {
        Event::ClientMessage(m) if m.data.as_data32()[0] == ping => Some(m),
        _ => None,
    });
    let m = m.expect("a ping with the close request");
    assert_eq!(m.data.as_data32()[2], win);
    assert!(m.data.as_data32()[1] != 0);
    assert_eq!(lab.client_status(win)["responding"], true);
    sleep(Duration::from_millis(5100));
    until("the hung mark", || lab.client_status(win)["responding"] == false);
    // The late answer, sent back to the root as the protocol asks.
    lab.message(lab.root, lab.a.WM_PROTOCOLS, m.data.as_data32());
    assert_eq!(lab.client_status(win)["responding"], true);
}

#[test]
fn fullscreen_active_root_property_tracks_state_desktop_and_shutdown() {
    let mut lab = Lab::new("fs_active");
    let fs_atom = lab.atom("_NFUA_FULLSCREEN_ACTIVE");
    assert_eq!(lab.prop32(lab.root, fs_atom), [0]);
    assert_eq!(lab.status()["fullscreen_active"], false);

    let win = lab.normal(200, 200, 800, 600);
    assert_eq!(lab.prop32(lab.root, fs_atom), [0]);

    // Enter fullscreen on desktop 0 -> 1.
    lab.message(win, lab.a._NET_WM_STATE, [1, lab.a._NET_WM_STATE_FULLSCREEN, 0, 1, 0]);
    until("fullscreen active = 1", || lab.prop32(lab.root, fs_atom) == [1]);
    assert_eq!(lab.status()["fullscreen_active"], true);

    // Switch to desktop 1 -> 0.
    lab.message(lab.root, lab.a._NET_CURRENT_DESKTOP, [1, 0, 0, 0, 0]);
    until("fullscreen active = 0 on other desktop", || lab.prop32(lab.root, fs_atom) == [0]);

    // Switch back to desktop 0 -> 1.
    lab.message(lab.root, lab.a._NET_CURRENT_DESKTOP, [0, 0, 0, 0, 0]);
    until("fullscreen active = 1 back on desktop 0", || lab.prop32(lab.root, fs_atom) == [1]);

    // Minimize -> 0.
    lab.message(win, lab.a._NET_WM_STATE, [1, lab.a._NET_WM_STATE_HIDDEN, 0, 1, 0]);
    until("fullscreen active = 0 when minimized", || lab.prop32(lab.root, fs_atom) == [0]);

    // Restore -> 1.
    lab.message(win, lab.a._NET_WM_STATE, [0, lab.a._NET_WM_STATE_HIDDEN, 0, 1, 0]);
    until("fullscreen active = 1 when unminimized", || lab.prop32(lab.root, fs_atom) == [1]);

    // Clean WM shutdown resets root _NFUA_FULLSCREEN_ACTIVE to 0.
    for mut wm in lab.wms.drain(..) {
        // SAFETY: Sending SIGTERM to the WM child owned by this test.
        unsafe {
            libc::kill(wm.id() as libc::pid_t, libc::SIGTERM);
        }
        assert_eq!(wait_exit(&mut wm, Duration::from_secs(5)), Some(0));
    }
    assert_eq!(lab.prop32(lab.root, fs_atom), [0]);
}

#[test]
fn hung_close_spawns_single_nonblocking_dialog_and_pong_dismisses_it() {
    let lab = Lab::new("hung_dlg");
    let ping = lab.atom("_NET_WM_PING");
    let win = lab.raw_window(400, 300, 400, 300);
    let p = [lab.a.WM_DELETE_WINDOW, ping];
    lab.conn.change_property32(PropMode::REPLACE, win, lab.a.WM_PROTOCOLS, AtomEnum::ATOM, &p).unwrap();
    lab.map_managed(win);
    lab.events();

    // First close triggers WM_DELETE_WINDOW + _NET_WM_PING.
    lab.message(win, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    let ping_msg = lab.events().into_iter().find_map(|e| match e {
        Event::ClientMessage(m) if m.data.as_data32()[0] == ping => Some(m),
        _ => None,
    }).expect("ping message");
    sleep(Duration::from_millis(5100));
    until("window marked hung", || lab.client_status(win)["responding"] == false);

    // Second close spawns one detached --hung-dialog without blocking the WM.
    lab.message(win, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    until("hung dialog mapped as a dialog client", || lab.client_list().len() == 2);
    // Repeated close while the dialog is open must not stack a duplicate dialog.
    lab.message(win, lab.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]);
    lab.settle();
    assert_eq!(lab.client_list().len(), 2, "must not stack duplicate hung dialogs");
    // WM still responds immediately while the dialog is open.
    assert_eq!(lab.status()["running"], true);

    // Late pong clears the hung state and dismisses the hung dialog.
    lab.message(lab.root, lab.a.WM_PROTOCOLS, ping_msg.data.as_data32());
    until("pong clears hung state and dismisses dialog", || {
        lab.client_status(win)["responding"] == true && lab.client_list().len() == 1
    });
}

#[test]
fn bare_server_gets_an_arrow_cursor() {
    let mut lab = Lab::bare("cursor");
    lab.conn.xfixes_query_version(5, 0).unwrap().reply().unwrap();
    lab.pointer(3000, 1500);
    let image = || {
        let c = lab.conn.xfixes_get_cursor_image().unwrap().reply().unwrap();
        (c.width, c.height, c.xhot, c.yhot, c.cursor_image)
    };
    let cross = image();
    lab.start_wm(&[]);
    lab.settle();
    let lab = &lab;
    let c = lab.conn.xfixes_get_cursor_image().unwrap().reply().unwrap();
    let arrow = (c.width, c.height, c.xhot, c.yhot, c.cursor_image);
    assert_ne!(cross, arrow);
    assert!(arrow.2 < arrow.0 / 2 && arrow.3 < arrow.1 / 2, "hot spot at the tip");
}

#[test]
fn scale_file_applies_live() {
    let lab = Lab::bare("scale");
    let mut lab = lab;
    let file = lab.dir.join("config/nfua/shell/scale.json");
    fs::write(&file, r#"{"scale": 1}"#).unwrap();
    let child = spawn(lab.command(&[]).env_remove("NFUA_SCALE_FACTOR"));
    lab.wms.push(child);
    until("the WM", || lab.status()["scale"] == 1.0);
    let win = lab.normal(400, 300, 800, 600);
    assert_eq!(lab.extents(win), [1, 1, 31, 1]);
    fs::write(&file, r#"{"scale": 1.5}"#).unwrap();
    until("150 %", || lab.extents(win) == [2, 2, 47, 2]);
    fs::write(&file, r#"{"scale": 2}"#).unwrap();
    until("200 %", || lab.extents(win) == [2, 2, 62, 2]);
    lab.settle();
    assert_eq!(lab.outer(win), (400, 300, 804, 664));
    assert_eq!(lab.pixel(900, 304), 0x000000);
    fs::write(&file, "broken").unwrap();
    lab.settle();
    assert_eq!(lab.client_list(), [win]);
}

// -------------------------------------------------------------------------------------------------
// Sources
// -------------------------------------------------------------------------------------------------

#[test]
fn sources_name_no_third_party_products_or_people() {
    // Letters shifted by 13, so this list does not find itself.
    const SHIFTED: [&str; 16] = [
        "rcvptnzrf", "rcvp tnzrf", "fgrnz", "zvpebfbsg", "jvaqbjf 1", "jva10", "jva7", "jvaqbjf 7", "frtbr", "oerrmr",
        "puebzr", "sversbk", "aivqvn", "boobsebz", "qvfpbeq", "cebgba",
    ];
    let plain = |s: &str| -> String {
        let turn = |c: char| (b'a' + (c as u8 - b'a' + 13) % 26) as char;
        s.chars().map(|c| if c.is_ascii_lowercase() { turn(c) } else { c }).collect()
    };
    let mut words: Vec<String> = SHIFTED.iter().map(|w| plain(w)).collect();
    words.push(["/ho", "me/"].concat());
    let mut dirs = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
    let mut seen = 0;
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(d).unwrap().flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
                continue;
            }
            let Ok(text) = fs::read_to_string(e.path()) else { continue };
            seen += 1;
            for (n, line) in text.lines().enumerate() {
                let low = line.to_lowercase();
                let hit = words.iter().find(|w| low.contains(w.as_str()));
                assert!(hit.is_none(), "{}:{} contains {hit:?}", e.path().display(), n + 1);
            }
        }
    }
    assert!(seen > 15, "looked at {seen} files");
}

// -------------------------------------------------------------------------------------------------
// Window physics
// -------------------------------------------------------------------------------------------------

/// Context switches of a process so far: every wake-up from `poll(2)` counts one.
fn wakeups(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status
        .lines()
        .filter(|l| l.starts_with("voluntary_ctxt_switches") || l.starts_with("nonvoluntary_ctxt_switches"))
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

impl Lab {
    /// Frame geometry of a top-level frame in one request (position and size from the same moment,
    /// also while the WM moves it every few milliseconds).
    fn frame_now(&self, win: Window) -> (i32, i32, i32, i32) {
        let g = self.conn.get_geometry(self.parent(win)).unwrap().reply().unwrap();
        (g.x.into(), g.y.into(), g.width.into(), g.height.into())
    }

    /// Frames seen until `win` rests at `want` and the WM reports nothing gliding.
    fn glide_until(&self, win: Window, want: (i32, i32, i32, i32)) -> Vec<(i32, i32, i32, i32)> {
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            let now = self.frame_now(win);
            if seen.last() != Some(&now) {
                seen.push(now);
            }
            if now == want && self.status()["gliding_windows"] == 0 {
                return seen;
            }
            assert!(Instant::now() < end, "never came to rest at {want:?}: {seen:?}");
            sleep(Duration::from_millis(1));
        }
    }

    fn physics_setting(&self, mode: &str) {
        self.frames_config(json!({ "window_physics": mode }));
        until("the physics setting to reload live", || self.status()["window_physics"] == mode);
    }
}

#[test]
fn window_physics_glides_transitions_settles_exactly_and_then_sleeps() {
    let mut lab = Lab::bare("physics");
    lab.configure(json!({"key_bindings": true}));
    lab.frames_config(json!({"window_physics": "springs"}));
    let wm = lab.start_wm(&[]);
    let st = lab.status();
    assert_eq!((st["window_physics"].clone(), st["frame_look"]["window_physics"].clone()), (json!("springs"), json!("springs")));
    assert_eq!(st["gliding_windows"], 0);
    lab.dock();
    let win = lab.normal(400, 300, 800, 600);
    let floating = (400, 300, 804, 664);
    assert_eq!(lab.outer(win), floating, "mapping places at once");

    // Super+Left glides from the floating rect into the left half: frames in between, exact end.
    lab.chord(&[SUPER, LEFT]);
    let seen = lab.glide_until(win, (0, 0, 1920, 2080));
    let between = seen.iter().filter(|r| **r != floating && **r != (0, 0, 1920, 2080)).count();
    assert!(between >= 2, "a glide, not a jump: {seen:?}");
    // Crisp springs never swing past the target.
    assert!(seen.iter().all(|r| r.0 >= 0 && r.0 <= 400 && r.2 <= 1920 && r.3 <= 2080), "{seen:?}");
    assert_eq!(lab.inner(win), (2, 62, 1916, 2016), "client in sync once still");

    // Maximize and restore (title button double-click path is the same toggle) glide too.
    lab.chord(&[SUPER, UP]);
    lab.chord(&[SUPER, UP]);
    lab.glide_until(win, (0, 0, 3840, 2080));
    assert!(lab.states(win).contains(&lab.a._NET_WM_STATE_MAXIMIZED_VERT));
    lab.chord(&[SUPER, DOWN]);
    lab.glide_until(win, floating);

    // At rest the WM sleeps: no frame timer, no wake-ups while nothing happens.
    let pid = lab.wms[wm].id();
    sleep(Duration::from_millis(100));
    let before = wakeups(pid);
    sleep(Duration::from_millis(700));
    let woke = wakeups(pid) - before;
    assert!(woke <= 2, "an idle WM woke {woke} times in 700 ms");

    // Fullscreen is always instant, also in the middle of a glide.
    lab.chord(&[SUPER, RIGHT]);
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160), "fullscreen at once");
    assert_eq!(lab.client_status(win)["gliding"], false);
    assert_eq!(lab.status()["gliding_windows"], 0);
    lab.change_state(win, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.outer(win), (1920, 0, 1920, 2080), "back into its zone at once");

    // Off again (live): instant like before.
    lab.physics_setting("off");
    lab.chord(&[SUPER, LEFT]);
    assert_eq!(lab.outer(win), floating, "out of the right half at once");
    lab.chord(&[SUPER, LEFT]);
    assert_eq!(lab.outer(win), (0, 0, 1920, 2080));
    assert_eq!(lab.status()["gliding_windows"], 0);
    lab.chord(&[SUPER, LEFT]);
    assert_eq!(lab.outer(win), (1920, 0, 1920, 2080), "around to the other side");
    lab.chord(&[SUPER, LEFT]);
    assert_eq!(lab.outer(win), floating);

    // Elastic: snaps glide and settle exactly as well.
    lab.physics_setting("elastic");
    lab.chord(&[SUPER, RIGHT]);
    let seen = lab.glide_until(win, (1920, 0, 1920, 2080));
    assert!(seen.len() >= 3, "{seen:?}");
    assert!(seen.iter().all(|r| r.0 + r.2 <= 3840 && r.1 >= 0), "never past the workarea: {seen:?}");
    lab.chord(&[SUPER, LEFT]);
    lab.glide_until(win, floating);
}

#[test]
fn an_elastic_flick_glides_on_inside_the_workarea_and_a_held_drag_tracks_the_pointer() {
    let mut lab = Lab::bare("flick");
    lab.frames_config(json!({"window_physics": "elastic"}));
    lab.start_wm(&[]);
    lab.dock();
    let win = lab.normal(400, 300, 800, 600);
    let (ox, oy, w, h) = lab.outer(win);
    let grab = (ox + 300, oy + 30);
    lab.pointer(grab.0, grab.1);
    lab.button(1, true);
    lab.settle();
    // While the button is held the frame follows the pointer 1:1, nothing glides.
    for i in 1..=6 {
        lab.pointer(grab.0 + 100 * i, grab.1);
    }
    lab.settle();
    assert_eq!(lab.outer(win), (ox + 600, oy, w, h), "held: exactly under the pointer");
    assert_eq!(lab.status()["gliding_windows"], 0);
    // A fast flick to the right and let go at once: it carries on, then rests inside the workarea.
    for i in 1..=6 {
        lab.pointer(grab.0 + 600 + 50 * i, grab.1);
    }
    lab.button(1, false);
    let released = ox + 900;
    let end = Instant::now() + Duration::from_secs(8);
    let mut last = lab.frame_now(win);
    while lab.status()["gliding_windows"] != 0 {
        last = lab.frame_now(win);
        assert!(last.0 >= 0 && last.0 + last.2 <= 3840 && last.1 >= 0 && last.1 + last.3 <= 2080, "{last:?}");
        assert!(Instant::now() < end, "never came to rest");
        sleep(Duration::from_millis(2));
    }
    let rest = lab.outer(win);
    assert!(rest.0 > released, "the throw carried it on: released at {released}, rests at {rest:?} (last {last:?})");
    assert!(rest.0 + rest.2 <= 3840, "fully inside the workarea: {rest:?}");
    assert_eq!((rest.1, rest.2, rest.3), (oy, w, h), "a sideways flick keeps height and size");
}

#[test]
fn the_open_pop_in_runs_only_for_opengl_windows_and_leaves_no_trace() {
    let mut lab = Lab::bare("popin");
    lab.configure(json!({"selective_composite_backend": "glx"}));
    lab.frames_config(json!({"window_physics": "springs"}));
    lab.start_wm(&[]);
    // A plain window just appears: no pop-in, no timer.
    let plain = lab.normal(2400, 300, 600, 400);
    assert_eq!(lab.client_status(plain)["gliding"], false);
    assert_eq!(lab.status()["gliding_windows"], 0);
    let (win, kid, counters) = lab.embedder(2);
    until("the redirect", || lab.redirected(win));
    if lab.client_status(win)["backend"] != "glx" {
        eprintln!("NOT TESTED: no usable GLX on the private server");
        return;
    }
    // Just opened and shown through OpenGL: it pops in (a spring of ~0.3 s, so it is still running).
    assert_eq!(lab.client_status(win)["gliding"], true, "the pop-in started");
    let mut frames = 0;
    for v in [2u32, 4, 6, 8, 10, 12] {
        lab.count(counters[1], v - 1);
        lab.fill(kid, 0x102030 * (v / 2));
        lab.count(counters[1], v);
        frames += 1;
        sleep(Duration::from_millis(20));
    }
    until("the pop-in to end", || lab.status()["gliding_windows"] == 0);
    assert_eq!(frames, 6);
    lab.fill(kid, 0x6699cc);
    lab.count(counters[1], 13);
    lab.count(counters[1], 14);
    // Full size and fully opaque at the end: corners and centre show the client, the border is intact.
    until("the last frame, full size and opaque", || {
        lab.pixel(800, 700) == 0x6699cc && lab.pixel(403, 363) == 0x6699cc && lab.pixel(1199, 959) == 0x6699cc
    });
    assert_eq!(lab.pixel(400, 600), 0x4c4e51, "the border");
    assert_eq!(lab.frame_now(win), (400, 300, 804, 664), "the pop-in never moves the frame");
    // Fullscreen stays direct at once.
    lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert!(!lab.redirected(win));
    assert_eq!(lab.outer(win), (0, 0, 3840, 2160));
    assert_eq!(lab.status()["gliding_windows"], 0);
}

// -------------------------------------------------------------------------------------------------
// Fullscreen game launch
// -------------------------------------------------------------------------------------------------

impl Lab {
    /// A game window as a fullscreen Vulkan/SDL game creates it: undecorated, placed, asking for direct
    /// drawing, with the extended frame counter and the sync protocol. Not mapped yet.
    fn game_window(&self, x: i16, y: i16, w: u16, h: u16, bypass: bool, child: bool) -> Window {
        let win = self.raw_window(x, y, w, h);
        self.user_position(win, x.into(), y.into());
        self.class(win, "game", "Game");
        let m = self.a._MOTIF_WM_HINTS;
        self.conn.change_property32(PropMode::REPLACE, win, m, m, &[2, 0, 0, 0, 0]).unwrap();
        if bypass {
            let b = self.atom("_NET_WM_BYPASS_COMPOSITOR");
            self.conn.change_property32(PropMode::REPLACE, win, b, AtomEnum::CARDINAL, &[1]).unwrap();
        }
        let sync = self.atom("_NET_WM_SYNC_REQUEST");
        self.conn.change_property32(PropMode::REPLACE, win, self.a.WM_PROTOCOLS, AtomEnum::ATOM, &[sync]).unwrap();
        self.counters(win, 2);
        if child {
            self.child(win, w, h);
        }
        win
    }

    /// Watch `win` for `ms`: whether it was ever redirected while looked at.
    fn ever_redirected(&self, win: Window, ms: u64) -> bool {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut seen = false;
        while Instant::now() < end {
            seen |= self.redirected(win);
            sleep(Duration::from_millis(1));
        }
        seen
    }

    /// The geometry notices `win` got (real and synthetic), as `(x, y, w, h)`.
    fn configures(&self, win: Window) -> Vec<(i16, i16, u16, u16)> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                Event::ConfigureNotify(c) if c.window == win => Some((c.x, c.y, c.width, c.height)),
                _ => None,
            })
            .collect()
    }
}

/// A game launched straight into borderless fullscreen draws directly from its first frame: it is never
/// redirected (not even for a moment), never gets a title bar, never sees another geometry than the
/// monitor, and covers the taskbar at once. A redirect followed by a release is a switch between
/// composited and direct scanout that a display can show as a blank.
#[test]
fn borderless_fullscreen_game_draws_directly_from_its_first_frame() {
    for backend in ["present", "copy", "glx"] {
        let lab = Lab::with("game-launch", json!({"selective_composite_auto": true, "selective_composite_backend": backend}));
        let dock = lab.dock();
        let fs_active = lab.atom("_NFUA_FULLSCREEN_ACTIVE");
        for (bypass, child) in [(true, false), (true, true), (false, false), (false, true)] {
            let what = format!("{backend} bypass={bypass} child={child}");
            let win = lab.game_window(0, 0, 3840, 2160, bypass, child);
            lab.events();
            lab.map(win);
            assert!(!lab.ever_redirected(win, 300), "{what}: redirected on launch");
            lab.settle();
            let sizes = lab.configures(win);
            assert!(!sizes.is_empty() && sizes.iter().all(|&s| s == (0, 0, 3840, 2160)), "{what}: {sizes:?}");
            assert_eq!(lab.extents(win), [0, 0, 0, 0], "{what}");
            assert_eq!(lab.outer(win), (0, 0, 3840, 2160), "{what}");
            assert_eq!(lab.real_stack(&[dock, win]), [dock, win], "{what}: above the taskbar");
            assert_eq!(lab.prop32(lab.root, fs_active), [1], "{what}");
            lab.conn.destroy_window(win).unwrap();
            lab.settle();
            assert_eq!(lab.prop32(lab.root, fs_active), [0], "{what}");
        }
    }
}

/// The same game mapped windowed first and switched to fullscreen a moment later (the usual SDL order):
/// with `_NET_WM_BYPASS_COMPOSITOR` it is never redirected on the way, and the switch lands on the
/// monitor in one step.
#[test]
fn game_asking_for_direct_drawing_is_never_redirected_on_its_way_to_fullscreen() {
    let lab = Lab::new("game-fs");
    lab.dock();
    for child in [false, true] {
        let win = lab.game_window(1280, 720, 1280, 720, true, child);
        lab.map_managed(win);
        assert!(!lab.ever_redirected(win, 200), "child={child}: windowed");
        lab.events();
        lab.change_state(win, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
        assert!(!lab.ever_redirected(win, 200), "child={child}: going fullscreen");
        let sizes = lab.configures(win);
        assert!(!sizes.is_empty() && sizes.iter().all(|&s| s == (0, 0, 3840, 2160)), "child={child}: {sizes:?}");
        assert_eq!(lab.inner(win), (0, 0, 3840, 2160));
        lab.conn.destroy_window(win).unwrap();
        lab.settle();
    }
}

// -------------------------------------------------------------------------------------------------
// Smooth synchronized interactive resize
// -------------------------------------------------------------------------------------------------

/// Unredirected frameless CSD browser-style client with `_NET_WM_SYNC_REQUEST` + extended counter:
/// frame uses `NorthWest` gravity, interactive resize pairs configures with `_NET_WM_SYNC_REQUEST`,
/// waits for counter ack (coalescing mid-frame bursts), falls back at 40 ms on a stalled client,
/// and commits the exact final size immediately on release.
#[test]
fn unredirected_sync_client_resizes_in_lockstep_with_timeout_fallback() {
    let lab = Lab::new("syncresize");
    let a = &lab.a;
    let sync_atom = lab.atom("_NET_WM_SYNC_REQUEST");

    let win = lab.raw_window(500, 400, 800, 600);
    lab.user_position(win, 500, 400);
    lab.conn
        .change_property32(PropMode::REPLACE, win, a._MOTIF_WM_HINTS, a._MOTIF_WM_HINTS, &[2, 0, 0, 0, 0])
        .unwrap();
    lab.conn
        .change_property32(PropMode::REPLACE, win, a.WM_PROTOCOLS, AtomEnum::ATOM, &[sync_atom])
        .unwrap();
    let counters = lab.counters(win, 2);
    lab.map_managed(win);
    assert!(!lab.redirected(win), "frameless client without full child draws directly");

    // Frame parent must keep NorthWest bit gravity so resizing never clears existing pixels.
    let frame = lab.parent(win);
    let frame_attrs = lab.conn.get_window_attributes(frame).unwrap().reply().unwrap();
    assert_eq!(frame_attrs.bit_gravity, Gravity::NORTH_WEST);

    let sync_requests = || -> Vec<(u32, u32)> {
        lab.events()
            .into_iter()
            .filter_map(|e| match e {
                Event::ClientMessage(m) if m.window == win && m.type_ == a.WM_PROTOCOLS => {
                    let d = m.data.as_data32();
                    (d[0] == sync_atom).then_some((d[2], d[4]))
                }
                _ => None,
            })
            .collect()
    };

    // Start dragging the right outer resize ring (500 + 800 + 6 = 1306).
    lab.events();
    lab.pointer(1306, 700);
    lab.button(1, true);
    lab.settle();

    // First motion past threshold: sends one _NET_WM_SYNC_REQUEST (extended=1) + resizes to 860x600.
    lab.pointer(1366, 700);
    until("first synchronized resize step", || lab.inner(win).2 == 860);
    let reqs1 = sync_requests();
    assert_eq!(reqs1.len(), 1, "exactly one sync request for first step: {reqs1:?}");
    let (v1, ext1) = reqs1[0];
    assert_eq!(ext1, 1, "uses extended sync counter");
    assert_eq!(v1 % 2, 0, "target counter value must be even");

    // While v1 is unacknowledged (< 40 ms), rapid pointer bursts must NOT flood new configures.
    lab.pointer(1406, 700);
    lab.pointer(1446, 700);
    sleep(Duration::from_millis(16));
    assert_eq!(lab.inner(win).2, 860, "held back while awaiting sync counter ack");
    assert!(sync_requests().is_empty());

    // An odd (painting) counter update must NOT unlock the next configure; the even target does.
    lab.count(counters[1], v1 - 1);
    sleep(Duration::from_millis(8));
    assert_eq!(lab.inner(win).2, 860, "odd counter means frame still painting");
    lab.count(counters[1], v1);
    until("held-back resize advances immediately on sync ack", || lab.inner(win).2 == 940);
    let reqs2 = sync_requests();
    assert_eq!(reqs2.len(), 1, "coalesced burst produced one clean step: {reqs2:?}");
    assert!(reqs2[0].0 > v1);

    // Stalled client that stops acknowledging must NOT freeze resize past the 40 ms timeout fallback.
    lab.pointer(1506, 700);
    sleep(Duration::from_millis(55));
    until("40 ms timeout fallback advances stalled resize", || lab.inner(win).2 == 1000);

    // ButtonRelease ALWAYS commits the exact final pointer size immediately regardless of sync wait.
    lab.pointer(1546, 700);
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.outer(win), (500, 400, 1040, 600), "exact final geometry on release");
}

#[test]
fn reduce_motion_in_a11y_json_overrides_window_physics_live_and_at_startup() {
    let mut lab = Lab::bare("reduce_motion");
    lab.configure(json!({"key_bindings": true}));
    lab.frames_config(json!({"window_physics": "elastic"}));
    let a11y_path = lab.dir.join("config/nfua/shell/a11y.json");
    fs::write(&a11y_path, json!({"reduce_motion": true}).to_string()).unwrap();

    lab.start_wm(&[]);
    assert_eq!(lab.status()["frame_look"]["window_physics"], "elastic");
    assert_eq!(lab.status()["window_physics"], "off", "reduce_motion forces physics off at startup");

    let win = lab.normal(400, 300, 800, 600);
    lab.chord(&[SUPER, LEFT]);
    assert_eq!(lab.outer(win), (0, 0, 1920, 2160), "instant placement when reduce_motion is true");
    assert_eq!(lab.status()["gliding_windows"], 0);

    // Turning reduce_motion off reloads live without --reload.
    fs::write(&a11y_path, json!({"reduce_motion": false}).to_string()).unwrap();
    until("reduce_motion off live reload", || lab.status()["window_physics"] == "elastic");
    lab.chord(&[SUPER, RIGHT]);
    let seen = lab.glide_until(win, (400, 300, 804, 664));
    assert!(seen.len() >= 2, "glides once reduce_motion is turned off: {seen:?}");

    // Turning reduce_motion back on turns physics back off live.
    fs::write(&a11y_path, json!({"reduce_motion": true}).to_string()).unwrap();
    until("reduce_motion on live reload", || lab.status()["window_physics"] == "off");
}

#[test]
fn background_activate_during_drag_or_fullscreen_demotes_to_demands_attention() {
    let lab = Lab::new("activate_block");
    let a = lab.normal(200, 200, 800, 600);
    let b = lab.normal(1400, 200, 800, 600);
    let attention = lab.atom("_NET_WM_STATE_DEMANDS_ATTENTION");

    // Over a fullscreen window, background app activation (source = 1) must not steal focus.
    lab.message(a, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    lab.change_state(a, 1, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    assert_eq!(lab.active(), a);

    lab.message(b, lab.a._NET_ACTIVE_WINDOW, [1, 0, 0, 0, 0]);
    assert_eq!(lab.active(), a, "background app must not steal focus from fullscreen game");
    assert!(lab.states(b).contains(&attention), "demoted to _NET_WM_STATE_DEMANDS_ATTENTION");

    // Switcher/taskbar activation (source = 2) still switches away from fullscreen when not dragging.
    lab.message(b, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), b);

    // During an active pointer drag, even source = 2 activation must not interrupt the drag.
    lab.change_state(a, 0, lab.a._NET_WM_STATE_FULLSCREEN, 0);
    lab.message(a, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    let start = lab.title_point(a);
    lab.pointer(start.0, start.1);
    lab.button(1, true);
    lab.pointer(start.0 + 40, start.1 + 20);
    lab.settle();
    lab.message(b, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), a, "active drag keeps focus");
    assert!(lab.states(b).contains(&attention), "demoted during drag");
    lab.button(1, false);
    lab.settle();
}

#[test]
fn scroll_wheel_keeps_drag_mid_glide_click_holds_and_super_z_outside_click_ungrabs() {
    let mut lab = Lab::bare("drag_wheel_flyout");
    lab.configure(json!({"key_bindings": true}));
    lab.frames_config(json!({"window_physics": "springs"}));
    lab.start_wm(&[]);
    let win = lab.normal(400, 300, 800, 600);
    let _other = lab.normal(2400, 1000, 600, 400);
    lab.message(win, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    assert_eq!(lab.active(), win);

    // 1. Clicking a snapped window mid-glide must hold in place rather than teleporting to target.
    lab.key(SUPER, true);
    lab.key(RIGHT, true);
    lab.key(RIGHT, false);
    lab.key(SUPER, false);
    until("window to start gliding toward 1920", || {
        let cur = lab.frame_now(win);
        cur.0 > 400 && cur.0 < 1850
    });
    let mid = lab.frame_now(win);
    lab.pointer(mid.0 + mid.2 / 2, mid.1 + 14);
    lab.button(1, true);
    lab.settle();
    let held = lab.frame_now(win);
    assert!(held.0 < 1900, "mid-glide click must not teleport window to 1920: held={held:?}");
    lab.button(1, false);
    lab.glide_until(win, (1920, 0, 1920, 2160));

    // 2. Scroll-wheel Button4/5 press+release during an active Button1 drag must not terminate drag.
    lab.chord(&[SUPER, LEFT]);
    lab.glide_until(win, (400, 300, 804, 664));
    let start = lab.title_point(win);
    lab.pointer(start.0, start.1);
    lab.button(1, true);
    lab.pointer(start.0 + 100, start.1);
    lab.settle();
    lab.button(4, true);
    lab.button(4, false);
    lab.button(5, true);
    lab.button(5, false);
    lab.pointer(start.0 + 300, start.1);
    lab.settle();
    assert_eq!(lab.outer(win).0, 700, "drag continued past scroll wheel events");
    lab.button(1, false);
    lab.settle();
    assert_eq!(lab.status()["gliding_windows"], 0, "springs drops window where released");

    // 3. Super+Z flyout followed by clicking outside releases keyboard grab so clients receive keys.
    let probe = lab.raw_window(200, 200, 500, 400);
    let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS);
    lab.conn.change_window_attributes(probe, &aux).unwrap();
    lab.map_managed(probe);
    lab.message(probe, lab.a._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    const XK_Z: u32 = 0x7a;
    const XK_A: u32 = 0x61;
    lab.key(SUPER, true);
    lab.key(XK_Z, true);
    lab.key(XK_Z, false);
    lab.key(SUPER, false);
    lab.settle();
    // Click outside flyout (inside probe's client area).
    lab.click(250, 300);
    lab.events();
    lab.key(XK_A, true);
    lab.key(XK_A, false);
    lab.settle();
    let evs = lab.events();
    assert!(
        evs.iter().any(|e| matches!(e, Event::KeyPress(k) if k.event == probe)),
        "focused window received KeyPress after outside click dismissed Super+Z flyout"
    );
}
