//! End-to-end tests of `nfua-sessiond` on private hidden `Xvfb` displays (`:260` and up).
//!
//! Every process gets an empty environment, its own home and runtime folder and
//! `RLIMIT_CORE = 1`, and is ended by its exact pid.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nfua_session_rs::xsettings::{decode, Setting, SettingValue};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const BIN: &str = env!("CARGO_BIN_EXE_nfua-sessiond");
static NEXT: AtomicU32 = AtomicU32::new(260);

fn guarded(cmd: &mut Command) -> &mut Command {
    // SAFETY: setrlimit and prctl are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            let lim = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
            libc::setrlimit(libc::RLIMIT_CORE, &lim);
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    }
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A child ended by its pid when dropped.
struct Proc(Child);

impl Proc {
    fn pid(&self) -> i32 {
        self.0.id() as i32
    }
    fn exit_code(&mut self) -> i32 {
        wait_for("process end", || self.0.try_wait().unwrap()).code().unwrap_or(-1)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            // SAFETY: our own unreaped child.
            unsafe { libc::kill(self.pid(), libc::SIGTERM) };
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end && matches!(self.0.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Private display plus home folder.
struct Box_ {
    root: PathBuf,
    display: String,
    conn: RustConnection,
    // Dropped after the connection.
    xvfb: Proc,
}

impl Box_ {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("nfua-sessiond-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["run", "home/.config/nfua/shell", "home/.config/nfua/session", "bin", "etc/autostart"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            assert!((260..300).contains(&n), "no free private display");
            if Path::new(&format!("/tmp/.X{n}-lock")).exists()
                || Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
            {
                continue;
            }
            let display = format!(":{n}");
            let mut cmd = Command::new("Xvfb");
            cmd.args([&display, "-screen", "0", "800x600x24", "-nolisten", "tcp", "-noreset"])
                .env_remove("DISPLAY")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut xvfb = Proc(guarded(&mut cmd).spawn().expect("Xvfb is needed for this test"));
            let conn = wait_for("Xvfb", || match x11rb::connect(Some(&display)) {
                Ok((c, _)) => Some(Some(c)),
                Err(_) => xvfb.0.try_wait().unwrap().map(|_| None),
            });
            if let Some(conn) = conn {
                return Self { root, display, conn, xvfb };
            }
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env_clear()
            .env("NFUA_HARNESS", "1")
            .env("DISPLAY", &self.display)
            .env("HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("XDG_CONFIG_DIRS", self.root.join("etc"))
            .env("PATH", self.root.join("bin"))
            .env("OUT", self.root.join("out"))
            .stdin(Stdio::null());
        guarded(&mut cmd);
        cmd
    }

    fn daemon(&self, args: &[&str]) -> Proc {
        Proc(self.command(args).spawn().unwrap())
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.ok(&["--status"])).unwrap()
    }

    fn config(&self, rel: &str, v: &Value) {
        let path = self.root.join("home/.config").join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, v.to_string()).unwrap();
    }

    fn script(&self, name: &str, body: &str) {
        let p = self.root.join("bin").join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn out(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("out"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count(&self, line: &str) -> usize {
        self.out().iter().filter(|l| *l == line).count()
    }

    fn atom(&self, name: &str) -> u32 {
        self.conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
    }

    fn xroot(&self) -> u32 {
        self.conn.setup().roots[0].root
    }

    /// What a toolkit sees: the property of the selection owner.
    fn xsettings(&self) -> Option<(u32, u32, Vec<Setting>)> {
        let sel = self.atom("_XSETTINGS_S0");
        let owner = self.conn.get_selection_owner(sel).unwrap().reply().unwrap().owner;
        if owner == 0 {
            return None;
        }
        let prop = self.atom("_XSETTINGS_SETTINGS");
        let r = self
            .conn
            .get_property(false, owner, prop, prop, 0, 65536)
            .unwrap()
            .reply()
            .ok()?;
        assert_eq!((r.format, r.bytes_after), (8, 0));
        let (serial, list) = decode(&r.value).expect("a valid XSETTINGS property");
        Some((owner, serial, list))
    }

    fn resources(&self) -> String {
        let r = self
            .conn
            .get_property(false, self.xroot(), AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 65536)
            .unwrap()
            .reply()
            .unwrap();
        String::from_utf8(r.value).unwrap()
    }

    fn keycode(&self, sym: u32) -> u8 {
        let s = self.conn.setup();
        let m = self
            .conn
            .get_keyboard_mapping(s.min_keycode, s.max_keycode - s.min_keycode + 1)
            .unwrap()
            .reply()
            .unwrap();
        let per = usize::from(m.keysyms_per_keycode);
        let i = m.keysyms.chunks(per).position(|row| row[0] == sym);
        s.min_keycode + i.expect("key exists") as u8
    }

    fn key(&self, sym: u32, down: bool) {
        let kind = if down { 2 } else { 3 };
        self.conn
            .xtest_fake_input(kind, self.keycode(sym), 0, self.xroot(), 0, 0, 0)
            .unwrap()
            .check()
            .unwrap();
    }

    fn press(&self, syms: &[u32]) {
        syms.iter().for_each(|&s| self.key(s, true));
        syms.iter().rev().for_each(|&s| self.key(s, false));
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn value<'a>(list: &'a [Setting], name: &str) -> &'a SettingValue {
    &list.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{name} is missing")).value
}

fn text(s: &str) -> SettingValue {
    SettingValue::Str(s.into())
}

fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only checks.
    pid > 0 && unsafe { libc::kill(pid as i32, 0) } == 0
}

const CTRL: u32 = 0xffe3;
const ALT: u32 = 0xffe9;
const SUPER: u32 = 0xffeb;
const SHIFT: u32 = 0xffe1;
const DELETE: u32 = 0xffff;
const NUM_LOCK: u32 = 0xff7f;
const CAPS_LOCK: u32 = 0xffe5;

#[test]
fn xsettings_live_reload_and_replace() {
    let b = Box_::new("xs");
    b.config("nfua/shell/theme.json", &json!({"apps": "dark", "accent": "#0078d7"}));
    b.config("nfua/shell/fonts.json", &json!({"smoothing": "off"}));
    b.config("nfua/shell/scale.json", &json!({"scale": 2}));
    b.config(
        "nfua/session/config.json",
        &json!({"cursor_theme": "test-pointer", "font_name": "Test Sans 11", "icon_theme": "test-icons",
                "xsettings_extra": {"Test/Color": {"color": "#ff0080"}}}),
    );
    b.conn
        .change_property8(
            PropMode::REPLACE,
            b.xroot(),
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            b"*customization:\t-color\nXft.dpi:\t77\n",
        )
        .unwrap()
        .check()
        .unwrap();

    let mut first = b.daemon(&["--xsettings-only"]);
    let (owner, serial, list) = wait_for("the selection", || b.xsettings());
    for (name, want) in [
        ("Xft/DPI", SettingValue::Int(96 * 1024)),
        ("Xft/Antialias", SettingValue::Int(0)),
        ("Xft/Hinting", SettingValue::Int(1)),
        ("Xft/HintStyle", text("hintfull")),
        ("Xft/RGBA", text("none")),
        ("Net/ThemeName", text("Adwaita-dark")),
        ("Net/IconThemeName", text("test-icons")),
        ("Gtk/CursorThemeName", text("test-pointer")),
        ("Gtk/CursorThemeSize", SettingValue::Int(64)),
        ("Gtk/FontName", text("Test Sans 11")),
        ("Gdk/WindowScalingFactor", SettingValue::Int(2)),
        ("Gtk/EnableAnimations", SettingValue::Int(0)),
        ("Test/Color", SettingValue::Color([0xffff, 0, 0x8080, 0xffff])),
    ] {
        assert_eq!(*value(&list, name), want, "{name}");
    }
    let want = "*customization:\t-color\nXft.dpi:\t192\nXft.antialias:\t0\nXft.hinting:\t1\n\
                Xft.hintstyle:\thintfull\nXft.rgba:\tnone\nXcursor.theme:\ttest-pointer\nXcursor.size:\t64\n";
    wait_for("RESOURCE_MANAGER", || (b.resources() == want).then_some(()));
    wait_for("the socket", || (b.status()["running"] == json!(true)).then_some(()));

    // Every shell file is picked up at once, with a new serial and correct change marks.
    b.config("nfua/shell/theme.json", &json!({"apps": "light"}));
    let (s1, l1) = wait_for("theme.json", || {
        let (_, s, l) = b.xsettings()?;
        (*value(&l, "Net/ThemeName") == text("Adwaita")).then_some((s, l))
    });
    assert!(s1 > serial);
    let change = |l: &[Setting], n: &str| l.iter().find(|s| s.name == n).unwrap().last_change;
    assert_eq!(change(&l1, "Net/ThemeName"), s1);
    assert_eq!(change(&l1, "Xft/DPI"), serial);
    b.config("nfua/shell/fonts.json", &json!({"smoothing": "on"}));
    let s2 = wait_for("fonts.json", || {
        let (_, s, l) = b.xsettings()?;
        (*value(&l, "Xft/Antialias") == SettingValue::Int(1)).then_some(s)
    });
    assert!(s2 > s1);
    b.config("nfua/shell/scale.json", &json!({"scale": 1.25}));
    wait_for("scale.json", || {
        let (_, s, l) = b.xsettings()?;
        (s > s2
            && *value(&l, "Xft/DPI") == SettingValue::Int(120 * 1024)
            && *value(&l, "Gdk/WindowScalingFactor") == SettingValue::Int(1))
        .then_some(())
    });
    wait_for("Xft.dpi", || b.resources().contains("Xft.dpi:\t120\n").then_some(()));
    // A broken file keeps the last good values.
    fs::write(b.root.join("home/.config/nfua/shell/scale.json"), "{\"sca").unwrap();
    b.ok(&["--reload-xsettings"]);
    assert_eq!(*value(&b.xsettings().unwrap().2, "Xft/DPI"), SettingValue::Int(120 * 1024));
    // Settings through the socket.
    b.ok(&["--set", "animations", "on"]);
    wait_for("--set", || {
        (*value(&b.xsettings()?.2, "Gtk/EnableAnimations") == SettingValue::Int(1)).then_some(())
    });
    assert_eq!(b.ok(&["--get", "animations"]), "true");

    // A second manager is refused, --replace takes over and the first one leaves cleanly.
    let refused = b.run(&["--xsettings-only"]);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(b.xsettings().unwrap().0, owner);
    let mut second = b.daemon(&["--xsettings-only", "--replace"]);
    assert_eq!(first.exit_code(), 0);
    let new_owner = wait_for("the new owner", || b.xsettings().map(|x| x.0).filter(|w| *w != owner));
    wait_for("the new socket", || {
        let st = b.status();
        (st["pid"] == json!(second.pid()) && st["xsettings"]["window"] == json!(new_owner)).then_some(())
    });
    assert_eq!(b.run(&["--reboot"]).status.code(), Some(1));
    b.ok(&["--logout"]);
    assert_eq!(second.exit_code(), 0);
    assert!(b.xsettings().is_none());
    assert!(!b.root.join("run/nfua-sessiond.sock").exists());
}

/// A brand-new account (no `fonts.json`, no `fonts.conf`, nothing in the X resources) gets sharp
/// text: `Xft.antialias: 0` with full hinting, both in XSETTINGS and in `RESOURCE_MANAGER`.
#[test]
fn a_brand_new_home_publishes_antialiasing_off() {
    let b = Box_::new("fresh");
    assert!(!b.root.join("home/.config/nfua/shell/fonts.json").exists());
    assert!(!b.root.join("home/.config/fontconfig").exists());
    let _d = b.daemon(&["--xsettings-only"]);
    let (_, _, list) = wait_for("the selection", || b.xsettings());
    assert_eq!(*value(&list, "Xft/Antialias"), SettingValue::Int(0));
    assert_eq!(*value(&list, "Xft/HintStyle"), text("hintfull"));
    assert_eq!(*value(&list, "Xft/RGBA"), text("none"));
    let res = wait_for("RESOURCE_MANAGER", || {
        let r = b.resources();
        r.contains("Xft.antialias:").then_some(r)
    });
    assert!(res.contains("Xft.antialias:\t0\n"), "{res}");
    assert!(res.contains("Xft.hintstyle:\thintfull\n"), "{res}");
    assert!(!res.contains("hintslight"), "{res}");
    b.ok(&["--logout"]);
}

#[test]
fn session_services_autostart_and_clean_logout() {
    let b = Box_::new("session");
    let stay = "trap 'echo end-$0 | /usr/bin/sed s,/.*/,, >> \"$OUT\"; exit 0' TERM; while :; do /bin/sleep 0.05; done";
    b.script("nfua-wm", &format!("echo wm $FROM_FILE $XDG_CURRENT_DESKTOP >> \"$OUT\"\n{stay}"));
    b.script("nfua-desktop", &format!("echo desktop >> \"$OUT\"\n{stay}"));
    b.script("nfua-taskbar", "echo taskbar $1 >> \"$OUT\"\nexit 3");
    b.script("nfua-osd", "echo osd >> \"$OUT\"\nexit 0");
    b.script("stubborn", "trap '' TERM\necho stubborn $1 >> \"$OUT\"\nwhile :; do /bin/sleep 0.05; done");
    let home = b.root.join("home/.config");
    fs::create_dir_all(home.join("environment.d")).unwrap();
    fs::write(home.join("environment.d/10.conf"), "FROM_FILE=\"yes\"\n").unwrap();
    fs::create_dir_all(home.join("autostart")).unwrap();
    let desktop = |exec: &str, more: &str| format!("[Desktop Entry]\nType=Application\nName=T\nExec={exec}\n{more}\n");
    fs::write(b.root.join("etc/autostart/a.desktop"), desktop("stubborn sys %U", "")).unwrap();
    fs::write(home.join("autostart/a.desktop"), desktop("stubborn user %U", "")).unwrap();
    fs::write(b.root.join("etc/autostart/hidden.desktop"), desktop("stubborn hidden", "")).unwrap();
    fs::write(home.join("autostart/hidden.desktop"), "[Desktop Entry]\nHidden=true\n").unwrap();
    fs::write(home.join("autostart/nfua-desktop.desktop"), desktop("nfua-desktop", "")).unwrap();
    b.config(
        "nfua/session/config.json",
        &json!({"restart_base_ms": 20, "restart_limit": 2, "wm_wait_ms": 300,
                "autostart_delay_ms": 50, "shutdown_timeout_ms": 700}),
    );
    let mut d = b.daemon(&["--start"]);
    wait_for("autostart", || (b.count("stubborn user") == 1).then_some(()));
    // Foreground services come back after any end, an exit code 0 too. An essential one (the
    // taskbar) never gives up, it only slows down; the others stop after the crash limit.
    let st = wait_for("the crash limit", || {
        let st = b.status();
        let list = st["session"]["services"].as_array()?.clone();
        let state = |n: &str| list.iter().find(|s| s["name"] == n).map(|s| s["state"].clone());
        (b.count("taskbar --daemon") == 3
            && state("nfua-taskbar") == Some(json!("backoff"))
            && state("nfua-osd") == Some(json!("failed")))
        .then_some(st)
    });
    assert_eq!(b.out()[0], "wm yes NFUA");
    assert_eq!(b.count("taskbar --daemon"), 3);
    assert_eq!((b.count("desktop"), b.count("osd")), (1, 3));
    assert_eq!(b.count("stubborn sys") + b.count("stubborn hidden"), 0);

    let services = st["session"]["services"].as_array().unwrap();
    let state = |n: &str| services.iter().find(|s| s["name"] == n).unwrap()["state"].as_str().unwrap();
    assert_eq!(state("window-manager"), "running");
    assert_eq!(state("nfua-desktop"), "running");
    assert_eq!(state("nfua-cad"), "missing");
    let restart = |n: &str| services.iter().find(|s| s["name"] == n).unwrap()["restart"].as_str().unwrap();
    assert_eq!((restart("window-manager"), restart("nfua-power")), ("always", "on-failure"));

    // A service that gave up can be started again by hand.
    assert!(b.ok(&["--restart-service", "nfua-osd"]).contains("nfua-osd"));
    wait_for("osd by hand", || (b.count("osd") == 4).then_some(()));
    assert_eq!(b.run(&["--restart-service", "nfua-desktop"]).status.code(), Some(1), "running");
    assert_eq!(st["session"]["phase"], "up");
    let why = |id: &str| {
        let list = st["session"]["autostart"].as_array().unwrap();
        list.iter().find(|e| e["id"] == id).unwrap()["why"].as_str().unwrap().to_string()
    };
    assert_eq!(why("nfua-desktop.desktop"), "core service");
    assert_eq!(why("hidden.desktop"), "hidden");
    let pids: Vec<i64> = services.iter().filter_map(|s| s["pid"].as_i64()).filter(|p| *p > 0).collect();
    assert_eq!(pids.len(), 2);

    // Only one session per runtime folder.
    assert_eq!(b.run(&["--start"]).status.code(), Some(1));

    // The polite ones end first, the window manager last, the stubborn one by force.
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
    assert!(pids.iter().all(|p| !alive(*p)), "children are left over");
    // The stubborn one is killed after the timeout; the window manager is still asked politely,
    // after everything else is gone.
    assert_eq!((b.count("end-nfua-desktop"), b.count("end-nfua-wm")), (1, 1));
    let out = b.out();
    let pos = |l: &str| out.iter().position(|x| x == l).unwrap();
    assert!(pos("end-nfua-desktop") < pos("end-nfua-wm"));
    assert!(!b.root.join("run/nfua-sessiond.sock").exists());
    assert!(!b.root.join("run/nfua-sessiond.power").exists());
}

#[test]
fn window_manager_ends_last_and_power_off_is_only_noted() {
    let b = Box_::new("power");
    let stay = "trap 'echo end-$N >> \"$OUT\"; exit 0' TERM; echo $N >> \"$OUT\"; while :; do /bin/sleep 0.05; done";
    b.script("nfua-wm", &format!("N=wm\n{stay}"));
    b.script("nfua-cad", &format!("N=cad\n{stay}"));
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 100}));
    let mut d = b.daemon(&["--start"]);
    wait_for("the services", || (b.count("cad") == 1).then_some(()));
    b.ok(&["--poweroff"]);
    assert_eq!(d.exit_code(), 0);
    assert_eq!(b.out()[2..], ["end-cad", "end-wm"]);
    let note = fs::read_to_string(b.root.join("run/nfua-sessiond.power")).unwrap();
    assert_eq!(note, "poweroff\n");
}

#[test]
fn the_session_ends_with_its_display() {
    let mut b = Box_::new("gone");
    b.script("nfua-wm", "echo wm $$ >> \"$OUT\"\nwhile :; do /bin/sleep 0.05; done");
    let mut d = b.daemon(&["--start"]);
    let pid: i64 = wait_for("the window manager", || b.out().first()?.strip_prefix("wm ")?.parse().ok());
    // SAFETY: our own Xvfb, by pid.
    unsafe { libc::kill(b.xvfb.pid(), libc::SIGTERM) };
    b.xvfb.exit_code();
    assert_eq!(d.exit_code(), 0);
    assert!(!alive(pid));
}

#[test]
fn hotkeys_run_with_every_lock_state_and_respect_the_session_lock() {
    let b = Box_::new("keys");
    for name in ["app", "nfua-cad", "imported"] {
        b.script(name, &format!("echo {name} $* >> \"$OUT\""));
    }
    // No hotkeys.json yet: the old shortcut file is imported once.
    let legacy = b.root.join("home/.config/xfce4/xfconf/xfce-perchannel-xml");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(
        legacy.join("xfce4-keyboard-shortcuts.xml"),
        r#"<channel name="xfce4-keyboard-shortcuts"><property name="commands"><property name="custom">
        <property name="&lt;Alt&gt;F9" type="string" value="imported one"/>
        <property name="override" type="bool" value="true"/></property></property></channel>"#,
    )
    .unwrap();
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 0}));
    let mut d = b.daemon(&["--start"]);
    wait_for("the import", || (b.status()["hotkeys"]["grabbed"] == json!(1)).then_some(()));
    b.press(&[ALT, 0xffc6]);
    wait_for("the imported hotkey", || (b.count("imported one") == 1).then_some(()));

    // A new hotkeys.json is live at once.
    let hot = |accel: &str, command: &str| json!({"accel": accel, "command": command, "enabled": true, "comment": ""});
    b.config(
        "nfua/session/hotkeys.json",
        &json!([
            hot("<Super>s", "app super"),
            // Nothing in this file changes what Ctrl+Alt+Del does.
            hot("<Primary><Alt>Delete", "app hijacked"),
            hot("F12", "app 'f 12'"),
            hot("<Shift>F12", "app shift"),
            hot("<Super>s", "app duplicate"),
            hot("<Super>Nothing", "app bad"),
            {"accel": "F11", "command": "app off", "enabled": false}
        ]),
    );
    let st = wait_for("the new hotkeys", || {
        let st = b.status();
        (st["hotkeys"]["total"] == json!(6)).then_some(st)
    });
    assert_eq!(st["hotkeys"]["grabbed"], json!(4), "{}", st["hotkeys"]);
    b.press(&[SUPER, 0x73]);
    wait_for("Super+s", || (b.count("app super") == 1).then_some(()));
    b.press(&[0xffc9]);
    wait_for("F12", || (b.count("app f 12") == 1).then_some(()));
    b.press(&[SHIFT, 0xffc9]);
    wait_for("Shift+F12", || (b.count("app shift") == 1).then_some(()));
    for (i, lock) in [NUM_LOCK, CAPS_LOCK].into_iter().enumerate() {
        b.press(&[lock]);
        b.press(&[SUPER, 0x73]);
        wait_for("Super+s with a lock key", || (b.count("app super") == i + 2).then_some(()));
    }
    b.press(&[NUM_LOCK]);
    b.press(&[CAPS_LOCK]);
    b.press(&[0xffc8]);

    // Holding a key does not start the program again and again.
    b.key(0xffc9, true);
    std::thread::sleep(Duration::from_millis(1200));
    b.key(0xffc9, false);
    wait_for("held F12", || (b.count("app f 12") == 2).then_some(()));

    // A live lock marker stops everything but the security page.
    let locks = b.root.join("run/nfua/lockscreen");
    fs::create_dir_all(&locks).unwrap();
    let marker = locks.join(format!("locked-{}", std::process::id()));
    fs::write(&marker, "").unwrap();
    b.press(&[SUPER, 0x73]);
    b.press(&[CTRL, ALT, DELETE]);
    wait_for("the security page", || (b.count("nfua-cad --show") == 1).then_some(()));
    assert_eq!(b.count("app super"), 3);
    fs::remove_file(&marker).unwrap();
    b.press(&[SUPER, 0x73]);
    wait_for("unlocked again", || (b.count("app super") == 4).then_some(()));

    // A broken file keeps the working hotkeys.
    fs::write(b.root.join("home/.config/nfua/session/hotkeys.json"), "[{").unwrap();
    assert_eq!(b.run(&["--reload-hotkeys"]).status.code(), Some(1));
    b.press(&[SUPER, 0x73]);
    wait_for("still working", || (b.count("app super") == 5).then_some(()));

    // Switched off, the keys are free for other programs.
    b.ok(&["--set", "hotkeys", "off"]);
    wait_for("no hotkeys", || (b.status()["hotkeys"]["total"] == json!(0)).then_some(()));
    let grab = || {
        b.conn
            .grab_key(false, b.xroot(), 0u16.into(), b.keycode(0xffc9), 1u8.into(), 1u8.into())
            .unwrap()
            .check()
    };
    grab().expect("F12 is free again");
    b.config("nfua/session/hotkeys.json", &json!([hot("F12", "app x"), hot("F10", "app ten")]));
    b.ok(&["--set", "hotkeys", "on"]);
    let st = wait_for("a conflict", || {
        let st = b.status();
        (st["hotkeys"]["total"] == json!(2)).then_some(st)
    });
    assert_eq!(st["hotkeys"]["grabbed"], json!(1));
    assert_eq!(st["hotkeys"]["failed"][0]["accel"], json!("F12"));
    b.press(&[0xffc7]);
    wait_for("F10", || (b.count("app ten") == 1).then_some(()));
    let out = b.out();
    assert!(!out.iter().any(|l| l.contains("hijacked") || l.contains("duplicate") || l.contains("bad") || l.contains("off")));
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

