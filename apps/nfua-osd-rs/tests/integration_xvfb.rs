//! End-to-end integration tests for `nfua-osd-rs` on private hidden Xvfb (:120+)
//! and private `dbus-run-session` covering all Phase 0 + Pilot #1 parity features.

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
static DISPLAY_ALLOC_LOCK: Mutex<()> = Mutex::new(());

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_nfua-osd-rs")
}

fn write_exec_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_tiny_png(path: &Path, w: u32, h: u32, rgba: [u8; 4]) {
    let file = fs::File::create(path).unwrap();
    let mut encoder = png::Encoder::new(file, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        data.extend_from_slice(&rgba);
    }
    writer.write_image_data(&data).unwrap();
}

fn count_child_processes(parent_pid: u32) -> usize {
    let mut count = 0;
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if !s.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) else {
            continue;
        };
        let mut parts = after.split_whitespace();
        let Some(state) = parts.next() else { continue };
        let Some(ppid) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        if ppid == parent_pid && state != "Z" && state != "X" {
            count += 1;
        }
    }
    count
}

struct HiddenXvfb {
    display: String,
    child: Child,
    root_dir: PathBuf,
    home_dir: PathBuf,
    config_dir: PathBuf,
    runtime_dir: PathBuf,
    stub_dir: PathBuf,
    daemon: Option<Child>,
    extra_env: Vec<(String, String)>,
}

impl HiddenXvfb {
    fn start() -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root_dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-it-{}-{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&root_dir);
        let home_dir = root_dir.join("home");
        let config_dir = root_dir.join("config");
        let runtime_dir = root_dir.join("runtime");
        let stub_dir = root_dir.join("stubs");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(&stub_dir).unwrap();

