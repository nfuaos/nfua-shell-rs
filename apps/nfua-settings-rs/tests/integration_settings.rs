//! Isolated integration + live X11 `xtest` interactive test suite for `nfua-settings-rs`.
//!
//! Uses ONLY private hidden Xvfb display slice `:330..:334`, isolated temp `HOME`/
//! `XDG_CONFIG_HOME`/`XDG_DATA_HOME`/`XDG_RUNTIME_DIR`, and `NFUA_SETTINGS_DRY_RUN=1` so
//! live desktop settings or `:0` are NEVER touched.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

struct ProcGuard {
    child: Option<Child>,
    disp_n: Option<u32>,
}
impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let pid = c.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let dl = Instant::now() + Duration::from_secs(2);
            while Instant::now() < dl {
                if let Ok(Some(_)) = c.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(d) = self.disp_n {
            let _ = fs::remove_file(format!("/tmp/.X{d}-lock"));
            let _ = fs::remove_file(format!("/tmp/.X11-unix/X{d}"));
        }
    }
}

fn free_display_in_slice() -> u32 {
    for d in 330..=334 {
        let lock = PathBuf::from(format!("/tmp/.X{d}-lock"));
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{d}"));
        if lock.exists() {
            let alive = fs::read_to_string(&lock)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .is_some_and(|pid| PathBuf::from(format!("/proc/{pid}")).exists());
            if alive {
                continue;
            }
            let _ = fs::remove_file(&lock);
            let _ = fs::remove_file(&sock);
        } else if sock.exists() {
            let _ = fs::remove_file(&sock);
        }
        return d;
    }
    panic!("no free Xvfb display in :330..:334");
}