/// A hotkey file cut off by a power cut (plus garbage) must never start a session with zero keys:
/// it is kept as hotkeys.json.bad and every default key works at once.
#[test]
fn a_truncated_hotkey_file_at_sign_in_brings_back_every_default_key() {
    let b = Box_::new("trunc");
    b.script("nfua-run", "echo nfua-run $* >> \"$OUT\"");
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 0}));
    let file = b.root.join("home/.config/nfua/session/hotkeys.json");
    let good = serde_json::to_vec_pretty(&nfua_session_rs::hotkeys::default_hotkeys()).unwrap();
    let mut broken = good[..180].to_vec();
    broken.extend((0..64u8).map(|i| i.wrapping_mul(37) | 0x80));
    fs::write(&file, &broken).unwrap();

    let mut d = b.daemon(&["--start"]);
    let n = nfua_session_rs::hotkeys::default_hotkeys().len();
    let st = wait_for("the default hotkeys", || {
        let st = b.status();
        (st["hotkeys"]["total"] == json!(n)).then_some(st)
    });
    assert!(st["hotkeys"]["grabbed"].as_u64().unwrap() > 30, "{}", st["hotkeys"]);
    assert_eq!(fs::read(file.with_file_name("hotkeys.json.bad")).unwrap(), broken, "the broken file is kept");
    let restored: Vec<nfua_session_rs::hotkeys::Hotkey> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(restored.len(), n, "a working file is back in place");
    b.press(&[SUPER, 0x72]);
    wait_for("Win+R", || (b.count("nfua-run") == 1).then_some(()));
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

