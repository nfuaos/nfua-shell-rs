//! Contract tests for `nfua-edge-grab-rs` CLI, settings, scale/EDID resolution, and display wait.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nfua-edge-grab-rs")
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let p = std::env::temp_dir().join(format!(
        "nfua-rust-lab-eg-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&p).expect("create temp dir");
    p
}

#[test]
fn test_cli_help_version_keys_status_and_settings_roundtrip() {
    let w = temp_dir("cli");
    let cfg = w.join("cfg");
    let home = w.join("home");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&home).unwrap();

    // --help
    let out = Command::new(bin()).arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--status"));
    assert!(help.contains("--standalone"));

    // --version
    let out = Command::new(bin()).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("nfua-edge-grab-rs"));

    // --keys
    let out = Command::new(bin()).arg("--keys").output().unwrap();
    assert!(out.status.success());
    let keys: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
    assert!(keys.contains(&"keep_size_on_compositor_switch".to_string()));
    assert!(keys.contains(&"no_invisible_borders".to_string()));

    // --get default (true)
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .args(["--get", "keep_size_on_compositor_switch"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");

    // --set false -> --get returns false
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .args(["--set", "no_invisible_borders", "false"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "false");

    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .args(["--get", "no_invisible_borders"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "false");

    // --status JSON contract
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("DISPLAY", ":470")
        .env("EDGE_GRAB_SCALE", "2")
        .arg("--status")
        .output()
        .unwrap();
    assert!(out.status.success());
    let st: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["unit"], "nfua-edge-grab");
    assert_eq!(st["display"], ":470");
    assert_eq!(st["frame_px"], 13);
    assert_eq!(st["corner_px"], 24);
    assert_eq!(st["outline_px"], 8);
    assert_eq!(st["settings"]["no_invisible_borders"], false);
    assert_eq!(st["settings"]["keep_size_on_compositor_switch"], true);

    let _ = fs::remove_dir_all(&w);
}

#[test]
fn test_display_wait_fatal_and_retry_exit_codes() {
    let w = temp_dir("xwait");
    let cfg = w.join("cfg");
    let home = w.join("home");
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&home).unwrap();

    // 1. No DISPLAY -> exit 75 immediately
    let t0 = Instant::now();
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("NFUA_DISPLAY_WAIT", "5")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    assert!(t0.elapsed().as_millis() < 500);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no DISPLAY"), "stderr: {err}");

    // 2. NFUA_HARNESS set with display < :100 -> exit 75 immediately
    let t0 = Instant::now();
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("DISPLAY", ":42")
        .env("NFUA_HARNESS", "test")
        .env("NFUA_DISPLAY_WAIT", "5")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    assert!(t0.elapsed().as_millis() < 500);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("a test never connects to :42"), "stderr: {err}");

    // 3. Dead display with 0 retries -> exit 75 with single line
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("DISPLAY", ":995")
        .env("NFUA_DISPLAY_WAIT", "0.2")
        .env("NFUA_EDGE_GRAB_DISPLAY_TRIES", "0")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("edge-grab: no X display :995 after 0.2 s") && err.contains("exit 75"),
        "stderr: {err}"
    );
    assert_eq!(err.lines().count(), 1);

    // 4. Dead display with 1 retry -> 2 tries then exit 0
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("DISPLAY", ":995")
        .env("NFUA_DISPLAY_WAIT", "0.1")
        .env("NFUA_EDGE_GRAB_DISPLAY_TRIES", "1")
        .env("NFUA_EDGE_GRAB_DISPLAY_PAUSE", "0.05")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("try 2 of 2 in 0.05 s"), "stderr: {err}");
    assert!(err.contains("2 tries in a row, giving up"), "stderr: {err}");

    let _ = fs::remove_dir_all(&w);
}

#[test]
fn test_scale_file_and_debug_zone_output_before_display() {
    let w = temp_dir("scale");
    let cfg = w.join("cfg");
    let home = w.join("home");
    fs::create_dir_all(cfg.join("nfua/shell")).unwrap();
    fs::create_dir_all(&home).unwrap();

    // No scale file -> defers to screen
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("EDGE_GRAB_DEBUG", "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("taken from the screen"), "stderr: {err}");

    // NFUA_SHELL_SCALE_DEFAULT=1.5 -> scale 1.50: zone 11 px
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("NFUA_SHELL_SCALE_DEFAULT", "1.5")
        .env("EDGE_GRAB_DEBUG", "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("scale 1.50: zone 11 px, inner top 11 px, corner 18 px, outline 6 px"),
        "stderr: {err}"
    );

    // $XDG_CONFIG_HOME/nfua/shell/scale.json -> scale 2.00: zone 13 px
    fs::write(cfg.join("nfua/shell/scale.json"), r#"{"scale": 2}"#).unwrap();
    let out = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("EDGE_GRAB_DEBUG", "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("scale 2.00: zone 13 px, inner top 13 px, corner 24 px, outline 8 px"),
        "stderr: {err}"
    );

    let _ = fs::remove_dir_all(&w);
}
