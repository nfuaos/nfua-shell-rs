//! Hidden-Xvfb tests of `nfua-latency-probe` (`:160` and up only, never a real display;
//! `NFUA_PROBE_TEST_DISPLAYS=300-399` picks another range at or above `:160`).
//!
//! Every child runs under `prlimit --core=1:1`, with a private HOME / XDG dirs and is killed by
//! its own PID only.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nfua_latency_probe_rs::evdev::{InputEvent, EV_REL, EV_SYN, REL_X, REL_Y, SYN_REPORT};
use x11rb::connection::Connection;
use x11rb::protocol::xtest::ConnectionExt as _;

static SEQ: AtomicUsize = AtomicUsize::new(0);
static DISPLAY_LOCK: Mutex<()> = Mutex::new(());

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nfua-latency-probe")
}

/// Displays the tests may use: `:160..=:299` unless `NFUA_PROBE_TEST_DISPLAYS=lo-hi` (never below `:160`).
fn display_range() -> (u32, u32) {
    std::env::var("NFUA_PROBE_TEST_DISPLAYS")
        .ok()
        .and_then(|v| {
            let (a, b) = v.split_once('-')?;
            Some((a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?))
        })
        .filter(|&(a, b)| a >= 160 && a <= b)
        .unwrap_or((160, 299))
}

struct Rig {
    display: Option<String>,
    xvfb: Option<Child>,
    root: PathBuf,
    gui: Option<Child>,
}