#[test]
fn raw_hotkeys_work_over_a_keyboard_grab_and_fire_once() {
    use x11rb::protocol::xproto::{GrabMode, GrabStatus};
    const F8: u32 = 0xffc5;
    const F9: u32 = 0xffc6;
    const ESCAPE: u32 = 0xff1b;
    let b = Box_::new("raw");
    for name in ["app", "nfua-cad"] {
        b.script(name, &format!("echo {name} $* >> \"$OUT\""));
    }
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 0}));
    b.config(
        "nfua/session/hotkeys.json",
        &json!([
            {"accel": "<Primary><Shift>Escape", "command": "app tasks"},
            {"accel": "F8", "command": "app plain"},
            {"accel": "F9", "command": "app asked", "raw": true},
        ]),
    );
    let mut d = b.daemon(&["--start"]);
    let st = wait_for("the hotkeys", || {
        let st = b.status();
        (st["hotkeys"]["grabbed"] == json!(3)).then_some(st)
    });
    assert_eq!(st["hotkeys"]["raw"], json!(true));
    // The modifiers are read when the press is handled, so the keys stay down until then.
    let hold = |syms: &[u32], line: &str, n: usize| {
        syms.iter().for_each(|&s| b.key(s, true));
        wait_for(line, || (b.count(line) == n).then_some(()));
        syms.iter().rev().for_each(|&s| b.key(s, false));
    };
    let settle = || std::thread::sleep(Duration::from_millis(250));

    // Desktop: the ordinary and the raw event of one press are one press.
    for n in 1..=3 {
        hold(&[CTRL, SHIFT, ESCAPE], "app tasks", n);
        hold(&[F9], "app asked", n);
    }
    settle();
    assert_eq!((b.count("app tasks"), b.count("app asked")), (3, 3));

    // Another program holds the whole keyboard, as games do.
    let g = b.conn.grab_keyboard(false, b.xroot(), 0u32, GrabMode::ASYNC, GrabMode::ASYNC);
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    hold(&[CTRL, SHIFT, ESCAPE], "app tasks", 4);
    hold(&[F9], "app asked", 4);
    b.press(&[F8]);
    b.press(&[ESCAPE]);
    // Held down it still counts once.
    b.key(F9, true);
    std::thread::sleep(Duration::from_millis(1200));
    b.key(F9, false);
    settle();
    assert_eq!((b.count("app tasks"), b.count("app asked"), b.count("app plain")), (4, 5, 0));

    // Nothing gets past the lock screen, which holds the keyboard too.
    let locks = b.root.join("run/nfua/lockscreen");
    fs::create_dir_all(&locks).unwrap();
    let marker = locks.join(format!("locked-{}", std::process::id()));
    fs::write(&marker, "").unwrap();
    for keys in [&[CTRL, SHIFT, ESCAPE][..], &[F9]] {
        keys.iter().for_each(|&s| b.key(s, true));
        settle();
        keys.iter().rev().for_each(|&s| b.key(s, false));
    }
    assert_eq!((b.count("app tasks"), b.count("app asked")), (4, 5));
    fs::remove_file(&marker).unwrap();

    // A frozen keyboard hands the ordinary event over late: still one press.
    b.conn.ungrab_keyboard(0u32).unwrap().check().unwrap();
    let g = b.conn.grab_keyboard(false, b.xroot(), 0u32, GrabMode::ASYNC, GrabMode::SYNC);
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    b.key(F9, true);
    settle();
    b.conn.ungrab_keyboard(0u32).unwrap().check().unwrap();
    b.key(F9, false);
    settle();
    assert_eq!(b.count("app asked"), 6);

    // Without such a hotkey nothing is watched.
    b.config("nfua/session/hotkeys.json", &json!([{"accel": "F8", "command": "app plain"}]));
    wait_for("no raw keys", || (b.status()["hotkeys"]["raw"] == json!(false)).then_some(()));
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

