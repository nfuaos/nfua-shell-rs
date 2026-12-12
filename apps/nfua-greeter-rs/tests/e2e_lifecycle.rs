//! Greeter lifecycle against a fake `nfua-dm` on a private hidden `Xvfb` (`:170`..`:179`):
//! - an idle login screen sleeps (no periodic wake-ups),
//! - the display manager closing its socket makes the greeter exit with a failure code,
//! - the X server dying makes the greeter exit instead of spinning.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        // Own child only, by PID (never by name). SIGTERM first so Xvfb removes its lock.
        let pid = self.0.id() as libc::pid_t;
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        if wait_exit(&mut self.0, Duration::from_secs(2)).is_none() {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}

fn spawn_xvfb() -> (String, Kill) {
    // Tests in this binary run in parallel: pick and start a display one at a time.
    static ALLOC: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _alloc = ALLOC.lock().unwrap_or_else(|e| e.into_inner());
    for d in 170u32..=179 {
        if Path::new(&format!("/tmp/.X{d}-lock")).exists()
            || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
        {
            continue;
        }
        let disp = format!(":{d}");
        let child = Command::new("prlimit")
            .args(["--core=1:1", "Xvfb", &disp, "-screen", "0", "1280x720x24"])
            .args(["-nolisten", "tcp", "-dpi", "96"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        let guard = Kill(child);
        let sock = format!("/tmp/.X11-unix/X{d}");
        let dl = Instant::now() + Duration::from_secs(5);
        while !Path::new(&sock).exists() {
            assert!(Instant::now() < dl, "Xvfb {disp} did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The display is ours only if the lock names our Xvfb; otherwise another server got
        // there first and ours has exited.
        let owner = std::fs::read_to_string(format!("/tmp/.X{d}-lock")).ok().and_then(|s| s.trim().parse::<u32>().ok());
        if owner != Some(guard.0.id()) {
            continue;
        }
        return (disp, guard);
    }
    panic!("no free hidden display in :170..:179");
}

fn write_frame(s: &mut UnixStream, v: &serde_json::Value) {
    let b = serde_json::to_vec(v).unwrap();
    s.write_all(&(b.len() as u32).to_be_bytes()).unwrap();
    s.write_all(&b).unwrap();
}

fn read_frame(s: &mut UnixStream) -> serde_json::Value {
    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr).unwrap();
    let mut buf = vec![0u8; u32::from_be_bytes(hdr) as usize];
    s.read_exact(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap()
}

/// Answer the greeter's start-up handshake like nfua-dm does.
fn serve_handshake(s: &mut UnixStream) {
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    assert_eq!(read_frame(s)["type"], "connect");
    write_frame(
        s,
        &serde_json::json!({"type": "hints", "default_session": "nfua-rust", "hide_users": false,
            "show_manual_login": false, "lock_hint": false, "select_user": "",
            "autologin_user": "", "autologin_timeout": 0}),
    );
    assert_eq!(read_frame(s)["type"], "list_users");
    write_frame(
        s,
        &serde_json::json!({"type": "users", "users": [{"name": "alice", "display_name": "Alice",
            "image": "", "session": "nfua-rust", "logged_in": false, "login_time": 0}]}),
    );
    assert_eq!(read_frame(s)["type"], "list_sessions");
    write_frame(
        s,
        &serde_json::json!({"type": "sessions", "sessions": [{"key": "nfua-rust", "name": "NFUA OS"}]}),
    );
    assert_eq!(read_frame(s)["type"], "can_power");
    write_frame(
        s,
        &serde_json::json!({"type": "power_caps", "suspend": false, "shutdown": false, "restart": false}),
    );
}

fn spawn_greeter(disp: &str, home: &Path, ready: &Path) -> (Kill, UnixStream) {
    spawn_greeter_env(disp, home, ready, &[])
}

fn spawn_greeter_env(disp: &str, home: &Path, ready: &Path, extra: &[(&str, &Path)]) -> (Kill, UnixStream) {
    let (dm, greeter_end) = UnixStream::pair().unwrap();
    let fd = greeter_end.into_raw_fd();
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-greeter-rs"));
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("DISPLAY", disp)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("cfg"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", home)
        .env("PATH", "/usr/bin:/bin")
        .env("NFUA_DM_FD", fd.to_string())
        .env("NFUA_GREETER_READY", ready)
        .envs(extra.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(home.join("greeter.log")).map_or_else(|_| Stdio::null(), Stdio::from));
    unsafe {
        cmd.pre_exec(move || {
            let rl = libc::rlimit {
                rlim_cur: 1,
                rlim_max: 1,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &rl);
            let flags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn greeter");
    unsafe {
        libc::close(fd);
    }
    (Kill(child), dm)
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let dl = Instant::now() + limit;
    while Instant::now() < dl {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn wait_ready(ready: &Path) {
    let dl = Instant::now() + Duration::from_secs(20);
    while !ready.exists() {
        assert!(Instant::now() < dl, "greeter never became ready");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Voluntary + involuntary context switches of `pid` (each wake-up costs at least one).
fn ctx_switches(pid: u32) -> u64 {
    let st = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    st.lines()
        .filter(|l| l.starts_with("voluntary_ctxt_switches") || l.starts_with("nonvoluntary_ctxt_switches"))
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

fn tmp_home(tag: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("nfua-greeter-life-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn idle_greeter_sleeps_and_exits_when_dm_closes_socket() {
    let (disp, _xvfb) = spawn_xvfb();
    let home = tmp_home("eof");
    let ready = home.join("ready");
    let (mut greeter, mut dm) = spawn_greeter(&disp, &home, &ready);
    serve_handshake(&mut dm);
    wait_ready(&ready);

    // Let start-up settle, then count wake-ups over an idle window.
    std::thread::sleep(Duration::from_millis(500));
    let pid = greeter.0.id();
    let before = ctx_switches(pid);
    std::thread::sleep(Duration::from_secs(3));
    let woke = ctx_switches(pid).saturating_sub(before);
    // Only the minute tick may land inside the window.
    assert!(woke <= 3, "idle greeter woke {woke} times in 3 s");

    // nfua-dm goes away: the greeter must exit (non-zero), not sit on a dead socket.
    let _ = dm.as_raw_fd();
    drop(dm);
    let st = wait_exit(&mut greeter.0, Duration::from_secs(5)).expect("greeter kept running after nfua-dm EOF");
    assert_eq!(st.code(), Some(1));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn greeter_exits_when_x_server_dies() {
    let (disp, mut xvfb) = spawn_xvfb();
    let home = tmp_home("xdead");
    let ready = home.join("ready");
    let (mut greeter, mut dm) = spawn_greeter(&disp, &home, &ready);
    serve_handshake(&mut dm);
    wait_ready(&ready);

    unsafe {
        libc::kill(xvfb.0.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = xvfb.0.wait();
    let t0 = Instant::now();
    let st = wait_exit(&mut greeter.0, Duration::from_secs(5)).expect("greeter kept running after X died");
    assert_ne!(st.code(), Some(0));
    assert!(t0.elapsed() < Duration::from_secs(5));
    drop(dm);
    // Xvfb was SIGKILLed: clear its stale lock + socket (our own display only).
    let num = disp.trim_start_matches(':');
    let _ = fs::remove_file(format!("/tmp/.X{num}-lock"));
    let _ = fs::remove_file(format!("/tmp/.X11-unix/X{num}"));
    let _ = fs::remove_dir_all(&home);
}

/// The greeter's own top-level window ("NFUA Login Screen"): `(x, y, w, h)`.
fn greeter_window_geometry(disp: &str) -> Option<(i16, i16, u16, u16)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState};
    let (conn, screen) = x11rb::rust_connection::RustConnection::connect(Some(disp)).ok()?;
    let root = conn.setup().roots[screen].root;
    let tree = conn.query_tree(root).ok()?.reply().ok()?;
    for w in tree.children {
        let name = conn
            .get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        if name.value != b"NFUA Login Screen" {
            continue;
        }
        let attrs = conn.get_window_attributes(w).ok()?.reply().ok()?;
        if attrs.map_state != MapState::VIEWABLE {
            continue;
        }
        let g = conn.get_geometry(w).ok()?.reply().ok()?;
        return Some((g.x, g.y, g.width, g.height));
    }
    None
}

/// The greeter window's geometry once it is mapped at `want`, polling for up to `ms`
/// (ready is signalled before the X server has finished mapping under load).
fn wait_greeter_geometry(disp: &str, want: (i16, i16, u16, u16), ms: u64) -> Option<(i16, i16, u16, u16)> {
    let dl = std::time::Instant::now() + Duration::from_millis(ms);
    loop {
        let g = greeter_window_geometry(disp);
        if g == Some(want) || std::time::Instant::now() >= dl {
            return g;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn greeter_rebuilds_after_randr_output_changes() {
    if Command::new("xrandr").arg("--version").output().is_err() {
        eprintln!("xrandr not installed: skipped");
        return;
    }
    let (disp, _xvfb) = spawn_xvfb();
    let home = tmp_home("randr");
    let ready = home.join("ready");
    let (mut greeter, mut dm) = spawn_greeter(&disp, &home, &ready);
    serve_handshake(&mut dm);
    wait_ready(&ready);
    assert_eq!(wait_greeter_geometry(&disp, (0, 0, 1280, 720), 3000), Some((0, 0, 1280, 720)));

    // Xvfb can't hot-plug a second output, but switching its only CRTC off and on again sends
    // the same RandR CRTC/output notifications a monitor waking from DPMS does.
    let xr = |args: &[&str]| {
        let _ = Command::new("xrandr")
            .arg("-display")
            .arg(&disp)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    xr(&["--output", "screen", "--off"]);
    std::thread::sleep(Duration::from_millis(300));
    xr(&["--output", "screen", "--auto"]);
    std::thread::sleep(Duration::from_millis(500));

    assert!(greeter.0.try_wait().unwrap().is_none(), "greeter died on an output change");
    assert_eq!(
        wait_greeter_geometry(&disp, (0, 0, 1280, 720), 3000),
        Some((0, 0, 1280, 720)),
        "login window must cover the output again after the change"
    );
    drop(dm);
    let st = wait_exit(&mut greeter.0, Duration::from_secs(5)).expect("greeter kept running");
    assert_eq!(st.code(), Some(1));
    let _ = fs::remove_dir_all(&home);
}

/// Keycode whose core mapping carries `keysym` (any column).
fn keycode_for(conn: &x11rb::rust_connection::RustConnection, keysym: u32) -> u8 {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;
    let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
    let km = conn.get_keyboard_mapping(min, max - min + 1).unwrap().reply().unwrap();
    let per = km.keysyms_per_keycode as usize;
    let idx = km.keysyms.chunks(per).position(|c| c.contains(&keysym)).expect("keysym on keyboard");
    min + idx as u8
}

/// Play nfua-dm until the greeter answers the password prompt; return that answer.
fn capture_password(dm: &mut UnixStream) -> String {
    loop {
        let f = read_frame(dm);
        write_frame(dm, &serde_json::json!({"type": "ok"}));
        match f["type"].as_str() {
            Some("authenticate") => write_frame(
                dm,
                &serde_json::json!({"type": "event", "event": "prompt", "text": "Password:",
                    "secret": true, "auth_id": f["auth_id"]}),
            ),
            Some("respond") => return f["response"].as_str().unwrap_or_default().to_string(),
            _ => {}
        }
    }
}

/// A greeter on its own hidden Xvfb, with a test client that also keeps the server from
/// resetting (a reset wipes the XKB keymap and lock state).
struct KeyRig {
    disp: String,
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    dm: UnixStream,
    home: PathBuf,
    greeter: Kill,
    _xvfb: Kill,
}

impl KeyRig {
    /// `setxkb` runs before the greeter starts; `conf` is the whole hermetic greeter conf.
    fn start(tag: &str, setxkb: &[&str], conf: &str) -> Self {
        Self::start_with(tag, conf, |disp| {
            if !setxkb.is_empty() {
                x_tool(disp, "setxkbmap", setxkb);
            }
        })
    }

    /// `prep` changes the server's keyboard set-up before the greeter starts.
    fn start_with(tag: &str, conf: &str, prep: impl FnOnce(&str)) -> Self {
        let (disp, xvfb) = spawn_xvfb();
        let (conn, screen) = x11rb::rust_connection::RustConnection::connect(Some(&disp)).unwrap();
        let root = conn.setup().roots[screen].root;
        let home = tmp_home(tag);
        prep(&disp);
        let ready = home.join("ready");
        let conf_path = home.join("greeter.conf");
        fs::write(&conf_path, conf).unwrap();
        let (greeter, mut dm) = spawn_greeter_env(
            &disp,
            &home,
            &ready,
            &[("NFUA_HARNESS", Path::new("1")), ("NFUA_GREETER_CONF", &conf_path)],
        );
        serve_handshake(&mut dm);
        wait_ready(&ready);
        KeyRig { disp, conn, root, dm, home, greeter, _xvfb: xvfb }
    }

    fn kc(&self, keysym: u32) -> u8 {
        keycode_for(&self.conn, keysym)
    }

    /// Raw XTEST key event (`press` / release) from `device` (0 = the core XTEST keyboard; any
    /// other slave takes the XInput 1 DeviceKeyPress / DeviceKeyRelease event types).
    fn key_event(&self, kc: u8, press: bool, device: u8) {
        use x11rb::connection::{Connection, RequestConnection};
        use x11rb::protocol::xtest::ConnectionExt as XtestExt;
        let kind = if device == 0 {
            if press { 2 } else { 3 }
        } else {
            let xi = self.conn.extension_information("XInputExtension").unwrap().expect("XInput");
            xi.first_event + if press { 1 } else { 2 }
        };
        self.conn.xtest_fake_input(kind, kc, 0, self.root, 0, 0, device).unwrap().check().unwrap();
        self.conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(30));
    }

    fn tap(&self, keysym: u32) {
        let kc = self.kc(keysym);
        self.key_event(kc, true, 0);
        self.key_event(kc, false, 0);
    }

    /// Hold `held` (in order), tap `keysym` (0 = none), release `held` (reverse order).
    fn chord(&self, held: &[u32], keysym: u32) {
        for &h in held {
            self.key_event(self.kc(h), true, 0);
        }
        if keysym != 0 {
            self.tap(keysym);
        }
        for &h in held.iter().rev() {
            self.key_event(self.kc(h), false, 0);
        }
    }

    /// Core-protocol modifier state of the keyboard (`Mod2` = NumLock in the stock keymap).
    fn numlock_on(&self) -> bool {
        use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
        let mask = self.conn.query_pointer(self.root).unwrap().reply().unwrap().mask;
        mask.contains(KeyButMask::MOD2)
    }

    /// Give the greeter time to see what the server just did.
    fn settle(&self) {
        std::thread::sleep(Duration::from_millis(400));
    }

    fn finish(mut self) {
        drop(std::mem::replace(&mut self.dm, UnixStream::pair().unwrap().0));
        let _ = wait_exit(&mut self.greeter.0, Duration::from_secs(5));
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn x_tool(disp: &str, tool: &str, args: &[&str]) {
    let st = Command::new(tool)
        .args(args)
        .env("DISPLAY", disp)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap_or_else(|e| panic!("{tool}: {e}"));
    assert!(st.success(), "{tool} {args:?} failed: {st}");
}

const KP_1: u32 = 0xffb1;
const KP_DELETE: u32 = 0xff9f;
const RETURN: u32 = 0xff0d;
const NUM_LOCK: u32 = 0xff7f;
const CONTROL_L: u32 = 0xffe3;
const SHIFT_L: u32 = 0xffe1;
const RIGHT: u32 = 0xff53;

/// The login screen locks NumLock on (through the keymap's real NumLock modifier) and keypad
/// digits reach the password nfua-dm receives, with raw XTEST keycodes and no Shift.
#[test]
fn numlock_is_on_and_keypad_types_digits_into_the_password() {
    let mut rig = KeyRig::start("numlock", &[], "[greeter]\nnumlock=true\n");
    assert!(rig.numlock_on(), "NumLock not locked on at greeter start");
    for d in 0..9 {
        rig.tap(KP_1 + d);
    }
    rig.tap(0xff8d); // KP_Enter
    assert_eq!(capture_password(&mut rig.dm), "123456789");
    rig.finish();
}

/// `numlock=false` in the greeter conf is honoured: NumLock stays off, the stock keypad gives
/// navigation keys (no digits), and KP_Delete still deletes a Ctrl+A selection.
#[test]
fn numlock_false_conf_keeps_numlock_off_and_kp_delete_deletes() {
    let mut rig = KeyRig::start("numlock-off", &[], "[greeter]\nnumlock=false\n");
    assert!(!rig.numlock_on(), "numlock=false ignored: NumLock locked on at greeter start");
    rig.tap(u32::from(b'a'));
    rig.tap(KP_1); // KP_End: types nothing
    rig.tap(u32::from(b'b'));
    rig.chord(&[CONTROL_L], u32::from(b'a'));
    rig.tap(KP_DELETE); // deletes the selection
    rig.tap(RIGHT); // would drop a selection KP_Delete had left behind
    rig.tap(u32::from(b'c'));
    rig.tap(RETURN);
    assert_eq!(capture_password(&mut rig.dm), "c");
    rig.finish();
}

/// With NumLock on, the keypad's decimal key types '.' instead of acting as Delete.
#[test]
fn keypad_decimal_types_a_dot_with_numlock_on() {
    let mut rig = KeyRig::start("kp-decimal", &[], "[greeter]\nnumlock=true\n");
    rig.tap(KP_1);
    rig.tap(KP_DELETE); // KP_Decimal while NumLock is on
    rig.tap(KP_1 + 1);
    rig.tap(RETURN);
    assert_eq!(capture_password(&mut rig.dm), "1.2");
    rig.finish();
}

/// In the second layout group (Ctrl+Shift to УКР on us,ua) the keypad still types digits: the
/// keypad keys only define group 1, and XKB wraps the group for them.
#[test]
fn keypad_types_digits_in_the_ukrainian_group() {
    let mut rig = KeyRig::start("kp-ua", &["-layout", "us,ua", "-option", ""], "[greeter]\nnumlock=true\n");
    rig.chord(&[CONTROL_L, SHIFT_L], 0); // Ctrl+Shift: next layout on release
    rig.settle();
    rig.tap(u32::from(b'a')); // 'ф' proves the greeter is in group 1
    for d in 0..3 {
        rig.tap(KP_1 + d);
    }
    rig.tap(KP_DELETE);
    rig.tap(RETURN);
    assert_eq!(capture_password(&mut rig.dm), "ф123.");
    rig.finish();
}

/// A keymap change (xmodmap) is picked up by every key path: the old Return keycode now types
/// 'z' instead of submitting, and the keycode that became Return submits.
#[test]
fn keymap_reload_refreshes_shortcut_keys() {
    let mut rig = KeyRig::start("kp-reload", &[], "[greeter]\nnumlock=true\n");
    let old_return = rig.kc(RETURN);
    let f12 = rig.kc(0xffc9);
    rig.tap(u32::from(b'x'));
    x_tool(&rig.disp, "xmodmap", &["-e", &format!("keycode {old_return} = z"), "-e", &format!("keycode {f12} = Return")]);
    rig.key_event(old_return, true, 0);
    rig.key_event(old_return, false, 0);
    rig.key_event(f12, true, 0);
    rig.key_event(f12, false, 0);
    assert_eq!(capture_password(&mut rig.dm), "xz");
    rig.finish();
}

/// Turning NumLock off by hand sticks through a keymap reload and a switch between attached
/// keyboards; a keyboard newly attached to the core keyboard gets NumLock on again.
#[test]
fn numlock_off_by_hand_survives_reload_and_keyboard_switch_but_attach_relocks() {
    let mut rig = KeyRig::start("kp-relock", &[], "[greeter]\nnumlock=true\n");
    assert!(rig.numlock_on());
    rig.tap(NUM_LOCK);
    rig.settle();
    assert!(!rig.numlock_on(), "Num_Lock key did not turn NumLock off");

    x_tool(&rig.disp, "setxkbmap", &["-layout", "us"]);
    rig.settle();
    assert!(!rig.numlock_on(), "keymap reload turned NumLock back on");

    // A key from the "Xvfb keyboard" slave, then from the XTEST slave: two keyboard switches,
    // each a NewKeyboardNotify on the core keyboard.
    let shift = rig.kc(SHIFT_L);
    let xvfb_kbd = xinput_id(&rig.disp, "Xvfb keyboard");
    rig.key_event(shift, true, xvfb_kbd);
    rig.key_event(shift, false, xvfb_kbd);
    rig.key_event(shift, true, 0);
    rig.key_event(shift, false, 0);
    rig.settle();
    assert!(!rig.numlock_on(), "switching keyboards turned NumLock back on");

    // Detach + re-attach a slave keyboard: a real keyboard attach.
    x_tool(&rig.disp, "xinput", &["float", "Xvfb keyboard"]);
    x_tool(&rig.disp, "xinput", &["reattach", "Xvfb keyboard", "Virtual core keyboard"]);
    rig.settle();
    assert!(rig.numlock_on(), "keyboard attach did not lock NumLock on");
    rig.tap(KP_1);
    rig.tap(RETURN);
    assert_eq!(capture_password(&mut rig.dm), "1");
    rig.finish();
}

/// NumLock bound to Mod3 instead of Mod2: the greeter finds it through the keymap's `NumLock`
/// virtual modifier, locks Mod3 and the keypad types digits.
#[test]
fn numlock_on_a_non_mod2_modifier_comes_from_the_numlock_vmod() {
    let mut rig = KeyRig::start_with("kp-mod3", "[greeter]\nnumlock=true\n", |disp| {
        x_tool(disp, "xmodmap", &["-e", "clear mod2", "-e", "clear mod3", "-e", "add mod3 = Num_Lock"]);
    });
    let log = fs::read_to_string(rig.home.join("greeter.log")).unwrap_or_default();
    assert!(log.contains("numlock true (mask 0x20 from NumLock vmod)"), "greeter log: {log}");
    use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
    let mask = rig.conn.query_pointer(rig.root).unwrap().reply().unwrap().mask;
    assert!(mask.contains(KeyButMask::MOD3) && !mask.contains(KeyButMask::MOD2), "locked mods: {mask:?}");
    rig.tap(KP_1);
    rig.tap(RETURN);
    assert_eq!(capture_password(&mut rig.dm), "1");
    rig.finish();
}

fn xinput_id(disp: &str, name: &str) -> u8 {
    let out = Command::new("xinput").args(["list", "--id-only", name]).env("DISPLAY", disp).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().expect("xinput device id")
}