impl Rig {
    fn dirs() -> PathBuf {
        let root = std::env::temp_dir().join(format!("nfua-probe-it-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        for d in ["home", "config", "cache", "runtime"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::set_permissions(root.join("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    /// No X server at all (pure CLI paths).
    fn headless() -> Self {
        Self { display: None, xvfb: None, root: Self::dirs(), gui: None }
    }

    fn start(size: &str) -> Self {
        let root = Self::dirs();
        let _g = DISPLAY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (lo, hi) = display_range();
        for n in lo..=hi {
            if Path::new(&format!("/tmp/.X{n}-lock")).exists() || Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() {
                continue;
            }
            let disp = format!(":{n}");
            let mut child = Command::new("prlimit")
                .args(["--core=1:1", "Xvfb", &disp, "-screen", "0", size, "-nolisten", "tcp", "-dpi", "96"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("Xvfb");
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() {
                    return Self { display: Some(disp), xvfb: Some(child), root, gui: None };
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            stop_xvfb(child, n);
        }
        panic!("no free display in :{lo}..:{hi}");
    }

    fn cmd(&self, extra_env: &[(&str, &str)]) -> Command {
        let mut c = Command::new("prlimit");
        c.arg("--core=1:1").arg(bin());
        c.env_clear();
        c.env("PATH", std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
        if let Some(d) = &self.display {
            c.env("DISPLAY", d);
        }
        c.env("HOME", self.root.join("home"));
        c.env("XDG_CONFIG_HOME", self.root.join("config"));
        c.env("XDG_CACHE_HOME", self.root.join("cache"));
        c.env("XDG_RUNTIME_DIR", self.root.join("runtime"));
        c.env("NFUA_LATENCY_PROBE_SERVER", self.root.join("runtime/probe.sock"));
        c.env("NFUA_HARNESS", "1");
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.cmd(env).args(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.run(args, &[]);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
    }

    fn start_gui(&mut self, args: &[&str]) -> u32 {
        let child = self.cmd(&[]).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let pid = child.id();
        self.gui = Some(child);
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if self.json(&["--status"])["running"] == true {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("probe window did not come up");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.gui.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let (Some(c), Some(n)) = (self.xvfb.take(), self.display.as_deref().and_then(|d| d[1..].parse().ok())) {
            stop_xvfb(c, n);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Stop our own Xvfb on `:n` by its PID: SIGTERM first so it removes its own lock file and
/// socket; SIGKILL only if it hangs, and then remove the lock and socket of `:n`, but only
/// while the lock still names our PID (a SIGKILLed server cannot clean up, and stale locks
/// would use up the hidden display range for every later run).
fn stop_xvfb(mut child: Child, n: u32) {
    let pid = child.id();
    // SAFETY: plain kill(2) on the PID of our own child, which is not reaped yet.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    let lock = format!("/tmp/.X{n}-lock");
    if fs::read_to_string(&lock).ok().and_then(|t| t.trim().parse::<u32>().ok()) == Some(pid) {
        let _ = fs::remove_file(&lock);
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{n}"));
    }
}

/// A synthetic 8 kHz circle in the kernel's own byte format.
fn circle_8k(secs: u64, cut: impl Fn(u64) -> bool) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..secs * 8000 {
        if cut(i) {
            continue;
        }
        let t = 5_000_000_000 + i * 125_000;
        let a = i as f64 / 300.0;
        let (dx, dy) = ((a.cos() * 5.0).round() as i32, (a.sin() * 5.0).round() as i32);
        let dx = if dx == 0 && dy == 0 { 1 } else { dx };
        for e in [(EV_REL, REL_X, dx), (EV_REL, REL_Y, dy), (EV_SYN, SYN_REPORT, 0)] {
            out.extend_from_slice(&InputEvent { t_ns: t, kind: e.0, code: e.1, value: e.2 }.encode());
        }
    }
    out
}

#[test]
fn replay_gives_the_exact_rate_and_missing_count() {
    let rig = Rig::headless();
    let clean = rig.root.join("clean.evbin");
    fs::write(&clean, circle_8k(4, |_| false)).unwrap();
    let j = rig.json(&["--replay", clean.to_str().unwrap()]);
    assert_eq!(j["source"], "kernel");
    assert_eq!(j["kernel"]["tier"], 8000);
    assert_eq!(j["kernel"]["packets"], 32_000);
    assert_eq!(j["kernel"]["missing"], 0);
    assert_eq!(j["kernel"]["p50_us"], 125);
    let cut = rig.root.join("cut.evbin");
    // 30 single reports cut out after the first quarter second.
    fs::write(&cut, circle_8k(4, |i| i >= 2000 && i % 1000 == 500 && i < 32_000)).unwrap();
    let j = rig.json(&["--replay", cut.to_str().unwrap()]);
    assert_eq!(j["kernel"]["missing"], 30);
    assert_eq!(j["kernel"]["tier"], 8000);
    let bad = rig.run(&["--replay", "/nonexistent.evbin"], &[]);
    assert!(!bad.status.success());
    let bogus = rig.run(&["--bogus"], &[]);
    assert_eq!(bogus.status.code(), Some(2));
}

#[test]
fn xtest_motion_at_1khz_is_counted_by_xi2() {
    let mut rig = Rig::start("1920x1080x24");
    let pid = rig.start_gui(&["--tab", "input"]);
    let (conn, screen) = x11rb::connect(rig.display.as_deref()).unwrap();
    let root = conn.setup().roots[screen].root;
    conn.xtest_fake_input(6, 0, 0, root, 960, 540, 0).unwrap(); // absolute to the middle
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    for i in 0..3000u32 {
        let dx: i16 = if i % 2 == 0 { 3 } else { -3 };
        conn.xtest_fake_input(6, 1, 0, root, dx, 0, 0).unwrap();
        conn.flush().unwrap();
        let next = start + Duration::from_micros(1000 * u64::from(i + 1));
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(400));
    let j = rig.json(&["--status"]);
    assert_eq!(j["running"], true);
    assert_eq!(j["pid"], pid);
    let n = j["xi2"]["packets"].as_u64().unwrap();
    assert!((2940..=3060).contains(&n), "xi2 packets {n}");
    assert_eq!(j["input"]["source"], "delivery", "XTEST has no kernel node");
    assert_eq!(j["input"]["kernel_timestamps"], "no-node");
    // Quit cleanly; the process must be gone.
    let _ = rig.run(&["--quit"], &[]);
    let mut gui = rig.gui.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && gui.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gui.try_wait().unwrap().is_some(), "still running after --quit");
}

trait SyncOk {
    fn sync_ok(&self);
}
impl<C: Connection> SyncOk for C {
    fn sync_ok(&self) {
        use x11rb::protocol::xproto::ConnectionExt as _;
        let _ = self.get_input_focus().unwrap().reply();
    }
}

/// Voluntary + involuntary context switches of every thread of `pid`.
fn ctxsw(pid: u32) -> u64 {
    let mut total = 0;
    for e in fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        let s = fs::read_to_string(e.path().join("status")).unwrap_or_default();
        for l in s.lines() {
            if let Some(v) = l.strip_prefix("voluntary_ctxt_switches:").or_else(|| l.strip_prefix("nonvoluntary_ctxt_switches:")) {
                total += v.trim().parse::<u64>().unwrap_or(0);
            }
        }
    }
    total
}

/// The real probe process (prlimit execs it, so the PID is the same).
#[test]
fn an_idle_window_does_not_wake_up() {
    let mut rig = Rig::start("1920x1080x24");
    let pid = rig.start_gui(&["--tab", "input"]);
    std::thread::sleep(Duration::from_millis(800));
    let a = ctxsw(pid);
    std::thread::sleep(Duration::from_secs(3));
    let b = ctxsw(pid);
    let per_s = (b - a) as f64 / 3.0;
    assert!(per_s <= 11.0, "{per_s} context switches/s with the mouse still");
    let idle_per_s = per_s;
    // The System tab takes one snapshot on entry and arms no timer while idle.
    let _ = rig.cmd(&[]).args(["--tab", "system"]).output().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(rig.json(&["--status"])["system"]["sampling_left"], 0, "an idle System tab samples nothing");
    let a = ctxsw(pid);
    std::thread::sleep(Duration::from_secs(3));
    let b = ctxsw(pid);
    let per_s = (b - a) as f64 / 3.0;
    assert!(per_s <= idle_per_s + 1.0, "{per_s}/s idle on the System tab, {idle_per_s}/s on Input: it must not tick");
    // `Sample 10 s` arms the 1 Hz timer, a second press stops it again.
    let display = rig.display.clone().unwrap();
    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let (_, wx, wy) = probe_window(&conn, root);
    let click = |x: i32, y: i32| {
        conn.xtest_fake_input(6, 0, 0, root, (wx + x) as i16, (wy + y) as i16, 0).unwrap();
        conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0).unwrap();
        conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0).unwrap();
        conn.sync_ok();
        std::thread::sleep(Duration::from_millis(300));
    };
    // `Sample 10 s` at (168, 76) 160×26 at 100 %.
    click(248, 89);
    let left = rig.json(&["--status"])["system"]["sampling_left"].as_u64().unwrap();
    assert!((1..=10).contains(&left), "sampling armed: {left}");
    std::thread::sleep(Duration::from_millis(2200));
    let later = rig.json(&["--status"])["system"]["sampling_left"].as_u64().unwrap();
    assert!(later < left, "it samples once a second: {left} → {later}");
    click(248, 89);
    assert_eq!(rig.json(&["--status"])["system"]["sampling_left"], 0, "a second press stops it");
}

#[test]
fn the_present_proof_runs_on_the_virtual_vblank_or_refuses() {
    let rig = Rig::start("1280x720x24");
    let j = rig.json(&["--proof-seconds", "3", "--backend", "present"]);
    assert_eq!(j["backend"], "XPresent");
    if j["ended"] == "NoVblank" {
        assert!(j["warnings"].as_array().unwrap().iter().any(|w| w == "no-vblank"));
        assert_eq!(j["verdict"], "NoVblank");
        return;
    }
    let vbl = j["vblanks"].as_u64().unwrap();
    assert!(vbl >= 100, "VBlank count must rise: {j}");
    assert_eq!(j["discarded"], 0);
    assert_eq!(j["missed"], 0, "{j}");
    assert_eq!(j["mode"], "COPY", "a virtual server only copies");
    assert_eq!(j["verdict"], "Running", "3 s is never enough for a ZERO SKIP verdict");
    // The GLX path refuses without a swap-interval / video-sync extension instead of faking.
    let g = rig.json(&["--proof-seconds", "1", "--backend", "glx"]);
    if g["ended"] == "NoVblank" {
        assert_eq!(g["verdict"], "NoVblank");
    }
}

const KNOWN: &[(u8, u8, u8)] = &[
    (0x10, 0x12, 0x16),
    (0x1a, 0x1d, 0x23),
    (0x34, 0x39, 0x42),
    (0xec, 0xee, 0xf1),
    (0x9a, 0xa1, 0xac),
    (0x38, 0xbd, 0xf8),
    (0x3d, 0xd6, 0x8c),
    (0xf5, 0xb7, 0x2e),
    (0xff, 0x4d, 0x4d),
    (0x1f, 0x4e, 0x66),
    (0x0e, 0x5a, 0x7a),
    (0x1c, 0x30, 0x3a),
    (0x30, 0x26, 0x3a),
    (0x56, 0x63, 0x73),
    // The gold centre of the NFUA logo.
    (0xff, 0xd7, 0x00),
];

fn read_png(p: &Path) -> (u32, u32, Vec<u8>) {
    let dec = png::Decoder::new(std::io::BufReader::new(fs::File::open(p).unwrap()));
    let mut r = dec.read_info().unwrap();
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).unwrap();
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
fn screenshots_are_hard_pixel_at_every_scale_in_both_languages() {
    let rig = Rig::start("3840x2160x24");
    let fixture = rig.root.join("demo.evbin");
    fs::write(&fixture, circle_8k(2, |i| i == 9000)).unwrap();
    let keep = std::env::var_os("NFUA_PROBE_SHOT_DIR").map(PathBuf::from);
    for (scale, dpi) in [("1", "96"), ("1.25", "120"), ("1.5", "144"), ("1.75", "168"), ("2", "192")] {
        for lang in ["en", "uk"] {
            for tab in ["input", "keyboard", "frames", "system", "overview", "card"] {
                let png = rig.root.join(format!("{tab}-{lang}-{scale}.png"));
                let mut args = vec!["--screenshot", png.to_str().unwrap()];
                if tab == "card" {
                    args.push("--card");
                } else {
                    args.extend(["--tab", tab]);
                }
                if matches!(tab, "input" | "keyboard" | "overview" | "card") {
                    args.extend(["--replay", fixture.to_str().unwrap()]);
                }
                // The Overview tab is layout B's.
                let layout = if tab == "overview" { "b" } else { "a" };
                let out = rig.run(&args, &[("NFUA_SCALE_FACTOR", scale), ("NFUA_LANG", lang), ("NFUA_XFT_DPI", dpi), ("NFUA_PROBE_LAYOUT", layout)]);
                assert!(out.status.success(), "{tab} {lang} {scale}: {}", String::from_utf8_lossy(&out.stderr));
                let (w, h, px) = read_png(&png);
                let s: f32 = scale.parse().unwrap();
                let (palette, size) = if tab == "card" {
                    (&nfua_probe_core::card::PALETTE[..], nfua_probe_core::card::card_size(s))
                } else {
                    (KNOWN, ((960.0 * s).round() as u32, (680.0 * s).round() as u32))
                };
                assert_eq!((w, h), size, "{tab} {scale}");
                let mut odd = 0usize;
                for c in px.as_chunks::<4>().0 {
                    assert_eq!(c[3], 255, "opaque");
                    if !palette.contains(&(c[0], c[1], c[2])) {
                        odd += 1;
                    }
                }
                assert_eq!(odd, 0, "{tab} {lang} {scale}: {odd} pixels outside the palette (blurred text or seams)");
                if let Some(dir) = &keep {
                    let _ = fs::create_dir_all(dir);
                    let _ = fs::copy(&png, dir.join(png.file_name().unwrap()));
                }
            }
        }
    }
}

/// Write `Xft.dpi: 96` into the root window's RESOURCE_MANAGER, as a stale `xrdb` leaves it.
fn stale_xft_dpi(display: &str) {
    use x11rb::protocol::xproto::{AtomEnum, PropMode};
    use x11rb::wrapper::ConnectionExt as _;
    let (conn, screen) = x11rb::connect(Some(display)).unwrap();
    let root = conn.setup().roots[screen].root;
    conn.change_property8(PropMode::REPLACE, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, b"Xft.dpi:\t96\n").unwrap();
    conn.sync_ok();
}

#[test]
fn scale_json_beats_a_stale_96_dpi_in_both_languages() {
    let rig = Rig::start("3840x2160x24");
    stale_xft_dpi(rig.display.as_deref().unwrap());
    let fixture = rig.root.join("demo.evbin");
    fs::write(&fixture, circle_8k(1, |_| false)).unwrap();
    let shot = |name: &str, extra: &[&str], lang: &str| {
        let png = rig.root.join(name);
        let mut args = vec!["--screenshot", png.to_str().unwrap(), "--replay", fixture.to_str().unwrap()];
        args.extend(extra);
        let layout = if extra.contains(&"overview") { "b" } else { "a" };
        let out = rig.run(&args, &[("NFUA_LANG", lang), ("NFUA_PROBE_LAYOUT", layout)]);
        assert!(out.status.success(), "{name}: {}", String::from_utf8_lossy(&out.stderr));
        let (w, h, _) = read_png(&png);
        (w, h)
    };
    // Without scale.json the stale 96 DPI means 100 %.
    assert_eq!(shot("plain.png", &["--tab", "input"], "en"), (960, 680));
    let dir = rig.root.join("config/nfua/shell");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("scale.json"), "{\"scale\": 2.0}").unwrap();
    for lang in ["en", "uk"] {
        for extra in [&["--tab", "input"][..], &["--tab", "keyboard"], &["--tab", "system"], &["--tab", "frames"], &["--tab", "overview"]] {
            assert_eq!(shot(&format!("s2-{lang}.png"), extra, lang), (1920, 1360), "{lang} {extra:?}: scale.json 2.0 wins over Xft.dpi 96");
        }
        assert_eq!(shot(&format!("c2-{lang}.png"), &["--card"], lang), (2400, 1260), "{lang}: the 1200×630 card at 200 %");
    }
}

/// Take `_NET_WM_CM_S0` like a compositor does; the returned connection keeps it.
fn claim_compositor(display: &str) -> x11rb::rust_connection::RustConnection {
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
    let (conn, screen) = x11rb::connect(Some(display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let win = conn.generate_id().unwrap();
    conn.create_window(0, win, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new()).unwrap();
    let atom = conn.intern_atom(false, b"_NET_WM_CM_S0").unwrap().reply().unwrap().atom;
    conn.set_selection_owner(win, atom, x11rb::CURRENT_TIME).unwrap();
    conn.sync_ok();
    conn
}

fn count_colour(png: &Path, c: (u8, u8, u8)) -> usize {
    let (_, _, px) = read_png(png);
    px.as_chunks::<4>().0.iter().filter(|p| (p[0], p[1], p[2]) == c).count()
}

fn has_colour(png: &Path, c: (u8, u8, u8), rows: std::ops::Range<u32>) -> bool {
    let (w, _, px) = read_png(png);
    rows.flat_map(|y| (w / 2..w).map(move |x| (x, y))).any(|(x, y)| {
        let i = ((y * w + x) * 4) as usize;
        (px[i], px[i + 1], px[i + 2]) == c
    })
}

#[test]
fn the_display_stack_badge_follows_the_compositor() {
    let mut rig = Rig::start("1920x1080x24");
    let display = rig.display.clone().unwrap();
    rig.start_gui(&["--tab", "input"]);
    assert_eq!(rig.json(&["--status"])["display_stack"], "x11-direct");
    let card = rig.root.join("card.png");
    let card_args = ["--screenshot", card.to_str().unwrap(), "--card"];
    let good = nfua_probe_core::card::EMERALD;
    let warn = nfua_probe_core::card::AMBER;
    assert!(rig.run(&card_args, &[]).status.success());
    // The 2 px accent bar across the top carries the stack's colour (the clock pill is amber
    // here: XTEST has no kernel stamps).
    assert!(has_colour(&card, good, 0..2) && !has_colour(&card, warn, 0..2), "a green accent bar for direct scan-out");
    let cm = claim_compositor(&display);
    // A tab switch looks again.
    let _ = rig.run(&["--tab", "system"], &[]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.json(&["--status"])["display_stack"], "x11-composited");
    assert!(rig.run(&card_args, &[]).status.success());
    assert!(has_colour(&card, warn, 0..2) && !has_colour(&card, good, 0..2), "an amber accent bar under a compositor");
    drop(cm);
    std::thread::sleep(Duration::from_millis(100));
    let _ = rig.run(&["--tab", "input"], &[]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.json(&["--status"])["display_stack"], "x11-direct");
}

/// The probe's top-level window and its root position.
fn probe_window(conn: &impl Connection, root: u32) -> (u32, i32, i32) {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, MapState};
    for w in conn.query_tree(root).unwrap().reply().unwrap().children {
        let class = conn.get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64).unwrap().reply().unwrap().value;
        let mapped = conn.get_window_attributes(w).unwrap().reply().unwrap().map_state == MapState::VIEWABLE;
        if mapped && class.starts_with(b"nfua-latency-probe") {
            let t = conn.translate_coordinates(w, root, 0, 0).unwrap().reply().unwrap();
            return (w, i32::from(t.dst_x), i32::from(t.dst_y));
        }
    }
    panic!("no probe window");
}

#[test]
fn the_scroll_bar_drags_pages_and_wheels_in_the_live_window() {
    let mut rig = Rig::start("1280x720x24");
    // 200 % in a 720 px tall screen: the content scrolls.
    let mut cmd = rig.cmd(&[("NFUA_SCALE_FACTOR", "2")]);
    rig.gui = Some(cmd.args(["--tab", "input"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut st = serde_json::Value::Null;
    while Instant::now() < deadline {
        st = rig.json(&["--status"]);
        if st["running"] == true && !st["scroll"]["v_bar"].is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!st["scroll"]["v_bar"].is_null(), "no vertical bar: {st}");
    let (conn, screen) = x11rb::connect(rig.display.as_deref()).unwrap();
    let root = conn.setup().roots[screen].root;
    let (_, wx, wy) = probe_window(&conn, root);
    let max_y = st["scroll"]["max_y"].as_i64().unwrap();
    assert!(max_y > 0);
    let bar = |st: &serde_json::Value, i: usize| -> [i32; 4] {
        let r = &st["scroll"]["v_bar"][i];
        [0, 1, 2, 3].map(|k| r[k].as_i64().unwrap() as i32)
    };
    let to = |x: i32, y: i32| {
        conn.xtest_fake_input(6, 0, 0, root, (wx + x) as i16, (wy + y) as i16, 0).unwrap();
        conn.sync_ok();
    };
    let button = |b: u8, down: bool| {
        conn.xtest_fake_input(if down { 4 } else { 5 }, b, 0, root, 0, 0, 0).unwrap();
        conn.sync_ok();
    };
    let y_now = || {
        std::thread::sleep(Duration::from_millis(150));
        rig.json(&["--status"])["scroll"]["y"].as_i64().unwrap()
    };
    // Wheel down over the content, then back up.
    to(300, 300);
    for _ in 0..3 {
        button(5, true);
        button(5, false);
    }
    let y = y_now();
    assert!(y > 0, "wheel down did not scroll");
    for _ in 0..3 {
        button(4, true);
        button(4, false);
    }
    assert_eq!(y_now(), 0, "wheel up returns to the top");
    // A click on the track under the thumb pages down.
    let st = rig.json(&["--status"]);
    let (track, thumb) = (bar(&st, 0), bar(&st, 1));
    to(track[0] + track[2] / 2, track[1] + track[3] - 3);
    button(1, true);
    button(1, false);
    let paged = y_now();
    assert!(paged > 0, "track click did not page");
    // Drag the thumb, holding it far to the side of the track: it follows the pointer's height.
    let st = rig.json(&["--status"]);
    let thumb_now = bar(&st, 1);
    let grab_y = thumb_now[1] + thumb_now[3] / 2;
    to(thumb[0] + thumb[2] / 2, grab_y);
    button(1, true);
    to(thumb[0] - 240, track[1] + track[3] / 2);
    let mid = y_now();
    assert!(mid > 0 && mid < max_y, "mid-track drag 240 px off the bar: {mid} of {max_y}");
    // Past the end of the track: clamped to the end, still held sideways.
    to(thumb[0] - 240, track[1] + track[3] + 300);
    assert_eq!(y_now(), max_y, "dragging past the end clamps to the end");
    // Back above the top: clamped to the start.
    to(thumb[0] - 120, -200);
    assert_eq!(y_now(), 0, "dragging above the track clamps to the top");
    button(1, false);
    // Released: moving no longer scrolls.
    to(thumb[0] + thumb[2] / 2, track[1] + track[3] - 3);
    assert_eq!(y_now(), 0, "the drag ended on release");
}

/// Start (or restart) the probe window with `env` and `args`, and wait until it shows `tab`.
fn relaunch(rig: &mut Rig, env: &[(&str, &str)], args: &[&str], tab: &str) -> serde_json::Value {
    if let Some(mut c) = rig.gui.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    rig.gui = Some(rig.cmd(env).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let st = rig.json(&["--status"]);
        if st["running"] == true && st["tab"] == tab {
            // One more frame so the bars of the first paint are in.
            std::thread::sleep(Duration::from_millis(200));
            return rig.json(&["--status"]);
        }
        assert!(Instant::now() < deadline, "probe window did not come up on {tab}: {st}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn every_visible_scroll_bar_wheels_pages_drags_and_releases_on_every_tab_and_scale() {
    let mut rig = Rig::start("1024x600x24");
    // A 5-line wheel notch in NFUA's wheel settings (no helper running: the probe applies it).
    let cfg = rig.root.join("config/nfua/scroll");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(cfg.join("config.json"), r#"{"enabled": true, "lines": 5}"#).unwrap();
    let display = rig.display.clone().unwrap();
    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let mut bars_tested = (0, 0);
    for (scale, s) in [("1", 1.0f64), ("1.5", 1.5), ("2", 2.0)] {
        for (tab, layout) in [("input", "a"), ("keyboard", "a"), ("overview", "b")] {
            let env = [("NFUA_SCALE_FACTOR", scale), ("NFUA_PROBE_LAYOUT", layout)];
            let st = relaunch(&mut rig, &env, &["--tab", tab], tab);
            assert_eq!(st["scroll"]["scale"].as_f64(), Some(s), "{tab} @{scale}");
            let (_, wx, wy) = probe_window(&conn, root);
            let to = |x: i32, y: i32| {
                conn.xtest_fake_input(6, 0, 0, root, (wx + x) as i16, (wy + y) as i16, 0).unwrap();
                conn.sync_ok();
            };
            let button = |b: u8, down: bool| {
                conn.xtest_fake_input(if down { 4 } else { 5 }, b, 0, root, 0, 0, 0).unwrap();
                conn.sync_ok();
            };
            let click = |b: u8| {
                button(b, true);
                button(b, false);
            };
            let pos = |vertical: bool| {
                std::thread::sleep(Duration::from_millis(150));
                let st = rig.json(&["--status"]);
                st["scroll"][if vertical { "y" } else { "x" }].as_i64().unwrap()
            };
            let notch = (5.0 * 16.0 * s).round() as i64;
            for vertical in [true, false] {
                let key = if vertical { "v_bar" } else { "h_bar" };
                let st = rig.json(&["--status"]);
                if st["scroll"][key].is_null() {
                    continue;
                }
                let what = format!("{tab} @{scale} {key}");
                let max = st["scroll"][if vertical { "max_y" } else { "max_x" }].as_i64().unwrap();
                assert!(max > 0, "{what}: a bar without anything to scroll");
                let rect = |st: &serde_json::Value, i: usize| -> [i32; 4] {
                    let r = &st["scroll"][key][i];
                    [0, 1, 2, 3].map(|k| r[k].as_i64().unwrap() as i32)
                };
                // The pointer over the content, clear of both bars.
                to((40.0 * s) as i32, (120.0 * s) as i32);
                // Wheel: exactly the configured notch (or to the end), and back.
                let (fwd, back) = if vertical { (5, 4) } else { (7, 6) };
                click(fwd);
                assert_eq!(pos(vertical), notch.min(max), "{what}: one notch is the configured 5 lines");
                click(back);
                assert_eq!(pos(vertical), 0, "{what}: the wheel back returns to the start");
                // A click on the track past the thumb pages forward.
                let st = rig.json(&["--status"]);
                let (track, thumb) = (rect(&st, 0), rect(&st, 1));
                if vertical {
                    to(track[0] + track[2] / 2, track[1] + track[3] - 2);
                } else {
                    to(track[0] + track[2] - 2, track[1] + track[3] / 2);
                }
                click(1);
                let paged = pos(vertical);
                assert!(paged > 0, "{what}: a track click did not page");
                // Drag the thumb to the middle of the track, held far off the bar.
                let st = rig.json(&["--status"]);
                let th = rect(&st, 1);
                to(th[0] + th[2] / 2, th[1] + th[3] / 2);
                button(1, true);
                let travel = if vertical { track[3] - thumb[3] } else { track[2] - thumb[2] };
                if vertical {
                    to(th[0] - 200, track[1] + thumb[3] / 2 + travel / 2);
                } else {
                    to(track[0] + thumb[2] / 2 + travel / 2, th[1] - 200);
                }
                let mid = pos(vertical);
                assert!(mid > 0 && mid < max || travel < 2, "{what}: mid-track drag gave {mid} of {max}");
                // Past the end: clamped to the end.
                if vertical {
                    to(th[0] - 200, track[1] + track[3] + 300);
                } else {
                    to(track[0] + track[2] + 300, th[1] - 200);
                }
                assert_eq!(pos(vertical), max, "{what}: dragging past the end clamps");
                // Released: the pointer moves, the view stays.
                button(1, false);
                if vertical {
                    to(th[0] - 200, track[1]);
                } else {
                    to(track[0], th[1] - 200);
                }
                assert_eq!(pos(vertical), max, "{what}: the drag ended on release");
                // Home again for the other bar.
                click(back);
                for _ in 0..200 {
                    if pos(vertical) == 0 {
                        break;
                    }
                    click(back);
                }
                if vertical {
                    bars_tested.0 += 1;
                } else {
                    bars_tested.1 += 1;
                }
            }
        }
    }
    assert!(bars_tested.0 >= 6, "vertical bars tested: {bars_tested:?}");
    assert!(bars_tested.1 >= 2, "horizontal bars tested: {bars_tested:?}");
}

/// `FILE` with a fake `xdg-open` that records the URL it was asked to open, first on `PATH`.
fn fake_browser(rig: &Rig) -> (String, PathBuf) {
    let bin = rig.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = rig.root.join("opened.txt");
    let script = bin.join("xdg-open");
    fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\n", log.display())).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
    (path, log)
}

#[test]
fn validate_runs_nonce_submit_and_permalink_against_a_local_mock() {
    use nfua_probe_core::http::{MockApi, MOCK_NONCE};
    let rig = Rig::headless();
    let fixture = rig.root.join("private-run.evbin");
    fs::write(&fixture, circle_8k(6, |i| i == 20_000)).unwrap();
    let card = rig.root.join("verified.png");
    let mock = MockApi::start("7k9m2x4p", None).unwrap();
    let out = rig.run(
        &["--validate", "--replay", fixture.to_str().unwrap(), "--handle", "tester", "--screenshot", card.to_str().unwrap(), "--card", "--test-api-base", &mock.base],
        &[("NFUA_SCALE_FACTOR", "1")],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["id"], "7k9m2x4p");
    assert_eq!(j["url"], format!("{}/probe/v/7k9m2x4p", mock.base));
    let seen = mock.requests();
    assert_eq!(seen.iter().map(|r| (r.method.as_str(), r.path.as_str())).collect::<Vec<_>>(), [("POST", "/api/probe/nonce"), ("POST", "/api/probe/submit")]);
    let body: serde_json::Value = serde_json::from_str(&seen[1].body).unwrap();
    assert_eq!(body["nonce"], MOCK_NONCE);
    assert_eq!(body["schema_version"], 1);
    assert_eq!(body["platform"], "linux");
    assert_eq!(body["clock_source"], "kernel_evdev_us");
    assert_eq!(body["handle"], "tester");
    assert_eq!(body["polling_tier_hz"], 8000);
    assert_eq!(body["missing_packets"], 1);
    assert_eq!(body["histogram"].as_array().unwrap().len(), 64);
    assert_eq!(body["wakeup_bins"].as_array().unwrap().len(), 8);
    assert!(body["duration_s"].as_f64().unwrap() >= 5.0);
    for leak in [rig.root.to_str().unwrap(), "private-run", "/dev/input"] {
        assert!(!seen[1].body.contains(leak), "{leak} reached the server");
    }
    // The card carries the id: a green VALIDATED badge in the header and the permalink.
    let (w, h, _) = read_png(&card);
    assert_eq!((w, h), (1200, 630));
    assert!(has_colour(&card, nfua_probe_core::card::EMERALD, 4..66), "verified badge");
    drop(mock);

    // A refusing server: exit 1 with its status, no permalink.
    let refusing = MockApi::start("x", Some(503)).unwrap();
    let out = rig.run(&["--validate", "--replay", fixture.to_str().unwrap(), "--test-api-base", &refusing.base], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("503"), "{}", String::from_utf8_lossy(&out.stderr));
    // The real site never gets a replay: refused before any request.
    let out = rig.run(&["--validate", "--replay", fixture.to_str().unwrap()], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be validated online"));
    // The old environment override moves nothing: the origin stays nfuaos.org (which refuses a
    // replay before any request), the mock never hears of it.
    let ignored = MockApi::start("envbase1", None).unwrap();
    let out = rig.run(&["--validate", "--replay", fixture.to_str().unwrap()], &[("NFUA_PROBE_API_BASE", &ignored.base)]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be validated online"));
    assert!(ignored.requests().is_empty(), "an environment variable never redirects a submission");
    // A test base off this machine is refused outright.
    let out = rig.run(&["--validate", "--replay", fixture.to_str().unwrap(), "--test-api-base", "https://evil.example"], &[]);
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    // Too short a run: the gate says how much is missing.
    let short = rig.root.join("short.evbin");
    fs::write(&short, circle_8k(2, |_| false)).unwrap();
    let mock = MockApi::start("abcd1234", None).unwrap();
    let out = rig.run(&["--validate", "--replay", short.to_str().unwrap(), "--test-api-base", &mock.base], &[("NFUA_LANG", "uk")]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Рухайте мишею 5 с"), "{err}");
    assert!(mock.requests().is_empty(), "nothing is sent before the gate passes");
    // Six seconds are not enough on their own: 12 000 reports (a 2 kHz stream) are refused
    // with the count, before any request, in both languages.
    let thin = rig.root.join("thin.evbin");
    fs::write(&thin, circle_8k(6, |i| i % 4 != 0)).unwrap();
    for (lang, want) in [("en", "Need 20,000 packets to validate (12,000 / 20,000)"), ("uk", "Потрібно 20\u{a0}000 пакетів для підтвердження (12\u{a0}000 / 20\u{a0}000)")] {
        let out = rig.run(&["--validate", "--replay", thin.to_str().unwrap(), "--test-api-base", &mock.base], &[("NFUA_LANG", lang)]);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(want), "{lang}: {err}");
    }
    assert!(mock.requests().is_empty(), "a thin run never reaches the server");
}

/// The text of the `CLIPBOARD` selection as `UTF8_STRING`.
fn read_clipboard(display: &str) -> Option<String> {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, WindowClass};
    let (conn, screen) = x11rb::connect(Some(display)).ok()?;
    let root = conn.setup().roots[screen].root;
    let win = conn.generate_id().ok()?;
    conn.create_window(0, win, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE)).ok()?;
    let atom = |n: &[u8]| conn.intern_atom(false, n).ok()?.reply().ok().map(|r| r.atom);
    let (clip, utf8, prop) = (atom(b"CLIPBOARD")?, atom(b"UTF8_STRING")?, atom(b"NFUA_TEST_CLIP")?);
    conn.convert_selection(win, clip, utf8, prop, x11rb::CURRENT_TIME).ok()?;
    conn.flush().ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(x11rb::protocol::Event::SelectionNotify(e))) = conn.poll_for_event() {
            if e.property == x11rb::NONE {
                return None;
            }
            let r = conn.get_property(true, win, prop, AtomEnum::ANY, 0, 4096).ok()?.reply().ok()?;
            return String::from_utf8(r.value).ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[test]
fn validate_online_in_the_live_window_copies_and_opens_the_permalink() {
    use nfua_probe_core::http::MockApi;
    let mut rig = Rig::start("1920x1080x24");
    let display = rig.display.clone().unwrap();
    let mock = MockApi::start("live1234", None).unwrap();
    let (path, opened) = fake_browser(&rig);
    let mut cmd = rig.cmd(&[("PATH", &path)]);
    rig.gui = Some(cmd.args(["--tab", "input", "--test-api-base", &mock.base]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    while rig.json(&["--status"])["running"] != true {
        assert!(Instant::now() < deadline, "probe window did not come up");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Pressing it before the mouse moved: the gate answers, nothing is sent.
    let out = rig.run(&["--validate"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Move mouse for 5 s"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(mock.requests().is_empty());
    // Fast motion through XTEST (the delivery clock): `n` reports, one every `period_us`.
    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    conn.xtest_fake_input(6, 0, 0, root, 960, 540, 0).unwrap();
    conn.sync_ok();
    let circle = |n: u32, period_us: u64| {
        let start = Instant::now();
        for i in 0..n {
            let dx: i16 = if i % 2 == 0 { 4 } else { -4 };
            conn.xtest_fake_input(6, 1, 0, root, dx, 3, 0).unwrap();
            conn.flush().unwrap();
            let next = start + Duration::from_micros(period_us * u64::from(i + 1));
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        conn.sync_ok();
        std::thread::sleep(Duration::from_millis(300));
    };
    // Six seconds at 1 kHz: long enough, but 6 000 reports are not 20 000. Refused, nothing sent.
    circle(6000, 1000);
    let out = rig.run(&["--validate"], &[]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Need 20,000 packets to validate ("), "{err}");
    assert!(mock.requests().is_empty(), "a thin live run never reaches the server");
    // 15 000 more at 4 kHz: past 20 000, validated.
    circle(15_000, 250);
    let out = rig.run(&["--validate"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let url = format!("{}/probe/v/live1234", mock.base);
    assert_eq!(j["url"], url);
    let body: serde_json::Value = serde_json::from_str(&mock.requests()[1].body).unwrap();
    assert_eq!(body["clock_source"], "xinput2_us");
    assert_eq!(body["display_stack"], "x11_uncomposited");
    assert!(body["packets"].as_u64().unwrap() >= 20_000, "{}", body["packets"]);
    // The payload stays the v1 schema: no local-only key (the acceleration) is ever sent.
    let want: std::collections::BTreeSet<&str> = [
        "schema_version", "nonce", "client_version", "handle", "platform", "os_name", "kernel", "display_stack", "display_label",
        "clock_source", "cpu", "gpu", "mouse", "scheduler", "timer_res_us", "polling_hz", "polling_tier_hz", "duration_s",
        "packets", "missing_packets", "overflow_packets", "stability_pct", "jitter_sigma_us", "p50_us", "p99_us", "p999_us",
        "delivery_p50_us", "delivery_p99_us", "delivery_p999_us", "events_per_wakeup", "frames", "histogram", "wakeup_bins",
    ]
    .into_iter()
    .collect();
    assert_eq!(body.as_object().unwrap().keys().map(String::as_str).collect::<std::collections::BTreeSet<_>>(), want);
    // The link is on the clipboard and went to the browser, once.
    assert_eq!(read_clipboard(&display).as_deref(), Some(url.as_str()));
    let deadline = Instant::now() + Duration::from_secs(3);
    while fs::read_to_string(&opened).unwrap_or_default().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(&opened).unwrap_or_default(), format!("{url}\n"));
    let st = rig.json(&["--status"]);
    assert_eq!(st["validation"]["id"], "live1234");
    let _ = rig.run(&["--quit"], &[]);
}

/// Set (or create) an XI property of `device` from a test client, as libinput would.
fn set_xi_prop(conn: &impl Connection, device: u16, name: &[u8], kind: &[u8], items: x11rb::protocol::xinput::XIChangePropertyAux) {
    use x11rb::protocol::xinput::ConnectionExt as _;
    use x11rb::protocol::xproto::PropMode;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let prop = conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
    let ty = conn.intern_atom(false, kind).unwrap().reply().unwrap().atom;
    let n = match &items {
        x11rb::protocol::xinput::XIChangePropertyAux::Data8(v) => v.len(),
        x11rb::protocol::xinput::XIChangePropertyAux::Data16(v) => v.len(),
        x11rb::protocol::xinput::XIChangePropertyAux::Data32(v) => v.len(),
        _ => 0,
    };
    conn.xinput_xi_change_property(device, PropMode::REPLACE, prop, ty, n as u32, &items).unwrap();
    conn.sync_ok();
}

#[test]
fn mouse_accel_follows_the_libinput_properties_live() {
    use x11rb::protocol::xinput::{ConnectionExt as _, DeviceType, XIChangePropertyAux};
    let mut rig = Rig::start("1920x1080x24");
    let display = rig.display.clone().unwrap();
    let pid = rig.start_gui(&["--tab", "input"]);
    // Xvfb's own mouse has no libinput driver: said so, muted.
    let accel = |rig: &Rig| rig.json(&["--status"])["mouse_accel"].clone();
    assert_eq!(accel(&rig), serde_json::json!({ "state": "unknown", "detail": "No libinput driver" }));
    let (conn, _) = x11rb::connect(Some(&display)).unwrap();
    let devices = conn.xinput_xi_query_device(0u16).unwrap().reply().unwrap().infos;
    let mouse = devices.iter().find(|d| d.type_ == DeviceType::SLAVE_POINTER && !String::from_utf8_lossy(&d.name).contains("XTEST")).unwrap().deviceid;
    let wait_for = |rig: &Rig, state: &str, detail: &str| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let a = accel(rig);
            if a["state"] == state && a["detail"] == detail {
                return;
            }
            assert!(Instant::now() < deadline, "wanted {state} / {detail}, still {a}");
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    // libinput appears with a flat profile at speed 0: one property event, no polling.
    set_xi_prop(&conn, mouse, b"libinput Accel Speed", b"FLOAT", XIChangePropertyAux::Data32(vec![0f32.to_bits()]));
    set_xi_prop(&conn, mouse, b"libinput Accel Profile Enabled", b"INTEGER", XIChangePropertyAux::Data8(vec![0, 1]));
    wait_for(&rig, "flat", "Flat 1:1 · 0.00");
    // Screenshots of the System tab (200 %) and the card read the state on their own.
    let shots = |rig: &Rig, tag: &str| {
        let tab = rig.root.join(format!("system-{tag}.png"));
        let out = rig.run(&["--screenshot", tab.to_str().unwrap(), "--tab", "system"], &[("NFUA_SCALE_FACTOR", "2")]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let card = rig.root.join(format!("card-{tag}.png"));
        let out = rig.run(&["--screenshot", card.to_str().unwrap(), "--card"], &[("NFUA_SCALE_FACTOR", "1")]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        (tab, card)
    };
    let (flat_tab, flat_card) = shots(&rig, "flat");
    // Toggled live on the Input tab: adaptive on, then flat with a speed offset.
    set_xi_prop(&conn, mouse, b"libinput Accel Profile Enabled", b"INTEGER", XIChangePropertyAux::Data8(vec![1, 0]));
    wait_for(&rig, "accel_on", "Adaptive Accel ON");
    set_xi_prop(&conn, mouse, b"libinput Accel Profile Enabled", b"INTEGER", XIChangePropertyAux::Data8(vec![0, 1]));
    set_xi_prop(&conn, mouse, b"libinput Accel Speed", b"FLOAT", XIChangePropertyAux::Data32(vec![0.35f32.to_bits()]));
    wait_for(&rig, "scaled", "Flat · speed +0.35");
    // An idle window still does not wake up on its own.
    std::thread::sleep(Duration::from_millis(300));
    let a = ctxsw(pid);
    std::thread::sleep(Duration::from_secs(2));
    let per_s = (ctxsw(pid) - a) as f64 / 2.0;
    assert!(per_s <= 11.0, "{per_s} context switches/s after the property events");
    // Flat → scaled: the System tab badge and the card's 4th System row turn amber.
    let (scaled_tab, scaled_card) = shots(&rig, "scaled");
    let warn = (0xf5, 0xb7, 0x2e);
    assert!(count_colour(&scaled_tab, warn) > count_colour(&flat_tab, warn) + 100, "amber accel badge on the System tab");
    let (amber, emerald) = (nfua_probe_core::card::AMBER, nfua_probe_core::card::EMERALD);
    assert!(count_colour(&scaled_card, amber) > count_colour(&flat_card, amber) + 50, "amber Mouse accel row on the card");
    assert!(count_colour(&flat_card, emerald) > count_colour(&scaled_card, emerald) + 50, "emerald Mouse accel row on the flat card");
    let _ = rig.run(&["--quit"], &[]);
}

/// Press and release a key by its raw keycode through XTEST (no tool in between: no phantom
/// modifiers on Xvfb).
fn key(conn: &impl Connection, root: u32, keycode: u8) {
    conn.xtest_fake_input(2, keycode, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, keycode, 0, root, 0, 0, 0).unwrap();
    conn.sync_ok();
}

fn keycode_of(conn: &impl Connection, keysym: u32) -> u8 {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1).unwrap().reply().unwrap();
    let per = usize::from(map.keysyms_per_keycode);
    let i = map.keysyms.chunks(per).position(|c| c.first() == Some(&keysym)).expect("keysym in the keymap");
    min + i as u8
}

#[test]
fn the_20s_benchmark_counts_down_records_and_locks_in_the_live_window() {
    use nfua_probe_core::http::MockApi;
    let mut rig = Rig::start("1920x1080x24");
    let display = rig.display.clone().unwrap();
    let mock = MockApi::start("bench2026", None).unwrap();
    let (path, _opened) = fake_browser(&rig);
    let mut cmd = rig.cmd(&[("PATH", &path)]);
    rig.gui = Some(cmd.args(["--tab", "input", "--test-api-base", &mock.base]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    while rig.json(&["--status"])["running"] != true {
        assert!(Instant::now() < deadline, "probe window did not come up");
        std::thread::sleep(Duration::from_millis(50));
    }
    let bench = |rig: &Rig| rig.json(&["--status"])["input"]["bench"].clone();
    let xi2_packets = |rig: &Rig| rig.json(&["--status"])["input"]["xi2"]["packets"].as_u64().unwrap();
    assert_eq!(bench(&rig)["state"], "live");
    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let (_, wx, wy) = probe_window(&conn, root);
    // The pointer over the window (the keyboard focus follows it on a bare Xvfb).
    conn.xtest_fake_input(6, 0, 0, root, (wx + 300) as i16, (wy + 300) as i16, 0).unwrap();
    conn.sync_ok();
    let (space, esc) = (keycode_of(&conn, 0x20), keycode_of(&conn, 0xff1b));
    let wait_state = |rig: &Rig, want: &str| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let b = bench(rig);
            if b["state"] == want {
                return b;
            }
            assert!(Instant::now() < deadline, "wanted {want}, got {b}");
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    // Space freezes the live view, Space again resumes it.
    key(&conn, root, space);
    assert_eq!(wait_state(&rig, "locked")["run"], false);
    key(&conn, root, space);
    wait_state(&rig, "live");
    // Held down: X auto-repeat is a release and a press with one server timestamp (Xvfb does
    // not repeat XTEST keys itself, so the pair is sent in one go). One toggle, not a flicker.
    conn.xtest_fake_input(2, space, 0, root, 0, 0, 0).unwrap();
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(300));
    conn.xtest_fake_input(3, space, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(2, space, 0, root, 0, 0, 0).unwrap();
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(300));
    conn.xtest_fake_input(3, space, 0, root, 0, 0, 0).unwrap();
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(wait_state(&rig, "locked")["run"], false, "a held Space toggles once");
    key(&conn, root, space);
    wait_state(&rig, "live");
    // Esc cancels a countdown; `--bench start` starts one.
    let out = rig.run(&["--bench", "start"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["state"], "countdown");
    key(&conn, root, esc);
    wait_state(&rig, "live");
    // The real run: 2 kHz XTEST motion from the countdown to past the end.
    let motion = {
        let display = display.clone();
        std::thread::spawn(move || {
            let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
            let root = conn.setup().roots[screen].root;
            let start = Instant::now();
            let mut i = 0u64;
            while start.elapsed() < Duration::from_millis(24_500) {
                let dx: i16 = if i.is_multiple_of(2) { 4 } else { -4 };
                conn.xtest_fake_input(6, 1, 0, root, dx, 3, 0).unwrap();
                conn.flush().unwrap();
                i += 1;
                if let Some(d) = (start + Duration::from_micros(500 * i)).checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
            }
            conn.sync_ok();
            i
        })
    };
    let t0 = Instant::now();
    let out = rig.run(&["--bench", "start"], &[]);
    assert!(out.status.success());
    // Counting down: the hand moves, nothing is recorded; the strip counts the seconds.
    std::thread::sleep(Duration::from_millis(1500));
    let b = bench(&rig);
    assert_eq!(b["state"], "countdown", "{b}");
    assert_eq!(xi2_packets(&rig), 0, "the countdown records nothing");
    // A validation in the middle of a run is refused, nothing is sent.
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(bench(&rig)["state"], "recording");
    assert!(xi2_packets(&rig) > 0);
    let out = rig.run(&["--validate"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Wait for the 20s benchmark to finish"), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(mock.requests().is_empty());
    // Locked by itself at 20 s (≥ 20 000 reports at 2 kHz), while the hand still moves.
    let locked = loop {
        let b = bench(&rig);
        if b["state"] == "locked" {
            break b;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "never locked: {b}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(t0.elapsed() < Duration::from_millis(24_000), "locked while the motion still ran");
    assert_eq!(locked["run"], true);
    let elapsed = locked["elapsed_s"].as_f64().unwrap();
    assert!((20.0..20.5).contains(&elapsed), "{locked}");
    let frozen = locked["packets"].as_u64().unwrap();
    assert!(frozen >= 20_000, "{locked}");
    let sent = motion.join().unwrap();
    assert!(sent > frozen + 1000, "the motion went on past the lock ({sent} sent, {frozen} measured)");
    std::thread::sleep(Duration::from_millis(300));
    let st = rig.json(&["--status"]);
    assert_eq!(st["input"]["xi2"]["packets"].as_u64().unwrap(), frozen, "nothing measured after the lock");
    // Validate submits exactly the frozen run.
    let out = rig.run(&["--validate"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let body: serde_json::Value = serde_json::from_str(&mock.requests()[1].body).unwrap();
    assert_eq!(body["packets"].as_u64().unwrap(), frozen);
    assert_eq!(body.as_object().unwrap().len(), 33, "the v1 schema, nothing more");
    let hz = body["polling_hz"].as_u64().unwrap();
    let sustained = st["input"]["xi2"]["sustained_hz"].as_f64().unwrap();
    assert!((hz as f64 - sustained).abs() <= 1.0, "polling_hz {hz} is the sustained rate {sustained}");
    assert!(hz > 0);
    assert_eq!(bench(&rig)["state"], "locked", "still locked after validating");
    // `Live` goes back to measuring.
    let out = rig.run(&["--bench", "live"], &[]);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["state"], "live");
    let _ = rig.run(&["--quit"], &[]);
}

#[test]
fn the_keyboard_tab_measures_x_server_keys_only_while_focused() {
    let mut rig = Rig::start("1920x1080x24");
    let display = rig.display.clone().unwrap();
    // An empty device root: no keyboard node, so the X server's raw keys are the clock.
    let devroot = rig.root.join("devroot");
    fs::create_dir_all(&devroot).unwrap();
    let mut cmd = rig.cmd(&[("NFUA_PROBE_INPUT_ROOT", devroot.to_str().unwrap())]);
    rig.gui = Some(cmd.args(["--tab", "keyboard"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    while rig.json(&["--status"])["running"] != true {
        assert!(Instant::now() < deadline, "probe window did not come up");
        std::thread::sleep(Duration::from_millis(50));
    }
    let kbd = |rig: &Rig| rig.json(&["--status"])["input"]["keyboard"].clone();
    assert_eq!(kbd(&rig)["source"], "no-node");
    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let (_, wx, wy) = probe_window(&conn, root);
    let (a, s) = (keycode_of(&conn, 0x61), keycode_of(&conn, 0x73));
    let tap = |code: u8, hold_ms: u64| {
        conn.xtest_fake_input(2, code, 0, root, 0, 0, 0).unwrap();
        conn.sync_ok();
        std::thread::sleep(Duration::from_millis(hold_ms));
        conn.xtest_fake_input(3, code, 0, root, 0, 0, 0).unwrap();
        conn.sync_ok();
        std::thread::sleep(Duration::from_millis(40));
    };
    // The pointer outside the window: the focus (PointerRoot) is elsewhere, nothing counts.
    conn.xtest_fake_input(6, 0, 0, root, 2, 2, 0).unwrap();
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..4 {
        tap(a, 20);
    }
    std::thread::sleep(Duration::from_millis(200));
    let k = kbd(&rig);
    assert_eq!(k["armed"], false, "{k}");
    assert_eq!(k["stats"]["events"], 0, "keys outside the window are never measured: {k}");
    // Over the window: armed, every transition counts on the X server's delivery clock.
    conn.xtest_fake_input(6, 0, 0, root, (wx + 300) as i16, (wy + 300) as i16, 0).unwrap();
    conn.sync_ok();
    let deadline = Instant::now() + Duration::from_secs(3);
    while kbd(&rig)["armed"] != true {
        assert!(Instant::now() < deadline, "never armed: {}", kbd(&rig));
        std::thread::sleep(Duration::from_millis(30));
    }
    for i in 0..10 {
        tap(if i % 2 == 0 { a } else { s }, 30);
    }
    std::thread::sleep(Duration::from_millis(300));
    let k = kbd(&rig);
    let st = &k["stats"];
    assert_eq!(st["clock"], "delivery", "{k}");
    assert_eq!(st["events"], 20, "{k}");
    assert_eq!(st["taps"], 10, "{k}");
    assert_eq!(st["chatter"], 0, "{k}");
    // Held 30 ms: no tap can be shorter than the hold, and a delivery clock names no USB tier.
    assert!(st["fastest_tap_us"].as_u64().unwrap() >= 29_000, "{k}");
    assert!(st["min_delta_us"].as_f64().unwrap() > 0.0, "{k}");
    assert!(st["tier_hz"].is_null(), "{k}");
    // Receipt stamps: a delivery cadence, never a USB rate bound.
    assert_eq!(st["timing"], "receipt", "{k}");
    assert!(st["floor_hz"].is_null(), "{k}");
    assert!(st["cadence_hz"].as_f64().is_some_and(|c| c > 0.0), "{k}");
    assert_eq!(st["chatter_suspected"], 0, "30 ms taps are not suspected chatter: {k}");
    assert!(!k.to_string().contains("keycode"), "{k}");
    // Another tab: keys are shortcuts again and never measured.
    let _ = rig.run(&["--tab", "input"], &[]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(kbd(&rig)["armed"], false);
    tap(a, 20);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(kbd(&rig)["stats"]["events"], 20);
    let _ = rig.run(&["--quit"], &[]);
}

#[test]
fn the_window_survives_its_own_proof_and_shows_the_frame_skip_verdict() {
    let mut rig = Rig::start("1280x720x24");
    let display = rig.display.clone().unwrap();
    let pid = rig.start_gui(&["--tab", "frames"]);
    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let (_, wx, wy) = probe_window(&conn, root);
    // `Start proof` of the two-column Frames tab at 100 %: (624, 224) 320×40.
    conn.xtest_fake_input(6, 0, 0, root, (wx + 784) as i16, (wy + 244) as i16, 0).unwrap();
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(100));
    conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0).unwrap();
    conn.sync_ok();
    std::thread::sleep(Duration::from_millis(2500));
    // Esc ends the proof (the pointer, and so the focus, is over the fullscreen proof window).
    key(&conn, root, keycode_of(&conn, 0xff1b));
    let deadline = Instant::now() + Duration::from_secs(5);
    let j = loop {
        let j = rig.json(&["--status"]);
        if j["running"] == true && !j["proof"].is_null() {
            break j;
        }
        assert!(Instant::now() < deadline, "the probe closed or never got the proof: {j}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(j["pid"], pid, "the same window, not a new one");
    let proof = &j["proof"];
    if proof["ended"] == "NoVblank" {
        return;
    }
    let fs = &proof["frame_skip"];
    assert!(fs["intervals"].as_u64().unwrap() > 50, "{fs}");
    // Esc after 2.5 s: an incomplete proof, never a clean one, whatever its first second showed.
    assert_eq!(proof["complete"], false, "{proof}");
    assert_eq!(fs["proven_clean"], false, "{fs}");
    // Xvfb copies its frames: never called direct scan-out.
    let verdict = j["frame_verdict"].as_str().unwrap();
    assert!(!verdict.contains("DIRECT"), "{verdict}");
    assert!(["INCOMPLETE", "STALL", "PERIOD"].iter().any(|w| verdict.contains(w)), "{verdict}");
    let _ = rig.run(&["--quit"], &[]);
}