/// An open popup (combobox dropdown, context menu) holds an active keyboard grab, so no passive
/// grab fires. The screen snip key must still work then, on the first press, and only once.
#[test]
fn snip_hotkey_fires_on_first_press_while_a_popup_holds_the_keyboard() {
    use x11rb::protocol::xproto::{GrabMode, GrabStatus};
    const S: u32 = 0x0073;
    let b = Box_::new("snip-popup");
    b.script("snipper", "echo snipper $* >> \"$OUT\"");
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 0}));
    // As imported from an older desktop: no "raw" field.
    b.config("nfua/session/hotkeys.json", &json!([{"accel": "<Super><Shift>s", "command": "snipper"}]));
    let mut d = b.daemon(&["--start"]);
    let st = wait_for("the hotkey", || {
        let st = b.status();
        (st["hotkeys"]["grabbed"] == json!(1)).then_some(st)
    });
    assert_eq!(st["hotkeys"]["raw"], json!(true), "the snip key is watched raw by default");
    let hold = |n: usize| {
        [SUPER, SHIFT, S].iter().for_each(|&k| b.key(k, true));
        wait_for("snipper", || (b.count("snipper") == n).then_some(()));
        [S, SHIFT, SUPER].iter().for_each(|&k| b.key(k, false));
    };
    let settle = || std::thread::sleep(Duration::from_millis(250));

    // Plain desktop: one press, one snip.
    hold(1);
    settle();
    assert_eq!(b.count("snipper"), 1);

    // A popup grabs the keyboard: the very first press still starts exactly one snip.
    let g = b.conn.grab_keyboard(false, b.xroot(), 0u32, GrabMode::ASYNC, GrabMode::ASYNC);
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    hold(2);
    settle();
    assert_eq!(b.count("snipper"), 2, "first press under the popup grab, counted once");
    b.conn.ungrab_keyboard(0u32).unwrap().check().unwrap();
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

