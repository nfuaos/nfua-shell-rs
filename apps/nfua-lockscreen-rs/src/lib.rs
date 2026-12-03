//! `nfua-lockscreen-rs`: Native Rust Lock Screen UI, Fail-Closed Auth Relay & Locker Daemon.
//!
//! 1:1 drop-in contract & pixel parity with `nfua-lockscreen`:
//! - Curtain clock/date/wallpaper UI + acrylic blurred sign-in screen + strict 90° sharp
//!   3×3 NFUA emblem (`dialogs::draw_nfua_logo_3x3`) + Accessibility & Power menus.
//! - Fail-closed `xsecurelock` / `authproto_pam` integration (`--auth`, `--saver`, `--run-locker`).
//! - Resident fail-closed logind watcher daemon (`--daemon`, `PrepareForSleep` delay inhibitor,
//!   `Session.Lock`/`Session.Unlock` strictly filtered to own session, idle lock, `was-locked`).
//! - Interactive zero-grab preview window (`--preview`, `xcursor::CursorManager`, F1 About dialog).
//! - All 14 settings keys (`--status`, `--get`, `--set`, `--keys [--json]`, `--quit`, `--version`).

mod auth;
mod daemon;
mod graphics;
mod idle_inhibit;
mod locker;
mod settings;
mod ui_app;
mod view;
mod x11_util;

