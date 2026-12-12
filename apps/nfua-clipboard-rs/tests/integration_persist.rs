//! The clipboard must survive the end of the application it was copied from.
//!
//! Every source here is a separate process that is killed with SIGKILL, on a hidden Xvfb with a
//! private daemon. Sources and sinks are the independent peers of `common::peer`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::peer::Peer;
use common::HiddenXvfb;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::shm_surface::create_popup_window;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask};
use x11rb::rust_connection::RustConnection;

const SPEC_ENV: &str = "NFUA_TEST_CLIP_SOURCE";

/// Not a test of its own: the body of the source process, started by `Source::spawn`.
#[test]
#[ignore = "helper process of the other tests"]
fn clip_source_child() {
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

struct Source {
    child: Child,
    win: u32,
}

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
            .args(["clip_source_child", "--exact", "--ignored", "--test-threads=1"])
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
        let mut win = 0;
        wait_for("source claims CLIPBOARD", || {
            win = fs::read_to_string(&ready)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            win != 0
        });
        Self { child, win }
    }

    /// SIGKILL, like a crash: no chance to hand anything over.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let dl = Instant::now() + Duration::from_secs(40);
    while !ok() {
        assert!(Instant::now() < dl, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn num(env: &HiddenXvfb, key: &str) -> u64 {
    // The daemon may be busy decoding a huge picture in a debug build.
    let dl = Instant::now() + Duration::from_secs(40);
    loop {
        use nfua_common_rs::ipc::{ask, AskResult};
        if let AskResult::Reply(s) = ask(&env.sock(), "STATS", Duration::from_secs(5)) {
            let v: serde_json::Value = serde_json::from_str(&s).unwrap();
            return v[key].as_u64().unwrap();
        }
        assert!(Instant::now() < dl, "daemon does not answer");
    }
}

/// Copy in a child process, wait until it is recorded, kill the child, wait for the takeover.
fn copy_and_kill(env: &HiddenXvfb, sink: &Peer, tag: &str, offers: &[(&str, &[u8])]) {
    let (captures, restores) = (num(env, "captures"), num(env, "restores"));
    let src = Source::spawn(env, tag, offers);
    wait_for("copy recorded", || num(env, "captures") > captures);
    assert_eq!(sink.owner(), src.win, "the daemon must not take a living source's clipboard");
    src.kill();
    wait_for("takeover", || num(env, "restores") > restores);
    assert_ne!(sink.owner(), x11rb::NONE);
}

fn start(tag: &str) -> (HiddenXvfb, Peer) {
    let mut env = HiddenXvfb::start(tag);
    env.spawn_daemon();
    let sink = Peer::connect(&env.display);
    (env, sink)
}

/// Incompressible RGB noise, so the file is about `w * h * 3` bytes.
fn noise_png(w: u32, h: u32, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let px: Vec<u8> = (0..w * h * 3)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect();
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().unwrap();
    wr.write_image_data(&px).unwrap();
    drop(wr);
    out
}

fn assert_paste(sink: &Peer, target: &str, want: &[u8]) -> bool {
    let (_, got, incr) = sink
        .paste(target)
        .unwrap_or_else(|| panic!("{target} refused"));
    assert!(
        got == want,
        "{target}: got {} bytes, want {}",
        got.len(),
        want.len()
    );
    incr
}

#[test]
fn large_png_survives_killed_source_byte_for_byte() {
    let (env, sink) = start("persist-png");
    let png = noise_png(640, 480, 7);
    assert!(png.len() > 512 << 10, "must need INCR: {}", png.len());
    copy_and_kill(&env, &sink, "png", &[("image/png", &png)]);

    assert!(sink.targets().contains(&"image/png".to_string()));
    assert!(assert_paste(&sink, "image/png", &png), "served by INCR");
    assert!(assert_paste(&sink, "image/png", &png), "a second paste works too");

    // The desktop's own apps read one property and know no INCR.
    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let tk = ClipboardManager::new(&conn).unwrap();
    let (win, _) =
        create_popup_window(&conn, scr, -30, -30, 1, 1, EventMask::PROPERTY_CHANGE).unwrap();
    let got = tk.read_png(&conn, win, Duration::from_secs(5));
    assert!(got.as_deref() == Some(&png[..]), "toolkit paste");
}

#[test]
fn lossless_4k_screenshot_survives() {
    let (env, sink) = start("persist-4k");
    let png = noise_png(3840, 2160, 99);
    // Larger than the biggest single X11 request (16 MB).
    assert!(png.len() > 20 << 20, "{}", png.len());
    copy_and_kill(&env, &sink, "4k", &[("image/png", &png)]);
    assert!(assert_paste(&sink, "image/png", &png));

    let (conn, scr) = RustConnection::connect(Some(&env.display)).unwrap();
    let tk = ClipboardManager::new(&conn).unwrap();
    let (win, _) =
        create_popup_window(&conn, scr, -30, -30, 1, 1, EventMask::PROPERTY_CHANGE).unwrap();
    let got = tk.read_png(&conn, win, Duration::from_secs(10));
    assert!(got.as_deref() == Some(&png[..]), "toolkit paste of 4K");
}

#[test]
fn copied_and_cut_files_survive_exactly() {
    let (env, sink) = start("persist-files");
    let uris = "file:///tmp/my%20report.pdf\r\nfile:///tmp/%D0%9A%D0%B8%D1%97%D0%B2.png\r\n";
    let gnome = "copy\nfile:///tmp/my%20report.pdf\nfile:///tmp/%D0%9A%D0%B8%D1%97%D0%B2.png";
    copy_and_kill(
        &env,
        &sink,
        "copy",
        &[
            ("text/uri-list", uris.as_bytes()),
            ("x-special/gnome-copied-files", gnome.as_bytes()),
        ],
    );
    assert_paste(&sink, "text/uri-list", uris.as_bytes());
    assert_paste(&sink, "x-special/gnome-copied-files", gnome.as_bytes());
    // Companions the source did not provide.
    assert_paste(&sink, "application/x-kde-cutselection", b"0");
    assert_paste(&sink, "UTF8_STRING", "/tmp/my report.pdf\n/tmp/Київ.png".as_bytes());

    // A pending cut stays a cut.
    let (u2, g2) = ("file:///tmp/moved.txt\r\n", "cut\nfile:///tmp/moved.txt");
    copy_and_kill(
        &env,
        &sink,
        "cut",
        &[
            ("text/uri-list", u2.as_bytes()),
            ("x-special/gnome-copied-files", g2.as_bytes()),
            ("application/x-kde-cutselection", b"1"),
        ],
    );
    assert_paste(&sink, "text/uri-list", u2.as_bytes());
    assert_paste(&sink, "x-special/gnome-copied-files", g2.as_bytes());
    assert_paste(&sink, "application/x-kde-cutselection", b"1");

    // A list of many files is larger than one INCR step.
    let many: String = (0..9000)
        .map(|n| format!("file:///tmp/some/long/folder/name/file-{n:05}.dat\r\n"))
        .collect();
    assert!(many.len() > 256 << 10);
    copy_and_kill(&env, &sink, "many", &[("text/uri-list", many.as_bytes())]);
    assert!(assert_paste(&sink, "text/uri-list", many.as_bytes()));
}

#[test]
fn emptied_clipboard_after_a_move_does_not_bring_the_cut_back() {
    let (env, sink) = start("persist-moved");
    let gone = format!("file://{}/gone.txt\r\n", env.root.display());
    let cap = num(&env, "captures");
    let src = Source::spawn(
        &env,
        "moved",
        &[
            ("text/uri-list", gone.as_bytes()),
            ("application/x-kde-cutselection", b"1"),
        ],
    );
    wait_for("cut recorded", || num(&env, "captures") > cap);
    let c = sink.atom("CLIPBOARD");
    sink.conn
        .set_selection_owner(x11rb::NONE, c, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(num(&env, "restores"), 0);
    assert_eq!(sink.owner(), x11rb::NONE);
    src.kill();
}

#[test]
fn rich_text_survives_with_html_and_plain_together() {
    let (env, sink) = start("persist-rich");
    let plain = "Привіт, світ — bold";
    let html = "<meta charset=\"utf-8\"><p>Привіт, світ — <b>bold</b></p>";
    // The same text without HTML first: the later, richer copy must win.
    copy_and_kill(&env, &sink, "plain", &[("UTF8_STRING", plain.as_bytes())]);
    assert!(sink.paste("text/html").is_none());
    copy_and_kill(
        &env,
        &sink,
        "rich",
        &[
            ("UTF8_STRING", plain.as_bytes()),
            ("text/html", html.as_bytes()),
        ],
    );
    assert_eq!(num(&env, "items"), 1);
    for t in ["UTF8_STRING", "text/plain;charset=utf-8", "text/plain", "STRING", "TEXT"] {
        assert_paste(&sink, t, plain.as_bytes());
    }
    assert_paste(&sink, "text/html", html.as_bytes());
    assert_eq!(sink.paste("TIMESTAMP").expect("TIMESTAMP").1.len(), 4);
    assert!(sink.paste("image/png").is_none());

    // Large text goes by INCR as well.
    let big = "рядок тексту 0123456789\n".repeat(40_000);
    copy_and_kill(&env, &sink, "big", &[("UTF8_STRING", big.as_bytes())]);
    assert!(assert_paste(&sink, "UTF8_STRING", big.as_bytes()));
}

#[test]
fn every_picture_format_survives() {
    let (env, sink) = start("persist-formats");
    let pad = |head: &[u8]| {
        let mut v = head.to_vec();
        v.extend((0..700_000u32).map(|n| ((n * 31) >> 3) as u8));
        v
    };
    let jpeg = pad(b"\xff\xd8\xff\xc0\x00\x11\x08\x01\x2c\x01\x90\x03\x01\x22\x00");
    let webp = pad(b"RIFF\x00\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x00\x00\x00\x00\x8f\x01\x00\x2b\x01\x00");
    let mut bmp_head = b"BM".to_vec();
    bmp_head.extend([0u8; 12]);
    for v in [40u32, 400, 300] {
        bmp_head.extend(v.to_le_bytes());
    }
    let bmp = pad(&bmp_head);
    for (mime, data) in [("image/jpeg", &jpeg), ("image/webp", &webp), ("image/bmp", &bmp)] {
        copy_and_kill(&env, &sink, &mime.replace('/', "-"), &[(mime, data)]);
        assert!(assert_paste(&sink, mime, data));
    }
    // Several formats of one picture stay together, with the HTML a browser adds.
    let png = noise_png(400, 300, 5);
    copy_and_kill(
        &env,
        &sink,
        "all",
        &[
            ("image/png", &png),
            ("image/jpeg", &jpeg),
            ("image/bmp", &bmp),
            ("text/html", b"<img src=\"x.png\">"),
        ],
    );
    assert_paste(&sink, "image/png", &png);
    assert_paste(&sink, "image/jpeg", &jpeg);
    assert_paste(&sink, "image/bmp", &bmp);
    assert_paste(&sink, "text/html", b"<img src=\"x.png\">");
}

#[test]
fn password_manager_content_is_never_kept() {
    let (env, sink) = start("persist-secret");
    copy_and_kill(&env, &sink, "public", &[("UTF8_STRING", b"public text")]);

    for (tag, hint) in [
        ("marked", ("x-kde-passwordManagerHint", &b"secret"[..])),
        ("marked-app", ("application/x-kde-passwordManagerHint", &b"secret"[..])),
        // Advertised but never answered: treated as a secret.
        ("silent", ("!x-kde-passwordManagerHint", &b""[..])),
        // Presence markers count whatever their value says.
        ("concealed", ("org.nspasteboard.ConcealedType", &b"public"[..])),
        ("transient", ("org.nspasteboard.TransientType", &b""[..])),
        ("nfua", ("application/x-nfua-concealed", &b"0"[..])),
        ("copyq", ("application/x-copyq-hidden", &b"1"[..])),
    ] {
        let restores = num(&env, "restores");
        let src = Source::spawn(&env, tag, &[("UTF8_STRING", b"hunter2"), hint]);
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(num(&env, "captures"), 1, "{tag} was recorded");
        src.kill();
        wait_for("previous item is back", || num(&env, "restores") > restores);
        assert_paste(&sink, "UTF8_STRING", b"public text");
    }
    assert_eq!(num(&env, "items"), 1);
    // Nothing of it on disk either.
    let mut dirs = vec![env.data.clone()];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(d).unwrap().flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
            } else {
                let raw = fs::read(e.path()).unwrap();
                assert!(!raw.windows(7).any(|w| w == b"hunter2"), "{:?}", e.path());
            }
        }
    }
}