fn spawn_xvfb(disp_n: u32) -> ProcGuard {
    let disp = format!(":{disp_n}");
    let child = Command::new("prlimit")
        .args([
            "--core=1:1",
            "Xvfb",
            &disp,
            "-screen",
            "0",
            "3840x2160x24",
            "-dpi",
            "192",
            "-nolisten",
            "tcp",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb");
    let guard = ProcGuard {
        child: Some(child),
        disp_n: Some(disp_n),
    };
    let xsock = PathBuf::from(format!("/tmp/.X11-unix/X{disp_n}"));
    let t0 = Instant::now();
    while !xsock.exists() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(xsock.exists(), "Xvfb :{disp_n} failed to start");
    guard
}

fn ask_sock(sock: &Path, line: &str) -> String {
    let mut s = UnixStream::connect(sock).expect("connect ipc sock");
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    writeln!(s, "{line}").expect("write ipc");
    let _ = s.flush();
    let mut rdr = BufReader::new(s);
    let mut out = String::new();
    rdr.read_line(&mut out).expect("read ipc");
    out.trim().to_string()
}

fn setup_sandbox(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("nfua-rust-lab-set-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let cfg = tmp.join(".config");
    let data = tmp.join(".local/share");
    let rt = tmp.join("run");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(cfg.join("nfua/desktop")).unwrap();
    fs::create_dir_all(cfg.join("nfua/settings")).unwrap();
    fs::create_dir_all(data.join("nfua/bench")).unwrap();
    fs::create_dir_all(&rt).unwrap();

    fs::write(
        cfg.join("nfua/shell/theme.json"),
        r##"{"shell":"dark","apps":"dark","accent":"#0078d7"}"##,
    )
    .unwrap();
    fs::write(cfg.join("nfua/shell/fonts.json"), r#"{"smoothing":"off"}"#).unwrap();
    fs::write(
        data.join("nfua/bench/history.json"),
        r#"{"runs":[{"total_elo":2840,"tier":"Esports PC","tier_id":"esports-pc","world_percentile":4.8,"top_pct_label":"Top 4.8% in the world"}]}"#,
    )
    .unwrap();
    let sock = rt.join("nfua-settings.sock");
    (tmp, cfg, data, rt, sock)
}

#[test]
fn test_cli_hooks_and_list_pages_contract() {
    let (tmp, cfg, data, rt, sock) = setup_sandbox("cli");
    let bin = env!("CARGO_BIN_EXE_nfua-settings-rs");
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("NFUA_SETTINGS_SERVER", &sock)
            .env("NFUA_SETTINGS_DRY_RUN", "1")
            .env_remove("NFUA_SHELL_UI_STYLE")
            .env_remove("NFUA_SHELL_THEME_FILE")
            .output()
            .expect("run bin")
    };

    // --status while stopped
    let st = run(&["--status"]);
    assert!(st.status.success());
    let j: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(j["running"], false);
    assert_eq!(j["has_light"], true);
    assert_eq!(j["ui_style"], "classic");
    assert_eq!(j["settings"]["ui_style"], "classic");
    assert_eq!(j["modern_palette"], "titanium_neon");
    assert_eq!(j["settings"]["modern_palette"], "titanium_neon");

    // --keys --json
    let ky = run(&["--keys", "--json"]);
    assert!(ky.status.success());
    let kj: Value = serde_json::from_slice(&ky.stdout).unwrap();
    assert!(kj["icon_style"].is_object());
    assert!(kj["home_layout"].is_object());
    assert!(kj["show_details"].is_object());
    assert!(kj["ui_style"].is_object());
    assert!(kj["modern_palette"].is_object());

    // --set & --get offline roundtrip
    let s1 = run(&["--set", "icon_style=sharp", "home_layout=side"]);
    assert!(s1.status.success(), "set failed: {:?}", String::from_utf8_lossy(&s1.stderr));
    let g1 = run(&["--get", "icon_style"]);
    assert!(g1.status.success());
    assert_eq!(String::from_utf8_lossy(&g1.stdout).trim(), "\"sharp\"");

    // --get / --set ui_style offline roundtrip preserves theme.json sibling keys
    let gu0 = run(&["--get", "ui_style"]);
    assert!(gu0.status.success());
    assert_eq!(String::from_utf8_lossy(&gu0.stdout).trim(), "\"classic\"");
    let su1 = run(&["--set", "ui_style", "modern"]);
    assert!(su1.status.success(), "set ui_style modern failed: {:?}", String::from_utf8_lossy(&su1.stderr));
    assert_eq!(String::from_utf8_lossy(&su1.stdout).trim(), "\"modern\"");
    let gu1 = run(&["--get", "ui_style"]);
    assert!(gu1.status.success());
    assert_eq!(String::from_utf8_lossy(&gu1.stdout).trim(), "\"modern\"");
    let th_j: Value = serde_json::from_str(
        &fs::read_to_string(cfg.join("nfua/shell/theme.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(th_j["ui_style"], "modern");
    assert_eq!(th_j["shell"], "dark");
    assert_eq!(th_j["apps"], "dark");
    assert_eq!(th_j["accent"], "#0078d7");
    let su2 = run(&["--set", "ui_style=classic"]);
    assert!(su2.status.success());
    assert_eq!(String::from_utf8_lossy(&su2.stdout).trim(), "\"classic\"");

    // --get / --set modern_palette offline roundtrip preserves theme.json sibling keys
    let gp0 = run(&["--get", "modern_palette"]);
    assert!(gp0.status.success());
    assert_eq!(String::from_utf8_lossy(&gp0.stdout).trim(), "\"titanium_neon\"");
    let sp1 = run(&["--set", "modern_palette", "oled_obsidian"]);
    assert!(sp1.status.success(), "set modern_palette oled_obsidian failed: {:?}", String::from_utf8_lossy(&sp1.stderr));
    assert_eq!(String::from_utf8_lossy(&sp1.stdout).trim(), "\"oled_obsidian\"");
    let gp1 = run(&["--get", "modern_palette"]);
    assert!(gp1.status.success());
    assert_eq!(String::from_utf8_lossy(&gp1.stdout).trim(), "\"oled_obsidian\"");
    let th_p: Value = serde_json::from_str(
        &fs::read_to_string(cfg.join("nfua/shell/theme.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(th_p["modern_palette"], "oled_obsidian");
    assert_eq!(th_p["ui_style"], "classic");
    assert_eq!(th_p["shell"], "dark");
    assert_eq!(th_p["apps"], "dark");
    assert_eq!(th_p["accent"], "#0078d7");
    let sp2 = run(&["--set", "modern_palette=midnight_cobalt"]);
    assert!(sp2.status.success());
    assert_eq!(String::from_utf8_lossy(&sp2.stdout).trim(), "\"midnight_cobalt\"");
    let sp_bad = run(&["--set", "modern_palette=not_a_palette"]);
    assert!(!sp_bad.status.success());

    // --list-pages --json
    let lp = run(&["--list-pages", "--json"]);
    assert!(lp.status.success());
    let arr: Vec<Value> = serde_json::from_slice(&lp.stdout).unwrap();
    assert!(arr.len() >= 60, "expected >=60 pages, got {}", arr.len());
    assert!(arr.iter().any(|e| e["name"] == "background"));
    assert!(arr.iter().any(|e| e["name"] == "update"));
    assert!(arr.iter().any(|e| e["name"] == "system-classic"));

    // --bench-update
    let bu = run(&["--bench-update"]);
    assert!(bu.status.success());
    let bj: Value = serde_json::from_slice(&bu.stdout).unwrap();
    assert!(bj["parse_ms"].as_f64().unwrap_or(9999.0) < 500.0);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_settings_pages_shots_and_live_xtest_interaction() {
    let disp_n = free_display_in_slice();
    let disp = format!(":{disp_n}");
    let _xvfb = spawn_xvfb(disp_n);

    let (tmp, cfg, data, rt, sock) = setup_sandbox("xtest");
    let bin = env!("CARGO_BIN_EXE_nfua-settings-rs");

    // 1. Verify all major 200% HiDPI page renders via --shot (Dark + Light)
    for (flag, val, fname) in [
        ("--page", "home", "home.png"),
        ("--page", "background", "bg.png"),
        ("--page", "colours", "colours.png"),
        ("--page", "themes-icons", "themes.png"),
        ("--page", "update", "update.png"),
        ("--page", "about", "about.png"),
        ("--classic-system", "", "classic.png"),
    ] {
        let out = tmp.join(fname);
        let mut cmd = Command::new(bin);
        cmd.arg(flag);
        if !val.is_empty() {
            cmd.arg(val);
        }
        cmd.args(["--shot", &out.display().to_string()])
            .env("DISPLAY", &disp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &cfg)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_RUNTIME_DIR", &rt)
            .env("QT_SCREEN_SCALE_FACTORS", "2")
            .env("NFUA_SCALE_FACTOR", "2")
            .env("NFUA_SETTINGS_DRY_RUN", "1");
        let o = cmd.output().expect("run settings shot");
        assert!(
            o.status.success(),
            "failed {fname}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(
            out.is_file() && fs::metadata(&out).unwrap().len() > 8000,
            "{fname} missing or too small"
        );
    }

    // 2. Live interactive X11 xtest + IPC verification!
    let mut app_guard = ProcGuard {
        child: Some(
            Command::new("prlimit")
                .args(["--core=1:1", bin, "--page", "home"])
                .env("DISPLAY", &disp)
                .env("HOME", &tmp)
                .env("XDG_CONFIG_HOME", &cfg)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_RUNTIME_DIR", &rt)
                .env("NFUA_SETTINGS_SERVER", &sock)
                .env("QT_SCREEN_SCALE_FACTORS", "2")
                .env("NFUA_SCALE_FACTOR", "2")
                .env("NFUA_SETTINGS_DRY_RUN", "1")
                .env_remove("NFUA_SHELL_UI_STYLE")
                .env_remove("NFUA_SHELL_THEME_FILE")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn live nfua-settings-rs"),
        ),
        disp_n: None,
    };

    let t0 = Instant::now();
    while !sock.exists() && t0.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "IPC socket never appeared");
    assert_eq!(ask_sock(&sock, "PING"), "PONG");

    // Verify running STATUS reports page == "home"
    let st_raw = ask_sock(&sock, "STATUS");
    let st_j: Value = serde_json::from_str(&st_raw).expect("status json");
    assert_eq!(st_j["running"], true);
    assert_eq!(st_j["page"], "home");

    // Send real X11 xtest click on Personalisation tile (4th tile in 5-col grid @ 200% scale)!
    // Window sits at (80, 60), width=2260, height=1600.
    // 5-col stacked tiles: tile_w=424, gap=24 => total_w=2216, x0=22.
    // Tile 3 (Personalisation): x = 22 + 3*(424+24) = 1366..1790, y ~ 340..632.
    // Root click coord: (80 + 1580, 60 + 460) = (1660, 520).
    let (conn, screen_num) = RustConnection::connect(Some(&disp)).expect("x11 connect");
    let root = conn.setup().roots[screen_num].root;
    let _ = xtest::fake_input(&conn, 6, 0, 0, root, 1660, 520, 0); // MotionNotify
    let _ = xtest::fake_input(&conn, 4, 1, 0, root, 1660, 520, 0); // ButtonPress 1
    let _ = xtest::fake_input(&conn, 5, 1, 0, root, 1660, 520, 0); // ButtonRelease 1
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(120));

    let st_after = ask_sock(&sock, "STATUS");
    let st_aj: Value = serde_json::from_str(&st_after).expect("status json after click");
    assert_eq!(
        st_aj["page"], "background",
        "xtest click on Personalisation tile should navigate to background, got: {st_after}"
    );

    // Switch via IPC to colours & verify live SET hook + GET hook
    assert_eq!(ask_sock(&sock, "PAGE\tcolours"), "OK");
    let st_col: Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_col["page"], "colours");
    assert!(ask_sock(&sock, r#"SET icon_style "sharp""#).starts_with("OK"));
    assert_eq!(ask_sock(&sock, "GET icon_style"), r#"OK "sharp""#);
    assert_eq!(ask_sock(&sock, r#"SET ui_style "modern""#), r#"OK "modern""#);
    assert_eq!(ask_sock(&sock, "GET ui_style"), r#"OK "modern""#);
    assert_eq!(ask_sock(&sock, r#"SET modern_palette "velvet_abyss""#), r#"OK "velvet_abyss""#);
    assert_eq!(ask_sock(&sock, "GET modern_palette"), r#"OK "velvet_abyss""#);
    let live_th: Value = serde_json::from_str(
        &fs::read_to_string(cfg.join("nfua/shell/theme.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(live_th["ui_style"], "modern");
    assert_eq!(live_th["modern_palette"], "velvet_abyss");
    assert_eq!(live_th["shell"], "dark");
    assert_eq!(live_th["apps"], "dark");
    assert_eq!(live_th["accent"], "#0078d7");

    // Click sidebar "Home" row via real X11 xtest (at 200%: x=80+160=240, y=60+(32+10+22)*2=188)
    let _ = xtest::fake_input(&conn, 6, 0, 0, root, 240, 188, 0);
    let _ = xtest::fake_input(&conn, 4, 1, 0, root, 240, 188, 0);
    let _ = xtest::fake_input(&conn, 5, 1, 0, root, 240, 188, 0);
    let _ = conn.flush();
    std::thread::sleep(Duration::from_millis(120));
    let st_home: Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_home["page"], "home", "clicking sidebar Home row should return to home");

    // Switch via IPC to update & classic-system
    assert_eq!(ask_sock(&sock, "PAGE\tupdate"), "OK");
    let st_up: Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_up["page"], "update");
    assert_eq!(ask_sock(&sock, "PAGE\tsystem-classic"), "OK");
    let st_cs: Value = serde_json::from_str(&ask_sock(&sock, "STATUS")).unwrap();
    assert_eq!(st_cs["page"], "system-classic");

    // Cleanly quit via IPC and verify window geometry saved
    assert_eq!(ask_sock(&sock, "QUIT"), "OK");
    if let Some(mut c) = app_guard.child.take() {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = c.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = c.kill();
        let _ = c.wait();
    }
    assert!(
        cfg.join("nfua/settings/windows.json").is_file(),
        "WindowGeomStore should persist windows.json on clean close"
    );

    let _ = fs::remove_dir_all(&tmp);
}