use nfua_common_rs::cli;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths;
use settings::{APP, VERSION};
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HELP: &str = "\
nfua-lockscreen: lock screen UI, fail-closed auth relay, locker runner, and resident daemon.

  nfua-lockscreen --lock            lock now (the daemon does it; without a daemon this process does)
  nfua-lockscreen --preview         the lock screen in an ordinary window: no grab, no PAM
  nfua-lockscreen --status          JSON: settings in force, the core, last lock / unlock, errors
  nfua-lockscreen --get KEY | --set KEY VALUE | --set K1=V1 K2=V2
  nfua-lockscreen --keys [--json]   list all 14 settings keys and defaults
  nfua-lockscreen --daemon          resident: logind Lock, idle lock, lock before sleep inhibitor
  nfua-lockscreen --run-locker      fail-closed xsecurelock runner
  nfua-lockscreen --saver           xsecurelock saver module (reads XSCREENSAVER_WINDOW)
  nfua-lockscreen --auth            fail-closed xsecurelock auth module (relays to authproto_pam)
  nfua-lockscreen --demo STATE [--time \"YYYY-MM-DD HH:MM\"] [--user NAME] [--shot PNG] [--hard-pixel]
  nfua-lockscreen --quit            stop the running daemon
  nfua-lockscreen --restart         restart the running daemon via systemd-run
  nfua-lockscreen --version         print version
On the live USB session (`boot=casper`) --lock and --daemon do nothing (exit 0).
Exit codes: 0 done, 1 refused / failed, 2 wrong usage.";

fn print_help() {
    println!("{HELP}");
    println!("\nSettings:");
    let table = settings::key_table();
    for name in table.setting_names() {
        if let Some(spec) = table.get(name) {
            let def = serde_json::to_string(&spec.default_value()).unwrap_or_else(|_| "null".into());
            println!(
                "  {:<20} {:<28} default {:<10} {}",
                name,
                spec.takes(),
                def,
                spec.help_text()
            );
        }
    }
}

fn cmd_restart() -> i32 {
    if paths::in_automation() || paths::in_test() {
        eprintln!("{APP}: --restart refused inside an automation or test session");
        return cli::REFUSED;
    }
    if settings::is_live_session() {
        eprintln!("{APP}: the live session is never locked (--restart does nothing here)");
        return cli::OK;
    }
    let sock_path = settings::daemon_socket_path();
    let _ = ipc::ask(&sock_path, "QUIT", Duration::from_secs(3));
    let stop_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < stop_deadline {
        if ipc::ask(&sock_path, ipc::PING, Duration::from_millis(200)) == AskResult::NoServer {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let argv = paths::self_exec_argv(APP);
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--collect",
        &format!("--unit={APP}"),
        "--property=Restart=on-failure",
        "--description=NFUA Lock Screen Daemon",
        "--",
    ]);
    cmd.args(&argv);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let status = cmd.output();

    match status {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            eprintln!(
                "{APP}: restart failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return cli::REFUSED;
        }
        Err(e) => {
            eprintln!("{APP}: restart failed: systemd-run: {e}");
            return cli::REFUSED;
        }
    }

    let start_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < start_deadline {
        if ipc::ask(&sock_path, ipc::PING, Duration::from_millis(250))
            == AskResult::Reply("PONG".into())
        {
            println!("{APP}: restarted: systemd user unit {APP}");
            return cli::OK;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("{APP}: restart failed: daemon did not answer PING");
    cli::REFUSED
}

fn lock_now() -> i32 {
    if settings::is_live_session() {
        eprintln!("{APP}: the live session is never locked (--lock does nothing here)");
        return 0;
    }
    if let Some(pid) = daemon::daemon_pid() {
        unsafe {
            if libc::kill(pid as libc::pid_t, libc::SIGUSR1) == 0 {
                return 0;
            }
        }
    }
    let test_mode = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
    locker::run_locker(test_mode, 10.0)
}

fn parse_demo_args(args: &[String]) -> Result<ui_app::DemoOpts, String> {
    let mut state = String::new();
    let mut time_str = "2026-11-16 10:24".to_string();
    let mut user_override = None;
    let mut shot_path = None;
    let mut hard_pixel = false;
    let mut scale_override = None;
    let mut size_override = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--demo" => {
                i += 1;
                if i >= args.len() {
                    return Err("--demo requires a state name".into());
                }
                state = args[i].clone();
            }
            "--time" => {
                i += 1;
                if i >= args.len() {
                    return Err("--time requires \"YYYY-MM-DD HH:MM\"".into());
                }
                time_str = args[i].clone();
            }
            "--user" => {
                i += 1;
                if i >= args.len() {
                    return Err("--user requires a display name".into());
                }
                user_override = Some(args[i].clone());
            }
            "--shot" => {
                i += 1;
                if i >= args.len() {
                    return Err("--shot requires an output PNG path".into());
                }
                shot_path = Some(PathBuf::from(&args[i]));
            }
            "--hard-pixel" => {
                hard_pixel = true;
            }
            "--scale" => {
                i += 1;
                if i >= args.len() {
                    return Err("--scale requires a number".into());
                }
                scale_override = args[i].parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.5 && *v <= 4.0);
            }
            "--size" => {
                i += 1;
                if i >= args.len() {
                    return Err("--size requires WxH".into());
                }
                if let Some((ws, hs)) = args[i].split_once('x') {
                    if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>()) {
                        size_override = Some((w.max(320), h.max(200)));
                    }
                }
            }
            other => return Err(format!("unknown --demo argument {other:?}")),
        }
        i += 1;
    }
    if state.is_empty() {
        return Err("--demo requires a state name".into());
    }
    Ok(ui_app::DemoOpts {
        state,
        time_str,
        user_override,
        shot_path,
        hard_pixel,
        scale_override,
        size_override,
    })
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        print_help();
        std::process::exit(2);
    }
    let first = args[0].as_str();
    if first == "-h" || first == "--help" {
        print_help();
        std::process::exit(0);
    }
    if first == "--version" || first == "-V" {
        println!("{VERSION}");
        std::process::exit(0);
    }

    let table = settings::key_table();
    let cfg_path = settings::config_path();
    let sock_path = settings::daemon_socket_path();

    if cli::HOOKS.contains(&first) {
        let mut out = io::stdout();
        let mut err = io::stderr();
        let rc = cli::run_hooks(
            &args,
            APP,
            &table,
            Some(&sock_path),
            &cfg_path,
            true,
            daemon::status_extra_map,
            daemon::daemon_pid,
            &mut out,
            &mut err,
        )
        .unwrap_or(2);
        std::process::exit(rc);
    }

    let rc = match first {
        "--demo" => match parse_demo_args(&args) {
            Ok(opts) => ui_app::run_demo(opts),
            Err(e) => {
                eprintln!("{APP}: {e}");
                2
            }
        },
        _ if args.len() != 1 => {
            eprintln!("{APP}: {first} takes no arguments");
            2
        }
        "--lock" => lock_now(),
        "--run-locker" => {
            let test_mode = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
            locker::run_locker(test_mode, 10.0)
        }
        "--auth" => auth::run_auth_module(),
        "--saver" => ui_app::run_saver(),
        "--preview" => ui_app::run_preview(),
        "--daemon" => daemon::run_daemon(),
        "--quit" => {
            let _ = ipc::ask(&sock_path, "QUIT", Duration::from_secs(2));
            0
        }
        "--restart" => cmd_restart(),
        other => {
            eprintln!("{APP}: unknown option {other} (see --help)");
            2
        }
    };
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{read_authproto_packet, write_authproto_packet, LockedPasswordBuf};
    use crate::view::{FixedClock, LockView};
    use nfua_common_rs::dialogs::{NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};
    use nfua_common_rs::shm_surface::{self, ShmSurface};
    use nfua_common_rs::text::TextEngine;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Cursor;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, EventMask};
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

    struct XvfbGuard {
        child: Child,
        disp: String,
    }

    impl XvfbGuard {
        fn spawn(size: &str) -> Option<Self> {
            // Strictly use our assigned display slice :560..:564 ONLY!
            for d in 560..=564 {
                if Path::new(&format!("/tmp/.X{d}-lock")).exists()
                    || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
                {
                    continue;
                }
                let disp = format!(":{d}");
                let Ok(mut child) = Command::new("prlimit")
                    .args([
                        "--core=1:1",
                        "Xvfb",
                        &disp,
                        "-screen",
                        "0",
                        size,
                        "-ac",
                        "-noreset",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                else {
                    continue;
                };
                let dl = Instant::now() + Duration::from_secs(3);
                while Instant::now() < dl {
                    if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                        return Some(Self { child, disp });
                    }
                    if child.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
            None
        }
    }

    impl Drop for XvfbGuard {
        fn drop(&mut self) {
            let pid = self.child.id();
            if let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline")) {
                let s = String::from_utf8_lossy(&cmd);
                if s.contains(&self.disp) {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                }
            }
            let _ = self.child.wait();
        }
    }

    #[test]
    fn test_settings_key_table_has_all_14_keys() {
        let t = settings::key_table();
        let names = t.setting_names();
        assert_eq!(names.len(), 14);
        for k in [
            "background",
            "picture",
            "slideshow_folder",
            "slideshow_minutes",
            "signin_picture",
            "clock_24h",
            "show_date",
            "user_picture",
            "smooth_text",
            "show_network",
            "show_power",
            "show_switch_user",
            "idle_minutes",
            "signin_idle_seconds",
        ] {
            assert!(t.get(k).is_some(), "missing setting key {k}");
        }
        assert!(t.parse("background", &serde_json::json!("slideshow")).is_ok());
        assert!(t.parse("background", &serde_json::json!("invalid")).is_err());
        assert!(t.parse("signin_idle_seconds", &serde_json::json!(60)).is_ok());
        assert!(t.parse("signin_idle_seconds", &serde_json::json!(5)).is_err());
    }

    #[test]
    fn test_wakeup_password_fail_closed() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-wp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(settings::wakeup_password_from_path(&dir.join("missing.json")));
        let corrupt = dir.join("corrupt.json");
        fs::write(&corrupt, "{broken").unwrap();
        assert!(settings::wakeup_password_from_path(&corrupt));

        let empty = dir.join("empty.json");
        fs::write(&empty, "{}").unwrap();
        assert!(settings::wakeup_password_from_path(&empty));

        let off = dir.join("off.json");
        fs::write(&off, r#"{"wakeup_password": false}"#).unwrap();
        assert!(!settings::wakeup_password_from_path(&off));

        let off_str = dir.join("off_str.json");
        fs::write(&off_str, r#"{"wakeup_password": "off"}"#).unwrap();
        assert!(!settings::wakeup_password_from_path(&off_str));

        let on = dir.join("on.json");
        fs::write(&on, r#"{"wakeup_password": true}"#).unwrap();
        assert!(settings::wakeup_password_from_path(&on));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_layout_labels_and_evdev_fallback() {
        assert_eq!(settings::layout_label("us", None), "ENG");
        assert_eq!(settings::layout_label("gb", None), "ENG");
        assert_eq!(settings::layout_label("ua", None), "УКР");
        assert_eq!(settings::layout_label("ru", None), "РУС");
        assert_eq!(settings::layout_label("de", None), "DEU");
        assert_eq!(settings::layout_label("fr", None), "FRA");
        assert_eq!(settings::layout_label("pl", None), "POL");
        assert_eq!(settings::layout_label("jp", None), "JP");
    }

    #[test]
    fn test_locked_password_buf_utf8_and_wipe() {
        let mut pw = LockedPasswordBuf::new().expect("mlock buf");
        for &b in "aБ!".as_bytes() {
            assert!(pw.push_byte(b));
        }
        assert_eq!(pw.len(), 4);
        assert_eq!(pw.char_count(), 3);
        pw.backspace();
        assert_eq!(pw.char_count(), 2);
        pw.backspace();
        assert_eq!(pw.char_count(), 1);
        assert_eq!(pw.as_bytes(), b"a");
        pw.wipe();
        assert!(pw.is_empty());
        assert_eq!(pw.char_count(), 0);
    }

    #[test]
    fn test_authproto_packet_framing_and_sanitization() {
        let mut wire = Vec::new();
        write_authproto_packet(&mut wire, b'P', b"Password:").unwrap();
        write_authproto_packet(&mut wire, b'i', b"Line1\nLine2\x07").unwrap();
        write_authproto_packet(&mut wire, b'p', b"secret").unwrap();

        let mut cur = Cursor::new(wire);
        let p1 = read_authproto_packet(&mut cur, 128).unwrap().unwrap();
        assert_eq!(p1, (b'P', "Password:".to_string()));
        let p2 = read_authproto_packet(&mut cur, 128).unwrap().unwrap();
        assert_eq!(p2, (b'i', "Line1 Line2 ".to_string()));
        let p3 = read_authproto_packet(&mut cur, 128).unwrap().unwrap();
        assert_eq!(p3, (b'p', "secret".to_string()));
        assert_eq!(read_authproto_packet(&mut cur, 128).unwrap(), None);
    }

    #[test]
    fn test_lock_env_scrubbing_and_display0_refusal() {
        let mut base = BTreeMap::new();
        base.insert("DISPLAY".into(), ":0".into());
        base.insert("XSECURELOCK_AUTH".into(), "/tmp/evil".into());
        base.insert("NFUA_LOCK_UI_SOCK".into(), "/tmp/evil.sock".into());
        base.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
        base.insert("PAM_WRAPPER".into(), "1".into());
        base.insert("PATH".into(), "/usr/bin".into());

        // Test mode MUST refuse DISPLAY=:0!
        let err = locker::build_lock_env(
            &base,
            Path::new("/tmp/auth_nfua"),
            Path::new("/tmp/saver_nfua"),
            true,
        );
        assert!(err.is_err());

        // Non-test mode MUST scrub hostile variables
        let clean = locker::build_lock_env(
            &base,
            Path::new("/tmp/auth_nfua"),
            Path::new("/tmp/saver_nfua"),
            false,
        )
        .unwrap();
        assert_eq!(clean.get("XSECURELOCK_AUTH").map(String::as_str), Some("/tmp/auth_nfua"));
        assert!(!clean.contains_key("LD_PRELOAD"));
        assert!(!clean.contains_key("PAM_WRAPPER"));
        assert_eq!(clean.get("XSECURELOCK_DISCARD_FIRST_KEYPRESS").map(String::as_str), Some("0"));

        // Test mode on hidden display :560 preserves TEST_KEEP
        base.insert("DISPLAY".into(), ":560".into());
        let test_env = locker::build_lock_env(
            &base,
            Path::new("/tmp/auth_nfua"),
            Path::new("/tmp/saver_nfua"),
            true,
        )
        .unwrap();
        assert_eq!(test_env.get("PAM_WRAPPER").map(String::as_str), Some("1"));
        assert_eq!(test_env.get("LD_PRELOAD").map(String::as_str), Some("/tmp/evil.so"));
    }

    #[test]
    fn test_session_signal_filtering_and_object_path() {
        assert_eq!(
            x11_util::logind_session_object_path("2"),
            "/org/freedesktop/login1/session/_32"
        );
        assert_eq!(
            x11_util::logind_session_object_path("c1"),
            "/org/freedesktop/login1/session/c1"
        );
        assert!(!daemon::is_our_session_signal(
            None,
            "/org/freedesktop/login1/session/_32"
        ));
        assert!(!daemon::is_our_session_signal(
            Some("/org/freedesktop/login1/session/_31"),
            "/org/freedesktop/login1/session/_32"
        ));
        assert!(daemon::is_our_session_signal(
            Some("/org/freedesktop/login1/session/_32"),
            "/org/freedesktop/login1/session/_32"
        ));
    }

    #[test]
    fn test_fixed_clock_24h_12h_and_date() {
        let fc = FixedClock::parse("2026-11-16 10:24").expect("parse");
        assert_eq!(fc.format_time(true), ("10:24".to_string(), None));
        assert_eq!(fc.format_time(false), ("10:24".to_string(), Some("AM")));
        assert_eq!(fc.format_date(), "Monday, November 16");

        let pm = FixedClock::parse("2026-11-16 15:05").expect("parse");
        assert_eq!(pm.format_time(true), ("15:05".to_string(), None));
        assert_eq!(pm.format_time(false), ("3:05".to_string(), Some("PM")));
    }

    #[test]
    fn test_graphics_default_picture_and_acrylic_blur() {
        let pic = graphics::default_picture(320, 180);
        assert_eq!(pic.data.len(), 320 * 180 * 4);
        // Bright point around (0.58 * 320, 0.42 * 180) = (185, 75) must be brighter than corner (0, 0)
        let c0 = 0usize;
        let cp = (75 * 320 + 185) * 4;
        let lum0 = pic.data[c0] as u32 + pic.data[c0 + 1] as u32 + pic.data[c0 + 2] as u32;
        let lump = pic.data[cp] as u32 + pic.data[cp + 1] as u32 + pic.data[cp + 2] as u32;
        assert!(lump > lum0 + 150, "bright glow point should stand out over deep blue corner");

        let blur = graphics::acrylic_blur(&pic, 60.0);
        assert_eq!(blur.data.len(), pic.data.len());
        // Blurred + dimmed center must be dimmer than unblurred bright point
        let lumb = blur.data[cp] as u32 + blur.data[cp + 1] as u32 + blur.data[cp + 2] as u32;
        assert!(lumb < lump, "acrylic blur + dim scrim should soften bright point");
    }

    #[test]
    fn test_xvfb_render_curtain_signin_logo_and_raii_grab_probe() {
        let Some(xvfb) = XvfbGuard::spawn("1920x1080x24") else {
            return;
        };
        let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
        let depth = conn.setup().roots[screen_num].root_depth;
        let (win, gc) =
            shm_surface::create_popup_window(&conn, screen_num, 0, 0, 1920, 1080, EventMask::EXPOSURE)
                .unwrap();
        conn.map_window(win).unwrap();
        conn.sync().unwrap();

        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut surf = ShmSurface::new(&conn);
        surf.ensure_size(&conn, 1920, 1080);

        // 1. Render curtain state
        let mut cfg = settings::LockConfig::default();
        let mut view = LockView::new(cfg.clone(), true);
        view.fixed_clock = FixedClock::parse("2026-11-16 10:24");
        view.user_name = "NFUA User".to_string();
        view.render(&mut surf, &mut text, 1.0);
        surf.present(&conn, win, gc, depth).unwrap();

        // Verify strict 90-degree sharp NFUA 3x3 logo center square (#ffd60a) & outer square (#2b9df4)
        // Logo drawn at (48, 34, 28): gap=2, sq=8, total=28 -> center square [58..66, 44..52], top-left [48..56, 34..42]
        let px_at = |s: &ShmSurface, x: usize, y: usize| -> (u8, u8, u8) {
            let off = (y * s.width() as usize + x) * 4;
            let buf = s.pixels();
            (buf[off + 2], buf[off + 1], buf[off])
        };
        assert_eq!(px_at(&surf, 62, 48), NFUA_LOGO_YELLOW, "NFUA logo center square must be yellow");
        assert_eq!(px_at(&surf, 48, 34), NFUA_LOGO_BLUE, "NFUA logo corner pixel must be strict 90° sharp blue (rx=0)");

        // 2. Render sign-in state + verify hit boxes
        ui_app::apply_demo_preset(&mut view, &mut cfg, "signin");
        view.render(&mut surf, &mut text, 1.0);
        surf.present(&conn, win, gc, depth).unwrap();
        assert!(view.rects.contains_key("field"));
        assert!(view.rects.contains_key("arrow"));
        assert!(view.rects.contains_key("layout"));
        assert!(view.rects.contains_key("a11y"));
        assert!(view.rects.contains_key("power"));
        assert!(view.rects.contains_key("user:other"));

        let arr = view.rects["arrow"];
        assert_eq!(view.hit(arr.cx(), arr.cy()).as_deref(), Some("arrow"));

        // 3. Render power & a11y menus + wrong state
        ui_app::apply_demo_preset(&mut view, &mut cfg, "power");
        view.render(&mut surf, &mut text, 1.0);
        assert!(view.rects.contains_key("menu:Shut down"));
        assert!(view.rects.contains_key("menu:Restart"));

        ui_app::apply_demo_preset(&mut view, &mut cfg, "a11y");
        view.render(&mut surf, &mut text, 1.0);
        assert!(view.rects.contains_key("a11y:contrast"));
        assert!(view.rects.contains_key("a11y:large_text"));
        assert!(view.rects.contains_key("a11y:osk"));

        ui_app::apply_demo_preset(&mut view, &mut cfg, "wrong");
        view.render(&mut surf, &mut text, 1.0);
        assert!(view.rects.contains_key("ok"));

        // 4. Verify RAII XGrabProbe reports ungrabbed cleanly and leaks zero grabs
        let probe = x11_util::XGrabProbe::open(Some(&xvfb.disp)).expect("probe");
        assert_eq!(probe.held(), (false, false));
        // Second call confirms first probe did not leak its own grab!
        assert_eq!(probe.held(), (false, false));

        surf.release(&conn);
    }

    #[test]
    fn test_all_19_demo_presets_and_state_transitions() {
        let mut cfg = settings::LockConfig::default();
        let mut view = LockView::new(cfg.clone(), true);
        view.fixed_clock = FixedClock::parse("2026-11-16 10:24");

        for &preset in ui_app::DEMO_STATES {
            let mut c = settings::LockConfig::default();
            let mut v = LockView::new(c.clone(), true);
            let _cursor = ui_app::apply_demo_preset(&mut v, &mut c, preset);
            match preset {
                "lock" | "lock-12h" | "secondary" => assert_eq!(v.state, view::LockState::Lock),
                "busy" => assert_eq!(v.state, view::LockState::Busy),
                "wrong" | "locked-out" => assert_eq!(v.state, view::LockState::Wrong),
                "welcome" => assert_eq!(v.state, view::LockState::Welcome),
                _ => assert_eq!(v.state, view::LockState::SignIn),
            }
        }

        // Verify Lock -> SignIn -> Lock transitions and slide targets
        view.to_signin();
        assert_eq!(view.state, view::LockState::SignIn);
        assert!(view.is_animating());
        view.to_lock();
        assert_eq!(view.state, view::LockState::Lock);
        assert_eq!(view.dots, 0);
        assert!(!view.power_menu);
        assert!(!view.a11y_menu);
        let _ = &mut cfg;
    }

    #[test]
    fn test_cli_hooks_status_get_set_keys_roundtrip() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_p = dir.join("config.json");
        let sock_p = dir.join("none.sock");
        let table = settings::key_table();

        // --keys --json
        let mut out = Vec::new();
        let mut err = Vec::new();
        let rc = cli::run_hooks(
            &["--keys".into(), "--json".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        let keys_json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(keys_json.as_object().unwrap().len(), 14);

        // --set clock_24h=off idle_minutes=15
        out.clear();
        err.clear();
        let rc = cli::run_hooks(
            &["--set".into(), "clock_24h=off".into(), "idle_minutes=15".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0), "stderr: {}", String::from_utf8_lossy(&err));

        // --get clock_24h
        out.clear();
        let rc = cli::run_hooks(
            &["--get".into(), "clock_24h".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        assert_eq!(String::from_utf8_lossy(&out).trim(), "false");

        // --status JSON contract check
        out.clear();
        let rc = cli::run_hooks(
            &["--status".into()],
            APP,
            &table,
            Some(&sock_p),
            &cfg_p,
            true,
            daemon::status_extra_map,
            || None,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, Some(0));
        let st: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(st["version"], VERSION);
        assert!(st.get("core").is_some());
        assert!(st.get("locked").is_some());
        assert!(st.get("lock_before_sleep").is_some());
        assert_eq!(st["settings"]["clock_24h"], false);
        assert_eq!(st["settings"]["idle_minutes"], 15);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_was_locked_marker_atomic_lifecycle() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-wl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("was-locked");
        assert!(!p.exists());
        fs::write(&p, format!("{}\n", settings::now_text())).unwrap();
        assert!(p.exists());
        assert!(daemon::lock_marker_is_up_in(&dir, None) == false);
        let me = std::process::id();
        fs::write(dir.join(format!("locked-{me}")), "1").unwrap();
        assert!(daemon::lock_marker_is_up_in(&dir, Some(me)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_effective_idle_minutes_respects_explicit_and_power_never() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let lock_cfg = dir.join("lockscreen.json");
        let power_cfg = dir.join("power.json");

        // 1. Explicit lockscreen/config.json "idle_minutes": 15 ALWAYS wins over Power = Never
        fs::write(&lock_cfg, r#"{"idle_minutes": 15}"#).unwrap();
        fs::write(
            &power_cfg,
            r#"{"display_off": 0, "sleep_after": 0, "presentation_mode": true}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), false, false),
            15
        );

        // Explicit "idle_minutes": 0 ALWAYS wins even when Power has active timeouts
        fs::write(&lock_cfg, r#"{"idle_minutes": 0}"#).unwrap();
        fs::write(&power_cfg, r#"{"display_off": 10, "sleep_after": 30}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // 2. No explicit idle_minutes + power/config.json display=0 & sleep=0 (Never) -> 0
        fs::write(&lock_cfg, r#"{"clock_24h": true}"#).unwrap();
        fs::write(&power_cfg, r#"{"display_off": 0, "sleep_after": 0}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // String "never" values also suppress auto-lock
        fs::write(&power_cfg, r#"{"display_off": "never", "sleep_after": "never"}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // Per-plan timeouts under plan_timeouts.performance override stale top-level timeouts
        fs::write(
            &power_cfg,
            r#"{"display_off": 10, "sleep_after": 30, "plan_timeouts": {"performance": {"display_off": 0, "sleep_after": 0}}}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), false, false),
            0
        );

        // High Performance with empty power config defaults to (0, 0) on AC -> 0,
        // while on battery its defaults are (30, 60) -> 10
        fs::write(&power_cfg, r#"{}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), false, false),
            0
        );
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("performance"), true, false),
            10
        );

        // Battery-specific Never suppresses idle lock on battery
        fs::write(
            &power_cfg,
            r#"{"display_off_battery": 0, "sleep_after_battery": 0}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), true, false),
            0
        );

        // Explicit presentation_mode=true suppresses idle lock
        fs::write(
            &power_cfg,
            r#"{"display_off": 10, "sleep_after": 30, "presentation_mode": true}"#,
        )
        .unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            0
        );

        // 3. No explicit idle_minutes + power/config.json with display=10 / sleep=30 -> default 10
        fs::write(&power_cfg, r#"{"display_off": 10, "sleep_after": 30}"#).unwrap();
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, false),
            10
        );

        // Live session with no explicit idle_minutes -> 0
        assert_eq!(
            settings::effective_idle_minutes_with(&lock_cfg, &power_cfg, Some("balanced"), false, true),
            0
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_battery_detection_and_xset_idle_parser() {
        let dir = PathBuf::from(format!("/tmp/nfua-rust-lab-ls-psu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Empty sysfs (desktop) -> AC (false)
        assert!(!settings::is_on_battery_in(&dir));

        // Laptop plugged in (Mains online=1, Battery present) -> AC (false)
        fs::create_dir_all(dir.join("AC")).unwrap();
        fs::write(dir.join("AC/type"), "Mains\n").unwrap();
        fs::write(dir.join("AC/online"), "1\n").unwrap();
        fs::create_dir_all(dir.join("BAT0")).unwrap();
        fs::write(dir.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(dir.join("BAT0/status"), "Full\n").unwrap();
        assert!(!settings::is_on_battery_in(&dir));

        // Laptop unplugged (Mains online=0, Battery discharging) -> Battery (true)
        fs::write(dir.join("AC/online"), "0\n").unwrap();
        fs::write(dir.join("BAT0/status"), "Discharging\n").unwrap();
        assert!(settings::is_on_battery_in(&dir));

        let _ = fs::remove_dir_all(&dir);

        // xset s off -dpms -> suppresses idle lock
        let xset_never = "\
Screen Saver:
  prefer blanking:  yes    allow exposures:  yes
  timeout:  0    cycle:  600
DPMS (Display Power Management Signaling):
  Standby: 600    Suspend: 600    Off: 600
  DPMS is Disabled
";
        assert!(settings::parse_xset_q_suppresses_idle(xset_never));

        // xset s off +dpms dpms 0 0 600 -> does NOT suppress idle lock
        let xset_active = "\
Screen Saver:
  prefer blanking:  yes    allow exposures:  yes
  timeout:  0    cycle:  600
DPMS (Display Power Management Signaling):
  Standby: 0    Suspend: 0    Off: 600
  DPMS is Enabled
  Monitor is On
";
        assert!(!settings::parse_xset_q_suppresses_idle(xset_active));

        // Non-zero screensaver timeout -> does NOT suppress idle lock
        let xset_ss = "\
Screen Saver:
  timeout:  600    cycle:  600
DPMS (Display Power Management Signaling):
  DPMS is Disabled
";
        assert!(!settings::parse_xset_q_suppresses_idle(xset_ss));
    }

    #[test]
    fn test_restart_refused_in_test_session_and_help_lists_restart() {
        assert!(HELP.contains("--restart"));
        // Inside cargo test / test harness or automation, cmd_restart must refuse without touching systemd.
        std::env::set_var("NFUA_COMMON_TEST", "1");
        let rc = cmd_restart();
        assert_eq!(rc, cli::REFUSED);
    }
}