        let _alloc_guard = DISPLAY_ALLOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut picked = None;
        for n in 120u32..=299 {
            let lock = format!("/tmp/.X{n}-lock");
            let sock = format!("/tmp/.X11-unix/X{n}");
            if Path::new(&lock).exists() || Path::new(&sock).exists() {
                continue;
            }
            let disp = format!(":{n}");
            let mut child = Command::new("prlimit")
                .args([
                    "--core=1:1",
                    "Xvfb",
                    &disp,
                    "-screen",
                    "0",
                    "3840x2160x24",
                    "-nolisten",
                    "tcp",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn Xvfb");

            let deadline = Instant::now() + Duration::from_secs(3);
            let mut ready = false;
            while Instant::now() < deadline {
                if Path::new(&sock).exists() {
                    ready = true;
                    break;
                }
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if ready {
                picked = Some((disp, child));
                break;
            }
            let _ = child.kill();
            let _ = child.wait();
        }

        let (display, child) = picked.expect("no free Xvfb display in :120..:299");
        Self {
            display,
            child,
            root_dir,
            home_dir,
            config_dir,
            runtime_dir,
            stub_dir,
            daemon: None,
            extra_env: Vec::new(),
        }
    }

    fn sock_path(&self) -> PathBuf {
        self.runtime_dir.join("osd-test.sock")
    }

    fn cfg_path(&self) -> PathBuf {
        self.config_dir.join("nfua").join("osd").join("config.json")
    }

    fn theme_path(&self) -> PathBuf {
        self.config_dir
            .join("nfua")
            .join("shell")
            .join("theme.json")
    }

    fn icons_path(&self) -> PathBuf {
        self.config_dir
            .join("nfua")
            .join("shell")
            .join("icons.json")
    }

    fn taskbar_geo_path(&self) -> PathBuf {
        self.runtime_dir
            .join("nfua")
            .join("taskbar")
            .join("geometry.json")
    }

    fn set_env(&mut self, k: impl Into<String>, v: impl Into<String>) {
        self.extra_env.push((k.into(), v.into()));
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new("prlimit");
        c.arg("--core=1:1").arg(bin_path());
        c.env_clear();
        let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        c.env("PATH", format!("{}:{base_path}", self.stub_dir.display()));
        c.env("DISPLAY", &self.display);
        c.env("HOME", &self.home_dir);
        c.env("XDG_CONFIG_HOME", &self.config_dir);
        c.env("XDG_DATA_HOME", self.root_dir.join("data"));
        c.env("XDG_RUNTIME_DIR", &self.runtime_dir);
        c.env("QT_NO_XDG_DESKTOP_PORTAL", "1");
        c.env("QT_SCALE_FACTOR", "2");
        c.env("GDK_SCALE", "2");
        c.env("NFUA_HARNESS", "1");
        c.env("NFUA_HIDDEN_DISPLAY", &self.display);
        c.env("NFUA_OSD_SERVER", self.sock_path());
        c.env("NFUA_OSD_CONFIG", self.cfg_path());
        c.env("NFUA_SHELL_THEME_FILE", self.theme_path());
        c.env("NFUA_ICONS_FILE", self.icons_path());
        c.env("NFUA_TASKBAR_GEOMETRY_FILE", self.taskbar_geo_path());
        for (k, v) in &self.extra_env {
            c.env(k, v);
        }
        c.stdin(Stdio::null());
        c
    }

    fn start_daemon(&mut self) -> u32 {
        let child = self
            .cmd()
            .arg("--daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn nfua-osd-rs --daemon");
        let pid = child.id();
        self.daemon = Some(child);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ipc::ask(&self.sock_path(), ipc::PING, Duration::from_millis(200))
                == AskResult::Reply("PONG".into())
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("nfua-osd-rs daemon did not answer PING in time");
    }

    fn status(&self) -> Value {
        let out = self.cmd().arg("--status").output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for HiddenXvfb {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = ipc::ask(&self.sock_path(), "QUIT", Duration::from_millis(500));
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if d.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = d.kill();
            let _ = d.wait();
        }
        // Send SIGTERM first so Xvfb cleans up its own /tmp/.X<N>-lock and socket
        let xpid = self.child.id() as libc::pid_t;
        if xpid > 1 {
            unsafe {
                libc::kill(xpid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root_dir);
    }
}

#[test]
fn test_xvfb_live_lifecycle_and_contract() {
    let mut env = HiddenXvfb::start();
    // Stub wpctl/pactl so the 40ms post-show re-read does not touch host PipeWire.
    let wpctl = env.stub_dir.join("wpctl");
    write_exec_script(&wpctl, "#!/bin/sh\necho 'Volume: 0.40'\n");
    let pactl = env.stub_dir.join("pactl");
    write_exec_script(&pactl, "#!/bin/sh\nsleep 30\n");
    env.set_env("NFUA_OSD_WPCTL", wpctl.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_PACTL", pactl.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_MEDIA_STUB", env.root_dir.join("no-media").to_string_lossy().into_owned());

    // 1. Offline CLI hooks
    let st = env.status();
    assert_eq!(st["running"], Value::Bool(false));
    assert_eq!(st["visible"], Value::Bool(false));
    assert_eq!(st["settings"]["step"], Value::from(2));
    assert_eq!(st["settings"]["position"], Value::from("top-left"));

    let out = env
        .cmd()
        .args(["--set", "step=4", "timeout=4000"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = env.cmd().args(["--get", "step"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "4");

    let out = env.cmd().args(["--keys", "--json"]).output().unwrap();
    assert!(out.status.success());
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema.as_object().unwrap().len(), 16);

    // 2. Start daemon & verify PING -> PONG
    env.start_daemon();
    assert_eq!(
        ipc::ask(&env.sock_path(), "PING", Duration::from_secs(1)),
        AskResult::Reply("PONG".into())
    );

    // 3. Show Volume 40 (Dark, 200% HiDPI -> 130x280 at 112,120)
    assert_eq!(
        ipc::ask(&env.sock_path(), "SHOW volume 40 0", Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["running"], Value::Bool(true));
    assert_eq!(st["visible"], Value::Bool(true));
    assert_eq!(st["kind"], Value::from("volume"));
    assert_eq!(st["level"], Value::from(40));
    assert_eq!(st["muted"], Value::Bool(false));
    assert_eq!(st["scale"], Value::from(2.0));
    assert_eq!(st["theme"], Value::from("dark"));
    assert_eq!(st["geometry"], serde_json::json!([112, 120, 130, 280]));

    // 4. Brightness 60
    assert_eq!(
        ipc::ask(&env.sock_path(), "SHOW brightness 60", Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["kind"], Value::from("brightness"));
    assert_eq!(st["level"], Value::from(60));

    // 5. Hide & Quit
    assert_eq!(
        ipc::ask(&env.sock_path(), "HIDE", Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(env.status()["visible"], Value::Bool(false));

    let out = env.cmd().arg("--quit").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("stopped"));
}

#[test]
fn test_live_inotify_theme_and_taskbar_geometry_while_visible() {
    let mut env = HiddenXvfb::start();
    let wpctl = env.stub_dir.join("wpctl");
    write_exec_script(&wpctl, "#!/bin/sh\necho 'Volume: 0.50'\n");
    let pactl = env.stub_dir.join("pactl");
    write_exec_script(&pactl, "#!/bin/sh\nsleep 30\n");
    env.set_env("NFUA_OSD_WPCTL", wpctl.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_PACTL", pactl.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_MEDIA_STUB", env.root_dir.join("no-media").to_string_lossy().into_owned());

    env.start_daemon();
    assert_eq!(
        ipc::ask(&env.sock_path(), "SHOW volume 50 0", Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    let st0 = env.status();
    assert_eq!(st0["theme"], Value::from("dark"));
    assert_eq!(st0["geometry"], serde_json::json!([112, 120, 130, 280]));
    assert_eq!(st0["taskbar_watch"], Value::Bool(true));

    // Mutate theme.json AND taskbar geometry.json atomically WHILE popup stays visible!
    fs::create_dir_all(env.theme_path().parent().unwrap()).unwrap();
    let tmp_t = env.theme_path().with_extension("tmp");
    fs::write(&tmp_t, r##"{"apps":"light","shell":"light","accent":"#e81123"}"##).unwrap();
    fs::rename(&tmp_t, env.theme_path()).unwrap();

    fs::create_dir_all(env.taskbar_geo_path().parent().unwrap()).unwrap();
    let tmp_g = env.taskbar_geo_path().with_extension("tmp");
    fs::write(
        &tmp_g,
        serde_json::json!({
            "version": 1,
            "pid": std::process::id(),
            "edge": "top",
            "workarea": [0, 80, 3840, 2080]
        })
        .to_string(),
    )
    .unwrap();
    fs::rename(&tmp_g, env.taskbar_geo_path()).unwrap();

    // Poll STATUS until inotify updates geometry & theme live without a new SHOW.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut updated = false;
    while Instant::now() < deadline {
        let st = env.status();
        if st["theme"] == Value::from("light")
            && st["taskbar_edge"] == Value::from("top")
            && st["geometry"] == serde_json::json!([112, 200, 130, 280])
        {
            updated = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(updated, "inotify did not live-update theme & taskbar geometry while visible");
}

#[test]
fn test_live_pactl_subscribe_watch_and_zero_subprocesses_on_hide() {
    let mut env = HiddenXvfb::start();
    let vol_file = env.root_dir.join("vol_state");
    fs::write(&vol_file, "Volume: 0.40\n").unwrap();

    let wpctl = env.stub_dir.join("wpctl");
    write_exec_script(&wpctl, &format!("#!/bin/sh\ncat '{}'\n", vol_file.display()));

    let trigger_file = env.root_dir.join("trigger_sink");
    let pactl = env.stub_dir.join("pactl");
    write_exec_script(
        &pactl,
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"subscribe\" ]; then\n\
               while [ ! -f '{}' ]; do sleep 0.02; done\n\
               echo \"Event 'change' on sink #0\"\n\
               sleep 30\n\
             fi\n",
            trigger_file.display()
        ),
    );

    env.set_env("NFUA_OSD_WPCTL", wpctl.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_PACTL", pactl.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_MEDIA_STUB", env.root_dir.join("no-media").to_string_lossy().into_owned());

    let daemon_pid = env.start_daemon();
    assert_eq!(env.status()["watching_volume"], Value::Bool(false));
    assert_eq!(count_child_processes(daemon_pid), 0);

    // Show volume 40 -> pactl subscribe should spawn ONLY while visible.
    assert_eq!(
        ipc::ask(&env.sock_path(), "SHOW volume 40 0", Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(env.status()["watching_volume"], Value::Bool(true));

    // Simulate external volume change + pactl sink event.
    fs::write(&vol_file, "Volume: 0.72\n").unwrap();
    fs::write(&trigger_file, "1").unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_72 = false;
    while Instant::now() < deadline {
        if env.status()["level"] == Value::from(72) {
            saw_72 = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_72, "live pactl subscribe did not update volume to 72");

    // Hide -> pactl subscribe MUST be cleanly reaped (0 child processes).
    assert_eq!(
        ipc::ask(&env.sock_path(), "HIDE", Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    assert_eq!(env.status()["watching_volume"], Value::Bool(false));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(count_child_processes(daemon_pid), 0);
}

#[test]
fn test_custom_icon_slot_png_resolution_and_fallback() {
    let mut env = HiddenXvfb::start();
    let custom_png = env.root_dir.join("airplane_custom.png");
    write_tiny_png(&custom_png, 32, 32, [0, 200, 255, 255]);

    fs::create_dir_all(env.icons_path().parent().unwrap()).unwrap();
    fs::write(
        env.icons_path(),
        serde_json::json!({
            "format": 1,
            "slots": {
                "osd.airplane-on": {
                    "source": custom_png.to_string_lossy(),
                    "tint": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    env.start_daemon();

    // Assigned slot -> picture
    assert_eq!(
        ipc::ask(
            &env.sock_path(),
            r#"TEXT {"title":"Airplane mode on","sub":"","icon":"slot:osd.airplane-on","ms":3000}"#,
            Duration::from_secs(1)
        ),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["text"]["slot_drawn"], Value::from("picture"));

    // Unassigned slot -> built-in crisp vector glyph fallback
    assert_eq!(
        ipc::ask(
            &env.sock_path(),
            r#"TEXT {"title":"Touchpad on","sub":"","icon":"slot:osd.touchpad-on","ms":3000}"#,
            Duration::from_secs(1)
        ),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["text"]["slot_drawn"], Value::from("glyph"));

    // Absolute PNG path icon
    let payload = serde_json::json!({
        "title": "Direct PNG",
        "sub": "Sub line",
        "icon": custom_png.to_string_lossy(),
        "ms": 3000
    });
    assert_eq!(
        ipc::ask(&env.sock_path(), &format!("TEXT {payload}"), Duration::from_secs(1)),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["text"]["icon_loaded"], Value::Bool(true));
}

#[test]
fn test_slot_icon_picks_the_device_pixel_png_at_200_percent() {
    // Regression (manual QA 2026-12-04): at 200 % the 32 px text icon is drawn 64 device
    // px wide, but the slot was resolved for 32 px, so `<name>_32.png` got upscaled
    // (blurry) although a sharp `<name>_64.png` sat next to it.
    let mut env = HiddenXvfb::start();
    let folder = env.root_dir.join("slot-icons");
    fs::create_dir_all(&folder).unwrap();
    write_tiny_png(&folder.join("airplane_32.png"), 32, 32, [255, 0, 0, 255]);
    write_tiny_png(&folder.join("airplane_64.png"), 64, 64, [0, 200, 0, 255]);

    fs::create_dir_all(env.icons_path().parent().unwrap()).unwrap();
    fs::write(
        env.icons_path(),
        serde_json::json!({
            "format": 1,
            "slots": {
                "osd.airplane-on": {
                    "source": folder.join("airplane").to_string_lossy(),
                    "tint": false
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    env.start_daemon();
    assert_eq!(
        ipc::ask(
            &env.sock_path(),
            r#"TEXT {"title":"Airplane mode on","sub":"","icon":"slot:osd.airplane-on","ms":3000}"#,
            Duration::from_secs(1)
        ),
        AskResult::Reply("OK".into())
    );
    let st = env.status();
    assert_eq!(st["scale"], Value::from(2.0));
    assert_eq!(st["text"]["slot_drawn"], Value::from("picture"));
    assert_eq!(
        st["text"]["icon_src_px"],
        Value::from(64),
        "200 % must draw the 64 px source, not an upscaled 32 px one"
    );
}

#[test]
fn test_live_mpris_dbus_session_and_transport_controls() {
    let env = HiddenXvfb::start();
    let wpctl = env.stub_dir.join("wpctl");
    write_exec_script(&wpctl, "#!/bin/sh\necho 'Volume: 0.40'\n");
    let pactl = env.stub_dir.join("pactl");
    write_exec_script(&pactl, "#!/bin/sh\nsleep 30\n");

    let art_png = env.root_dir.join("cover.png");
    write_tiny_png(&art_png, 64, 64, [240, 80, 40, 255]);

    // Self-contained private dbus-run-session script running a real Gio MPRIS mock player
    // alongside our real nfua-osd-rs binary (NO stub env var!).
    let script = env.root_dir.join("mpris_dbus_test.py");
    fs::write(
        &script,
        format!(
            r#"import json, os, socket, subprocess, sys, threading, time
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

XML = """
<node>
  <interface name="org.mpris.MediaPlayer2">
    <property name="Identity" type="s" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="PlayPause"/>
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Stop"/>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="Metadata" type="a{{sv}}" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
  </interface>
</node>
"""

tracks = [
    {{"title": "Track One", "artist": ["Artist A"], "art": "file://{art}"}},
    {{"title": "Track Two", "artist": ["Artist B"], "art": "file://{art}"}},
]
state = {{"idx": 0, "status": "Playing", "calls": []}}

def md_variant():
    t = tracks[state["idx"]]
    return GLib.Variant("a{{sv}}", {{
        "xesam:title": GLib.Variant("s", t["title"]),
        "xesam:artist": GLib.Variant("as", t["artist"]),
        "mpris:artUrl": GLib.Variant("s", t["art"]),
    }})

def on_call(conn, sender, path, iface, method, params, inv):
    state["calls"].append(method)
    if method == "PlayPause":
        state["status"] = "Paused" if state["status"] == "Playing" else "Playing"
    elif method == "Next":
        state["idx"] = (state["idx"] + 1) % len(tracks)
    elif method == "Previous":
        state["idx"] = (state["idx"] - 1) % len(tracks)
    elif method == "Stop":
        state["status"] = "Stopped"
    inv.return_value(None)

def on_get(conn, sender, path, iface, prop):
    if prop == "Identity":
        return GLib.Variant("s", "MockPlayer")
    if prop == "PlaybackStatus":
        return GLib.Variant("s", state["status"])
    if prop == "Metadata":
        return md_variant()
    if prop in ("CanGoPrevious", "CanGoNext", "CanPlay", "CanPause"):
        return GLib.Variant("b", True)
    return None

node = Gio.DBusNodeInfo.new_for_xml(XML)
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
for iface in node.interfaces:
    bus.register_object("/org/mpris/MediaPlayer2", iface, on_call, on_get, None)
Gio.bus_own_name_on_connection(bus, "org.mpris.MediaPlayer2.nfua_mock", Gio.BusNameOwnerFlags.NONE, None, None)

loop = GLib.MainLoop()
t = threading.Thread(target=loop.run, daemon=True)
t.start()
time.sleep(0.15)

bin_p = "{bin}"
sock = "{sock}"

def ask(line):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(2.0)
    s.connect(sock)
    s.sendall((line + "\n").encode())
    out = s.recv(65536).decode().strip()
    s.close()
    return out

daemon = subprocess.Popen([bin_p, "--daemon"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
try:
    for _ in range(100):
        try:
            if ask("PING") == "PONG":
                break
        except OSError:
            time.sleep(0.02)
    else:
        raise RuntimeError("daemon did not answer PING")

    assert ask("SHOW volume 40 0") == "OK"
    st = json.loads(ask("STATUS"))
    assert st["wide"] is True, st
    assert st["geometry"] == [112, 120, 710, 280], st
    assert st["media"]["name"] == "MockPlayer", st
    assert st["media"]["title"] == "Track One", st
    assert st["media"]["artist"] == "Artist A", st
    assert st["media"]["status"] == "Playing", st

    # Real CLI media play / next / prev over live D-Bus
    assert subprocess.run([bin_p, "media", "play"], check=True).returncode == 0
    assert state["status"] == "Paused", state
    assert subprocess.run([bin_p, "media", "next"], check=True).returncode == 0
    assert state["idx"] == 1, state
    st2 = json.loads(ask("STATUS"))
    assert st2["media"]["title"] == "Track Two", st2
    assert subprocess.run([bin_p, "media", "prev"], check=True).returncode == 0
    assert state["idx"] == 0, state
    assert state["calls"] == ["PlayPause", "Next", "Previous"], state
finally:
    try:
        ask("QUIT")
    except OSError:
        pass
    daemon.wait(timeout=3)
    loop.quit()
"#,
            art = art_png.display(),
            bin = bin_path(),
            sock = env.sock_path().display(),
        ),
    )
    .unwrap();

    let mut c = Command::new("prlimit");
    c.args(["--core=1:1", "dbus-run-session", "--", "python3"])
        .arg(&script)
        .env_clear()
        .env(
            "PATH",
            format!(
                "{}:{}",
                env.stub_dir.display(),
                std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())
            ),
        )
        .env("DISPLAY", &env.display)
        .env("HOME", &env.home_dir)
        .env("XDG_CONFIG_HOME", &env.config_dir)
        .env("XDG_RUNTIME_DIR", &env.runtime_dir)
        .env("QT_NO_XDG_DESKTOP_PORTAL", "1")
        .env("QT_SCALE_FACTOR", "2")
        .env("GDK_SCALE", "2")
        .env("NFUA_HARNESS", "1")
        .env("NFUA_HIDDEN_DISPLAY", &env.display)
        .env("NFUA_OSD_SERVER", env.sock_path())
        .env("NFUA_OSD_CONFIG", env.cfg_path())
        .env("NFUA_OSD_WPCTL", &wpctl)
        .env("NFUA_OSD_PACTL", &pactl);

    let out = c.output().expect("run dbus-run-session MPRIS test");
    assert!(
        out.status.success(),
        "live MPRIS D-Bus test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_extended_cli_subcommands_sysfs_ddc_airplane_touchpad_screenoff_nightlight_restart() {
    let mut env = HiddenXvfb::start();

    // 1. Fake /sys/class/backlight + fake /sys/class/rfkill + fake input/handlers
    let fake_sys = env.root_dir.join("sys");
    let bl = fake_sys.join("class/backlight/acpi_video0");
    fs::create_dir_all(&bl).unwrap();
    fs::write(bl.join("max_brightness"), "1000\n").unwrap();
    fs::write(bl.join("actual_brightness"), "500\n").unwrap();
    fs::write(bl.join("brightness"), "500\n").unwrap();
    fs::write(bl.join("type"), "firmware\n").unwrap();

    let rf = fake_sys.join("class/rfkill/rfkill0");
    fs::create_dir_all(&rf).unwrap();
    fs::write(rf.join("index"), "0\n").unwrap();
    fs::write(rf.join("type"), "wlan\n").unwrap();
    fs::write(rf.join("name"), "phy0\n").unwrap();
    fs::write(rf.join("soft"), "0\n").unwrap();
    fs::write(rf.join("hard"), "0\n").unwrap();

    let handlers = env.root_dir.join("handlers");
    fs::write(&handlers, "N: Number=0 Name=kbd\n").unwrap();

    // Fake rfkill script toggles rfkill0/soft
    write_exec_script(
        &env.stub_dir.join("rfkill"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"block\" ]; then echo 1 > '{}/soft'; fi\n\
             if [ \"$1\" = \"unblock\" ]; then echo 0 > '{}/soft'; fi\n",
            rf.display(),
            rf.display()
        ),
    );
    write_exec_script(&env.stub_dir.join("nmcli"), "#!/bin/sh\nexit 0\n");

    // Fake ddcutil
    let ddc_log = env.root_dir.join("ddc.log");
    let ddc_bin = env.stub_dir.join("ddcutil");
    write_exec_script(
        &ddc_bin,
        &format!(
            "#!/bin/sh\n\
             echo \"$@\" >> '{}'\n\
             case \"$*\" in\n\
               *detect*) echo 'Display 1'; echo '   I2C bus:  /dev/i2c-5' ;;\n\
               *getvcp*) echo 'VCP 10 C 128 255' ;;\n\
               *setvcp*) exit 0 ;;\n\
             esac\n",
            ddc_log.display()
        ),
    );

    // Fake xinput (supports floating slave) + fake xfconf-query
    let tp_state = env.root_dir.join("tp_enabled");
    fs::write(&tp_state, "1").unwrap();
    let xinput_bin = env.stub_dir.join("xinput");
    write_exec_script(
        &xinput_bin,
        &format!(
            "#!/bin/sh\n\
             ST=$(cat '{}')\n\
             if [ \"$1\" = \"list\" ]; then\n\
               if [ \"$ST\" = \"1\" ]; then\n\
                 printf '⎜   ↳ Fake TouchPad\\tid=12\\t[slave  pointer  (2)]\\n'\n\
               else\n\
                 printf '∼ Fake TouchPad\\tid=12\\t[floating slave]\\n'\n\
               fi\n\
             elif [ \"$1\" = \"list-props\" ]; then\n\
               printf 'Device Fake TouchPad:\\n\\tDevice Enabled (150):\\t%s\\n\\tlibinput Tapping Enabled (300):\\t1\\n' \"$ST\"\n\
             elif [ \"$1\" = \"set-prop\" ]; then\n\
               echo \"$4\" > '{}'\n\
             fi\n",
            tp_state.display(),
            tp_state.display()
        ),
    );
    let xfconf_bin = env.stub_dir.join("xfconf-query");
    write_exec_script(&xfconf_bin, "#!/bin/sh\nexit 0\n");

    env.set_env("NFUA_OSD_SYSFS", fake_sys.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_INPUT_HANDLERS", handlers.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_DDCUTIL", ddc_bin.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_XINPUT", xinput_bin.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_XFCONF", xfconf_bin.to_string_lossy().into_owned());
    env.set_env("NFUA_OSD_LOGIND_BUS", "unix:path=/nonexistent/no-logind");
    env.set_env("NFUA_OSD_MEDIA_STUB", env.root_dir.join("no-media").to_string_lossy().into_owned());

    // Start daemon so OSD show_state calls succeed cleanly on Xvfb.
    env.start_daemon();

    // --get-brightness --json --ddc
    let out = env
        .cmd()
        .args(["--get-brightness", "--json", "--ddc"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let gb: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(gb["default"], Value::from("backlight:acpi_video0"));
    assert_eq!(gb["level"], Value::from(50));
    assert_eq!(gb["devices"].as_array().unwrap().len(), 2);

    // brightness 0 enforces 5% floor on laptop panel (raw = 50 of 1000)
    let out = env.cmd().args(["brightness", "0", "--no-show"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(bl.join("brightness")).unwrap().trim(), "50");

    // DDC/CI monitor scales 35% of 255 -> 89
    let out = env
        .cmd()
        .args(["brightness", "35", "--device", "ddc:5", "--no-show"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let ddc_calls = fs::read_to_string(&ddc_log).unwrap();
    assert!(ddc_calls.contains("setvcp 10 89"), "ddc log: {ddc_calls}");

    // airplane status + on + off
    let out = env.cmd().args(["airplane", "status", "--json"]).output().unwrap();
    assert!(out.status.success());
    let ap: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ap["on"], Value::Bool(false));
    assert_eq!(ap["key_does"], Value::from("toggle"));

    assert!(env.cmd().args(["airplane", "on"]).output().unwrap().status.success());
    assert_eq!(fs::read_to_string(rf.join("soft")).unwrap().trim(), "1");
    assert!(env.cmd().args(["airplane", "off"]).output().unwrap().status.success());
    assert_eq!(fs::read_to_string(rf.join("soft")).unwrap().trim(), "0");

    // touchpad status + off (becomes floating slave!) + on (recovered from floating!)
    let out = env.cmd().args(["touchpad", "status", "--json"]).output().unwrap();
    assert!(out.status.success());
    let tp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(tp["on"], Value::Bool(true));

    assert!(env.cmd().args(["touchpad", "off"]).output().unwrap().status.success());
    assert_eq!(fs::read_to_string(&tp_state).unwrap().trim(), "0");
    assert!(env.cmd().args(["touchpad", "on"]).output().unwrap().status.success());
    assert_eq!(fs::read_to_string(&tp_state).unwrap().trim(), "1");

    // screen-off --dry-run
    let out = env.cmd().args(["screen-off", "--dry-run"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "xset dpms force off"
    );

    // nightlight status + on (spawns on Xvfb :120+) + --quit
    let out = env.cmd().args(["nightlight", "status", "--json"]).output().unwrap();
    assert!(out.status.success());
    let nl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(nl["running"], Value::Bool(false));

    assert!(env.cmd().args(["nightlight", "on"]).output().unwrap().status.success());
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut nl_running = false;
    while Instant::now() < deadline {
        let out = env.cmd().args(["nightlight", "status", "--json"]).output().unwrap();
        let st: Value = serde_json::from_slice(&out.stdout).unwrap();
        if st["running"] == Value::Bool(true) && st["on"] == Value::Bool(true) {
            nl_running = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(nl_running, "nightlight daemon did not start on private Xvfb");
    assert!(env.cmd().args(["nightlight", "--quit"]).output().unwrap().status.success());

    // --restart MUST be refused inside test/automation harness
    let out = env.cmd().arg("--restart").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
}