#[test]
fn key_repeat_follows_the_settings_and_zero_leaves_it_alone() {
    use x11rb::protocol::xkb;
    let b = Box_::new("repeat");
    b.config(
        "nfua/session/config.json",
        &json!({"autostart": false, "key_repeat_delay": 0, "key_repeat_rate": 0}),
    );
    let (probe, _) = x11rb::connect(Some(&b.display)).unwrap();
    xkb::use_extension(&probe, 1, 0).unwrap().reply().unwrap();
    let now = || {
        let c = xkb::get_controls(&probe, 0x100).unwrap().reply().unwrap();
        (c.repeat_delay, c.repeat_interval)
    };
    let before = now();
    let _d = b.daemon(&["--start"]);
    wait_for("the daemon", || b.run(&["--status"]).status.success().then_some(()));
    assert_eq!(now(), before, "zero leaves it untouched");
    b.ok(&["--set", "key_repeat_delay", "250"]);
    wait_for("the delay", || (now() == (250, before.1)).then_some(()));
    b.ok(&["--set", "key_repeat_rate", "40"]);
    wait_for("the rate", || (now() == (250, 25)).then_some(()));
    b.ok(&["--set", "key_repeat_delay", "0"]);
    assert_eq!(now(), (250, 25));
}

#[test]
fn idle_daemon_sleeps() {
    let b = Box_::new("idle");
    b.script("nfua-wm", "while :; do /bin/sleep 5; done");
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 0, "autostart_delay_ms": 0}));
    let d = b.daemon(&["--start"]);
    wait_for("start", || (b.status()["session"]["phase"] == json!("up")).then_some(()));
    // A replaced settings folder must not leave the watcher spinning.
    let shell = b.root.join("home/.config/nfua/shell");
    fs::rename(&shell, b.root.join("old")).unwrap();
    wait_for("the new folder", || shell.is_dir().then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    let switches = || -> u64 {
        let t = fs::read_to_string(format!("/proc/{}/status", d.pid())).unwrap();
        let line = t.lines().find(|l| l.starts_with("voluntary_ctxt_switches")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    let before = switches();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(switches() - before, 0, "wakeups while idle");
}

#[test]
fn command_line_without_a_daemon() {
    let b = Box_::new("cli");
    assert_eq!(b.status()["running"], json!(false));
    assert_eq!(b.run(&["--logout"]).status.code(), Some(1));
    assert_eq!(b.run(&["--nonsense"]).status.code(), Some(2));
    assert!(b.ok(&["--keys"]).contains("cursor_theme"));
    b.ok(&["--set", "cursor_size", "48"]);
    assert_eq!(b.ok(&["--get", "cursor_size"]), "48");
    let xml = b.root.join("old.xml");
    fs::write(&xml, r#"<channel><property name="commands"><property name="custom"><property name="F5" type="string" value="x"/></property></property></channel>"#).unwrap();
    let report: Value = serde_json::from_str(&b.ok(&["--import-shortcuts", xml.to_str().unwrap()])).unwrap();
    assert_eq!(report["imported"], json!(1));
    // An automation session may neither take a public display nor end the session.
    for args in [&["--start"][..], &["--xsettings-only", "--replace"]] {
        let o = b.command(args).env("NFUA_AUTOMATION", "1").env("DISPLAY", ":98").output().unwrap();
        assert_eq!(o.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&o.stderr).contains("refused"));
    }
    let o = b.command(&["--poweroff"]).env("NFUA_AUTOMATION", "1").env_remove("NFUA_HARNESS").output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("refused"));
}

/// Nothing but the daemon itself: no shell, no autostart.
fn bare(b: &Box_, more: Value) -> Value {
    b.script("wm", "exec sleep 1000");
    b.script("sleep", "exec /usr/bin/sleep \"$@\"");
    let mut v = json!({"window_manager": b.root.join("bin/wm"), "autostart": false, "hotkeys": false,
                       "import_legacy_hotkeys": false, "wm_wait_ms": 0});
    for (k, x) in more.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

#[test]
fn input_settings_are_set_at_sign_in_and_on_change() {
    use x11rb::protocol::xinput::{self, ConnectionExt as _};
    use x11rb::protocol::xkb::{self, BoolCtrl};
    let b = Box_::new("input");
    b.script("xfconf-query", "echo xfconf >> \"$OUT\"");
    b.conn.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
    xkb::use_extension(&b.conn, 1, 0).unwrap().reply().unwrap();

    // Give two devices of the private server what the libinput driver would.
    let devs = b.conn.xinput_xi_query_device(0u16).unwrap().reply().unwrap().infos;
    let slaves: Vec<u16> =
        devs.iter().filter(|d| d.type_ == xinput::DeviceType::SLAVE_POINTER).map(|d| d.deviceid).collect();
    assert!(slaves.len() >= 2, "Xvfb has a mouse and an XTEST pointer");
    let (mouse, pad) = (slaves[0], slaves[1]);
    let float = b.atom("FLOAT");
    let (left, speed, tap) = (
        b.atom("libinput Left Handed Enabled"),
        b.atom("libinput Accel Speed"),
        b.atom("libinput Tapping Enabled"),
    );
    let nat = b.atom("libinput Natural Scrolling Enabled");
    let dwt = b.atom("libinput Disable While Typing Enabled");
    let enabled = b.atom("Device Enabled");
    let put = |dev, prop, kind: u32, v: xinput::XIChangePropertyAux| {
        b.conn.xinput_xi_change_property(dev, PropMode::REPLACE, prop, kind, 1, &v).unwrap().check().unwrap();
    };
    let int = u32::from(AtomEnum::INTEGER);
    let byte = |v: u8| xinput::XIChangePropertyAux::Data8(vec![v]);
    put(mouse, left, int, byte(0));
    put(mouse, speed, float, xinput::XIChangePropertyAux::Data32(vec![0f32.to_bits()]));
    put(mouse, nat, int, byte(0));
    put(pad, tap, int, byte(1));
    put(pad, nat, int, byte(0));
    put(pad, dwt, int, byte(1));
    let get = |dev, prop| {
        let r = b.conn.xinput_xi_get_property(dev, false, prop, 0u32, 0, 1).unwrap().reply().unwrap();
        match r.items {
            xinput::XIGetPropertyItems::Data8(v) => u32::from(v[0]),
            xinput::XIGetPropertyItems::Data32(v) => v[0],
            _ => panic!("no such property"),
        }
    };
    let controls = || {
        let all = xkb::get_controls(&b.conn, 0x100u16).unwrap().reply().unwrap().enabled_controls;
        [BoolCtrl::STICKY_KEYS, BoolCtrl::SLOW_KEYS, BoolCtrl::BOUNCE_KEYS, BoolCtrl::MOUSE_KEYS].map(|c| all.contains(c))
    };
    assert_eq!((controls(), get(pad, enabled)), ([false; 4], 1));

    let want = json!({
        "mouse_left_handed": "on",
        "pointer_speed": 11,
        "touchpad_enabled": "off",
        "touchpad_tap_to_click": "off",
        "touchpad_natural_scroll": "on",
        "touchpad_disable_while_typing": "off",
        "a11y_sticky_keys": "on",
        "a11y_mouse_keys": "on"
    });
    b.config("nfua/session/config.json", &bare(&b, want));
    let mut d = b.daemon(&["--start"]);
    wait_for("the settings", || {
        (get(mouse, left) == 1
            && f32::from_bits(get(mouse, speed)) == 1.0
            && get(pad, enabled) == 0
            && get(pad, tap) == 0
            && get(pad, nat) == 1
            && get(pad, dwt) == 0)
            .then_some(())
    });
    wait_for("the keyboard switches", || (controls() == [true, false, false, true]).then_some(()));
    assert_eq!(get(mouse, enabled), 1, "only touchpads are switched off");
    assert_eq!(get(mouse, nat), 0, "touchpad_natural_scroll must never change mice");

    // Changed while it runs, as the Settings page does it.
    b.config("nfua/session/config.json", &bare(&b, json!({"mouse_left_handed": "off", "a11y_sticky_keys": "off", "touchpad_enabled": "on"})));
    wait_for("the change", || (get(mouse, left) == 0 && get(pad, enabled) == 1).then_some(()));
    wait_for("sticky keys off", || (!controls()[0]).then_some(()));
    assert_eq!(f32::from_bits(get(mouse, speed)), 1.0, "no longer set: left as it is");
    assert_eq!(b.count("xfconf"), 0);
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

#[test]
fn locked_default_apps_survive_an_installer() {
    let b = Box_::new("mime");
    let apps = b.root.join("home/.local/share/applications");
    fs::create_dir_all(&apps).unwrap();
    for id in ["browser.desktop", "viewer.desktop"] {
        fs::write(apps.join(id), "[Desktop Entry]\n").unwrap();
    }
    b.script("notify-send", "echo \"$3\" >> \"$OUT\"");
    b.config("nfua/session/config.json", &bare(&b, json!({})));
    let list = b.root.join("home/.config/mimeapps.list");
    let lock = |on: bool, html: &str| {
        b.config(
            "nfua/settings/default-apps-lock.json",
            &json!({"enabled": on, "associations": {"text/html": html, "image/png": "viewer.desktop"}}),
        );
    };
    let hijacked = "[Default Applications]\ntext/html=evil.desktop\nimage/png=viewer.desktop\nx/new=new.desktop\n";
    let fixed = hijacked.replace("evil", "browser");
    let is = |want: &str| fs::read_to_string(&list).is_ok_and(|t| t == want).then_some(());

    // Overwritten while nobody was signed in.
    lock(true, "browser.desktop");
    fs::write(&list, hijacked).unwrap();
    let mut d = b.daemon(&["--start"]);
    wait_for("the check at sign-in", || is(&fixed));
    wait_for("the notification", || (b.count("Default apps restored") == 1).then_some(()));

    // And again while the session runs, the way update tools do it: a new file moved into place.
    let tmp = b.root.join("home/.config/.mimeapps.new");
    fs::write(&tmp, hijacked).unwrap();
    fs::rename(&tmp, &list).unwrap();
    wait_for("the second repair", || is(&fixed));

    // The user's own choice: the lock first, then the list.
    lock(true, "viewer.desktop");
    let own = hijacked.replace("evil", "viewer");
    fs::write(&list, &own).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fs::read_to_string(&list).unwrap(), own);

    // Unlocked: everything goes.
    lock(false, "viewer.desktop");
    fs::write(&list, hijacked).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fs::read_to_string(&list).unwrap(), hijacked);
    assert_eq!(b.count("Default apps restored"), 1, "told once per session");
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

#[test]
fn accessx_is_switched_off_at_sign_in_except_what_the_user_wants() {
    use x11rb::protocol::xkb::{self, AXOption, BoolCtrl, ConnectionExt as _, Control, VMod};
    use x11rb::protocol::xproto::ModMask;
    let b = Box_::new("accessx");
    let core = 0x100;
    assert!(b.conn.xkb_use_extension(1, 0).unwrap().reply().unwrap().supported);
    let enabled = || b.conn.xkb_get_controls(core).unwrap().reply().unwrap().enabled_controls;
    // Someone tapped Shift five times before the session started.
    let five = BoolCtrl::ACCESS_X_KEYS
        | BoolCtrl::STICKY_KEYS
        | BoolCtrl::SLOW_KEYS
        | BoolCtrl::BOUNCE_KEYS
        | BoolCtrl::ACCESS_X_TIMEOUT_MASK;
    let now = b.conn.xkb_get_controls(core).unwrap().reply().unwrap();
    let (mods, vmods, ax, none) = (ModMask::default(), VMod::default(), AXOption::default(), BoolCtrl::default());
    xkb::set_controls(
        &b.conn, core, mods, mods, mods, mods, vmods, vmods, vmods, vmods, now.mouse_keys_dflt_btn,
        now.groups_wrap, ax, five, five, Control::default(), 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, none, none, ax, ax,
        &now.per_key_repeat,
    )
    .unwrap()
    .check()
    .unwrap();
    assert!(enabled().contains(five));
    // The user wants bounce keys.
    b.config("nfua/session/config.json", &json!({"a11y_bounce_keys": "on", "wm_wait_ms": 0, "autostart": false}));
    let _d = b.daemon(&["--start"]);
    wait_for("AccessX off", || (!enabled().contains(BoolCtrl::STICKY_KEYS)).then_some(()));
    let e = enabled();
    for c in [BoolCtrl::ACCESS_X_KEYS, BoolCtrl::STICKY_KEYS, BoolCtrl::SLOW_KEYS, BoolCtrl::ACCESS_X_TIMEOUT_MASK] {
        assert!(!e.contains(c), "{c:?} still on");
    }
    assert!(e.contains(BoolCtrl::BOUNCE_KEYS), "the user's own choice stays");
}

#[test]
fn keyboard_layouts_are_migrated_set_and_switched_on_release() {
    use x11rb::protocol::xkb;
    const ESCAPE: u32 = 0xff1b;
    const F9: u32 = 0xffc6;
    let b = Box_::new("kbd");
    b.script("setxkbmap", "echo setxkbmap \"$@\" >> \"$OUT\"; exec /usr/bin/setxkbmap \"$@\"");
    b.script("app", "echo app $* >> \"$OUT\"");
    // The previous desktop's file: imported once into keyboard.json.
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="keyboard-layout" version="1.0">
  <property name="Default" type="empty">
    <property name="XkbDisable" type="bool" value="false"/>
    <property name="XkbLayout" type="string" value="us,ua"/>
    <property name="XkbVariant" type="string" value=","/>
    <property name="XkbOptions" type="empty">
      <property name="Group" type="string" value="grp:ctrl_shift_toggle"/>
      <property name="Compose" type="string" value="compose:menu"/>
    </property>
  </property>
</channel>
"#;
    let xml_path = b.root.join("home/.config/xfce4/xfconf/xfce-perchannel-xml/keyboard-layout.xml");
    fs::create_dir_all(xml_path.parent().unwrap()).unwrap();
    fs::write(&xml_path, xml).unwrap();
    b.config("nfua/session/config.json", &bare(&b, json!({"hotkeys": true})));
    b.config(
        "nfua/session/hotkeys.json",
        &json!([{"accel": "F9", "command": "app raw", "raw": true}, {"accel": "<Primary><Shift>Escape", "command": "app tasks"}]),
    );

    let (probe, _) = x11rb::connect(Some(&b.display)).unwrap();
    xkb::use_extension(&probe, 1, 0).unwrap().reply().unwrap();
    let group = || u8::from(xkb::get_state(&probe, 0x100).unwrap().reply().unwrap().group);
    let names = || {
        let atom = b.atom("_XKB_RULES_NAMES");
        let r = b.conn.get_property(false, b.xroot(), atom, AtomEnum::STRING, 0, 1024).unwrap().reply().unwrap();
        String::from_utf8_lossy(&r.value).replace('\0', "|")
    };

    let mut d = b.daemon(&["--start"]);
    let st = wait_for("the layouts", || {
        let st = b.status();
        (st["keyboard"]["release_switch"] == json!(true)).then_some(st)
    });
    assert_eq!(st["keyboard"]["layouts"], json!(["us", "ua"]));
    assert_eq!(st["keyboard"]["switch"], json!("ctrl_shift_release"));
    let saved: Value = serde_json::from_str(&fs::read_to_string(b.root.join("home/.config/nfua/session/keyboard.json")).unwrap()).unwrap();
    assert_eq!(saved["layouts"], json!(["us", "ua"]));
    assert_eq!(saved["options"], json!(["compose:menu"]));
    let n = names();
    assert!(n.contains("|us,ua|") && n.contains("compose:menu") && !n.contains("grp:"), "{n}");
    assert_eq!(group(), 0);

    let settle = || std::thread::sleep(Duration::from_millis(250));
    // Ctrl+Shift let go: the next layout, and back.
    b.press(&[CTRL, SHIFT]);
    wait_for("the second layout", || (group() == 1).then_some(()));
    b.press(&[SHIFT, CTRL]);
    wait_for("the first layout", || (group() == 0).then_some(()));

    // Shortcuts with Ctrl+Shift and a click never switch.
    b.press(&[CTRL, SHIFT, ESCAPE]);
    b.press(&[CTRL, SHIFT, 0x74]); // t
    b.key(CTRL, true);
    b.key(SHIFT, true);
    b.conn.xtest_fake_input(4, 1, 0, b.xroot(), 0, 0, 0).unwrap().check().unwrap();
    b.conn.xtest_fake_input(5, 1, 0, b.xroot(), 0, 0, 0).unwrap().check().unwrap();
    b.key(SHIFT, false);
    b.key(CTRL, false);
    settle();
    assert_eq!(group(), 0, "no switch for shortcuts or clicks");
    assert_eq!(b.count("app tasks"), 1, "the daemon's own Ctrl+Shift+Esc hotkey still runs");
    // Let go of Ctrl and Shift while the hotkey's grab is active: still no switch, and the next
    // Ctrl+Shift works.
    b.key(CTRL, true);
    b.key(SHIFT, true);
    b.key(ESCAPE, true);
    wait_for("the hotkey", || (b.count("app tasks") == 2).then_some(()));
    b.key(SHIFT, false);
    b.key(CTRL, false);
    b.key(ESCAPE, false);
    settle();
    assert_eq!(group(), 0);
    b.press(&[CTRL, SHIFT]);
    wait_for("switching after the hotkey", || (group() == 1).then_some(()));
    b.press(&[CTRL, SHIFT]);
    wait_for("back again", || (group() == 0).then_some(()));

    // Raw hotkeys keep working beside the switcher.
    b.press(&[F9]);
    wait_for("the raw hotkey", || (b.count("app raw") == 1).then_some(()));
    b.press(&[CTRL, SHIFT]);
    wait_for("switching after all that", || (group() == 1).then_some(()));
    b.press(&[CTRL, SHIFT]);
    wait_for("back", || (group() == 0).then_some(()));

    // An XKB switch key: set by setxkbmap, the release switch steps aside.
    b.config(
        "nfua/session/keyboard.json",
        &json!({"layouts": ["us", "de"], "variants": ["", ""], "switch": "grp:win_space_toggle", "options": ["compose:menu"], "model": ""}),
    );
    wait_for("the XKB switch key", || (b.status()["keyboard"]["release_switch"] == json!(false)).then_some(()));
    let n = names();
    assert!(n.contains("|us,de|") && n.contains("compose:menu,grp:win_space_toggle"), "{n}");
    b.press(&[CTRL, SHIFT]);
    settle();
    assert_eq!(group(), 0, "Ctrl+Shift does nothing now");

    // Back to the release switch through the command line.
    b.config("nfua/session/keyboard.json", &json!({"layouts": ["us", "ua"], "switch": "alt_shift_release"}));
    let reply = b.ok(&["--reload-keyboard"]);
    assert!(reply.contains("alt_shift_release"), "{reply}");
    let n = names();
    assert!(n.contains("|us,ua|") && !n.contains("grp:") && n.contains("compose:menu"), "options kept: {n}");
    b.press(&[CTRL, SHIFT]);
    settle();
    assert_eq!(group(), 0);
    b.press(&[ALT, SHIFT]);
    wait_for("Alt+Shift", || (group() == 1).then_some(()));
    assert!(b.count("setxkbmap -layout us,ua -variant , -option  -option compose:menu") >= 1, "{:?}", b.out());

    // Preserve active layout group and NumLock across --reload-keyboard (setxkbmap).
    let numlock_on = || {
        let st = xkb::get_state(&probe, 0x100).unwrap().reply().unwrap();
        (u16::from(st.locked_mods) & 0x10) != 0
    };
    b.ok(&["--set", "numlock", "on"]);
    wait_for("numlock on", || numlock_on().then_some(()));
    b.ok(&["--reload-keyboard"]);
    assert_eq!(group(), 1, "active layout group must survive setxkbmap reload");
    assert!(numlock_on(), "numlock state must survive setxkbmap reload");
    b.ok(&["--set", "numlock", "off"]);
    wait_for("numlock off", || (!numlock_on()).then_some(()));

    // The old file is not read again.
    fs::remove_file(b.root.join("home/.config/nfua/session/keyboard.json")).unwrap();
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

/// Another program holds one lock-state variant of a raw hotkey: the other variants stay ours,
/// the raw path keeps working over a game's keyboard grab, and the held variant is taken over
/// by itself once the other program lets it go.
#[test]
fn a_partial_grab_conflict_keeps_raw_keys_and_is_retried() {
    use x11rb::protocol::xproto::{GrabMode, GrabStatus};
    const F9: u32 = 0xffc6;
    let b = Box_::new("partial");
    b.script("app", "echo app $* >> \"$OUT\"");
    b.config("nfua/session/config.json", &json!({"wm_wait_ms": 0}));
    b.config("nfua/session/hotkeys.json", &json!([{"accel": "F9", "command": "app nine", "raw": true}]));
    // Another client takes plain F9 (no lock keys) before the session starts.
    let (other, _) = x11rb::connect(Some(&b.display)).unwrap();
    other
        .grab_key(false, b.xroot(), 0u16.into(), b.keycode(F9), GrabMode::ASYNC, GrabMode::ASYNC)
        .unwrap()
        .check()
        .unwrap();
    let mut d = b.daemon(&["--start"]);
    let st = wait_for("the partial conflict", || {
        let st = b.status();
        (st["hotkeys"]["total"] == json!(1)).then_some(st)
    });
    assert_eq!(st["hotkeys"]["grabbed"], json!(0), "{}", st["hotkeys"]);
    assert_eq!(st["hotkeys"]["failed"][0]["partial"], json!(true), "{}", st["hotkeys"]);
    assert_eq!(st["hotkeys"]["retrying"], json!(true));
    assert_eq!(st["hotkeys"]["raw"], json!(true), "raw keys stay on");

    // A game holds the whole keyboard: the raw path still fires, once per press.
    let g = b.conn.grab_keyboard(false, b.xroot(), 0u32, GrabMode::ASYNC, GrabMode::ASYNC);
    assert_eq!(g.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    b.press(&[F9]);
    wait_for("F9 over the game", || (b.count("app nine") == 1).then_some(()));
    b.conn.ungrab_keyboard(0u32).unwrap().check().unwrap();

    // The other program lets go: the timed retry takes the key over.
    other.ungrab_key(b.keycode(F9), b.xroot(), 0u16.into()).unwrap().check().unwrap();
    drop(other);
    wait_for("the retry", || (b.status()["hotkeys"]["grabbed"] == json!(1)).then_some(()));
    assert_eq!(b.status()["hotkeys"]["retrying"], json!(false), "no timer once every grab is ours");
    b.press(&[F9]);
    wait_for("F9 grabbed", || (b.count("app nine") == 2).then_some(()));
    b.ok(&["--logout"]);
    assert_eq!(d.exit_code(), 0);
}

/// A changed keyboard.json runs setxkbmap beside the loop and loads the key remaps of the
/// keyboard settings app again afterwards (setxkbmap drops them).
#[test]
fn new_layouts_bring_the_key_remaps_back() {
    let b = Box_::new("remaps");
    b.script("setxkbmap", "echo setxkbmap \"$@\" >> \"$OUT\"; exec /usr/bin/setxkbmap \"$@\"");
    b.script("nfua-keybinder", "echo keybinder \"$@\" >> \"$OUT\"");
    b.config("nfua/session/config.json", &bare(&b, json!({})));
    b.config("nfua/keybinder/remaps.json", &json!({"remaps": {"CAPS": "Menu"}}));
    let _d = b.daemon(&["--start"]);
    wait_for("the daemon", || b.run(&["--status"]).status.success().then_some(()));
    b.config("nfua/session/keyboard.json", &json!({"layouts": ["us", "ua"], "switch": "ctrl_shift_release"}));
    wait_for("the remaps", || (b.count("keybinder --apply-remaps") == 1).then_some(()));
    let out = b.out();
    let set = out.iter().position(|l| l.starts_with("setxkbmap")).expect("setxkbmap ran");
    let remap = out.iter().position(|l| l == "keybinder --apply-remaps").unwrap();
    assert!(set < remap, "remaps after the layouts: {out:?}");
    wait_for("the layouts applied", || (b.status()["keyboard"]["applied"] == json!(true)).then_some(()));

    // Without remaps nothing extra runs.
    b.config("nfua/keybinder/remaps.json", &json!({"remaps": {}}));
    b.config("nfua/session/keyboard.json", &json!({"layouts": ["us"], "switch": "ctrl_shift_release"}));
    wait_for("setxkbmap again", || (b.out().iter().filter(|l| l.starts_with("setxkbmap")).count() == 2).then_some(()));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(b.count("keybinder --apply-remaps"), 1);
}