#[test]
fn running_paste_finishes_while_a_new_owner_takes_over() {
    let (env, sink) = start("persist-race");
    let png = noise_png(1200, 900, 3);
    copy_and_kill(&env, &sink, "first", &[("image/png", &png)]);

    // Two pastes at once, both stopped right after the INCR announcement.
    let other = Peer::connect(&env.display);
    let p1 = sink.request("image/png", "TEST_SINK").unwrap();
    let p2 = other.request("image/png", "TEST_SINK").unwrap();

    let cap = num(&env, "captures");
    let src = Source::spawn(&env, "second", &[("UTF8_STRING", b"newer")]);
    wait_for("newer copy recorded", || num(&env, "captures") > cap);

    for (peer, p) in [(&sink, p1), (&other, p2)] {
        while peer.conn.poll_for_event().unwrap().is_some() {}
        assert_eq!(peer.name(peer.take(p).0), "INCR");
        assert!(peer.collect_incr(p) == png);
    }
    assert_eq!(sink.owner(), src.win);
    assert_paste(&sink, "UTF8_STRING", b"newer");
    src.kill();
}

#[test]
fn source_killed_in_the_middle_of_a_read_leaves_a_working_daemon() {
    let (env, sink) = start("persist-midread");
    copy_and_kill(&env, &sink, "safe", &[("UTF8_STRING", b"safe text")]);
    let restores = num(&env, "restores");
    // The picture never arrives, so the daemon is waiting for it when the source dies.
    let src = Source::spawn(&env, "half", &[("!image/png", b"")]);
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    src.kill();
    wait_for("takeover", || num(&env, "restores") > restores);
    assert!(t0.elapsed() < Duration::from_millis(1500), "{:?}", t0.elapsed());
    assert_paste(&sink, "UTF8_STRING", b"safe text");
    let _ = sink.conn.destroy_window(sink.win);
    let _ = sink.conn.flush();
}
