//! Comprehensive fenced integration + live X11 XTest suite for `nfua-backup-rs`.
//!
//! Safety guarantees:
//! - Every test creates its own temp directory under `/tmp/nfua-rust-lab-backup-test-*`
//!   and sets `NFUA_BACKUP_TEST=1` + `NFUA_BACKUP_FENCE=<sandbox_root>`.
//! - Never touches real user home, real backups, real external drives, real keyring, or `:0`.
//! - Live X11 GUI test uses private `Xvfb :456` (within assigned slice `:455..:459`) with
//!   `prlimit --core=1:1` and RAII `Drop` cleanup.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{self as unix_fs, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_nfua-backup-rs")
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    usb: PathBuf,
    dev: PathBuf,
    rdev: PathBuf,
    mountinfo: PathBuf,
    run_dir: PathBuf,
    log_file: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let root_raw = std::env::temp_dir().join(format!(
            "nfua-rust-lab-backup-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root_raw);
        fs::create_dir_all(&root_raw).expect("create sandbox root");
        let root = fs::canonicalize(&root_raw).expect("canonicalize sandbox");
        let home = root.join("home").join("jdoe");
        let usb = root.join("media").join("jdoe").join("STICK");
        let dev = root.join("dev").join("sdz1");
        let rdev = root.join("dev").join("rootdisk");
        let run_dir = root.join("run");
        let log_file = root.join("calls.log");

        for d in [
            home.clone(),
            usb.clone(),
            root.join("dev").join("by-uuid"),
            root.join("dev").join("by-label"),
            root.join("bin"),
            root.join("sys"),
            run_dir.clone(),
        ] {
            fs::create_dir_all(&d).expect("create sandbox subdir");
        }
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).ok();

        fs::write(&dev, "").expect("write fake dev");
        fs::write(&rdev, "").expect("write fake rootdisk");
        unix_fs::symlink(&dev, root.join("dev").join("by-uuid").join("0A1B-2C3D")).unwrap();
        unix_fs::symlink(&dev, root.join("dev").join("by-label").join("STICK")).unwrap();

        for name in ["systemctl", "notify-send"] {
            let p = root.join("bin").join(name);
            fs::write(
                &p,
                format!("#!/bin/sh\necho \"{name} $*\" >> \"{}\"\nexit 0\n", log_file.display()),
            )
            .unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Sample home files
        write_file(&home.join("Documents/report.txt"), "quarterly numbers\n");
        write_file(&home.join("Documents/notes/todo.md"), "- milk\n");
        write_file(&home.join("Documents/big.bin"), &"x".repeat(65_536));
        write_file(&home.join(".config/nfua/taskbar/settings.json"), "{\"size\": 40}\n");
        write_file(&home.join(".bashrc"), "alias ll='ls -l'\n");
        // Excluded junk
        write_file(&home.join(".cache/junk"), "junk");
        write_file(&home.join("Documents/proj/node_modules/dep.js"), "dep");

        let shell_cfg = home.join(".config/nfua/shell");
        write_file(
            &shell_cfg.join("theme.json"),
            "{\"apps\":\"dark\",\"shell\":\"dark\",\"accent\":\"#0078d7\"}\n",
        );
        write_file(&shell_cfg.join("fonts.json"), "{\"smoothing\":\"off\"}\n");

        let mountinfo = root.join("mountinfo");
        let sb = Self {
            root,
            home,
            usb,
            dev,
            rdev,
            mountinfo,
            run_dir,
            log_file,
        };
        sb.set_mounted(true, None);
        sb
    }

    fn set_mounted(&self, mounted: bool, alt_mount: Option<&Path>) {
        let mut lines = vec![format!(
            "20 1 8:1 / / rw,relatime shared:1 - ext4 {} rw",
            self.rdev.display()
        )];
        if mounted {
            let mp = alt_mount.unwrap_or(&self.usb);
            lines.push(format!(
                "40 20 8:33 / {} rw,relatime shared:9 - ext4 {} rw",
                mp.display(),
                self.dev.display()
            ));
        }
        fs::write(&self.mountinfo, format!("{}\n", lines.join("\n"))).unwrap();
    }

    fn base_env(&self) -> HashMap<String, String> {
        let mut e = HashMap::new();
        e.insert(
            "PATH".into(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        );
        e.insert("HOME".into(), self.home.to_string_lossy().into());
        e.insert("USER".into(), "jdoe".into());
        e.insert(
            "XDG_CONFIG_HOME".into(),
            self.home.join(".config").to_string_lossy().into(),
        );
        e.insert(
            "XDG_STATE_HOME".into(),
            self.home.join(".local/state").to_string_lossy().into(),
        );
        e.insert(
            "XDG_DATA_HOME".into(),
            self.home.join(".local/share").to_string_lossy().into(),
        );
        e.insert(
            "XDG_CACHE_HOME".into(),
            self.home.join(".cache").to_string_lossy().into(),
        );
        e.insert("XDG_RUNTIME_DIR".into(), self.run_dir.to_string_lossy().into());
        e.insert("QT_NO_XDG_DESKTOP_PORTAL".into(), "1".into());
        e.insert("NFUA_BACKUP_TEST".into(), "1".into());
        e.insert("NFUA_BACKUP_FENCE".into(), self.root.to_string_lossy().into());
        e.insert("NFUA_BACKUP_HOST".into(), "testpc".into());
        e.insert(
            "NFUA_BACKUP_MOUNTINFO".into(),
            self.mountinfo.to_string_lossy().into(),
        );
        e.insert(
            "NFUA_BACKUP_BYUUID".into(),
            self.root.join("dev/by-uuid").to_string_lossy().into(),
        );
        e.insert(
            "NFUA_BACKUP_BYLABEL".into(),
            self.root.join("dev/by-label").to_string_lossy().into(),
        );
        e.insert(
            "NFUA_BACKUP_SYSTEMCTL".into(),
            self.root.join("bin/systemctl").to_string_lossy().into(),
        );
        e.insert(
            "NFUA_BACKUP_NOTIFY".into(),
            self.root.join("bin/notify-send").to_string_lossy().into(),
        );
        e.insert("NFUA_BACKUP_GAMEMODE".into(), "off".into());
        e.insert("NFUA_BACKUP_POWER_PROFILE".into(), "balanced".into());
        e.insert(
            "NFUA_BACKUP_SYSFS".into(),
            self.root.join("sys").to_string_lossy().into(),
        );
        e.insert("TMPDIR".into(), self.root.to_string_lossy().into());
        e
    }

    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut env = self.base_env();
        for &(k, v) in extra {
            if v.is_empty() && k == "NFUA_BACKUP_FENCE" {
                env.remove(k);
            } else {
                env.insert(k.to_string(), v.to_string());
            }
        }
        Command::new(bin_path())
            .args(args)
            .env_clear()
            .envs(&env)
            .output()
            .expect("spawn nfua-backup-rs")
    }

    fn run_json(&self, args: &[&str], extra: &[(&str, &str)]) -> (i32, Value) {
        let out = self.run(args, extra);
        let code = out.status.code().unwrap_or(-1);
        let text = String::from_utf8_lossy(&out.stdout);
        let val: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
            panic!(
                "invalid json for {args:?} (rc={code}): {e}\nstdout={text}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (code, val)
    }

    fn calls(&self) -> String {
        fs::read_to_string(&self.log_file).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_file(p: &Path, text: &str) {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, text).unwrap();
}

struct XvfbGuard {
    disp: String,
    child: Child,
}

impl XvfbGuard {
    fn start(num: u32) -> Self {
        let disp = format!(":{num}");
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
        // Wait for display socket
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if RustConnection::connect(Some(&disp)).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        Self { disp, child }
    }
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn test_cli_help_version_keys_status() {
    let sb = Sandbox::new("cli");

    let out = sb.run(&["--help"], &[]);
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--run"));
    assert!(help.contains("--standalone"));

    let out = sb.run(&["--version"], &[]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "nfua-backup 0.1.0");

    let out = sb.run(&["--keys"], &[]);
    assert!(out.status.success());
    let keys_md = String::from_utf8_lossy(&out.stdout);
    assert!(keys_md.contains("keep_last"));
    assert!(keys_md.contains("schedule_time"));

    let (rc, keys_json) = sb.run_json(&["--keys", "--json"], &[]);
    assert_eq!(rc, 0);
    assert!(keys_json.get("target").is_some());
    assert!(keys_json.get("theme").is_some());

    let (rc, st) = sb.run_json(&["--status"], &[]);
    assert_eq!(rc, 0);
    assert_eq!(st.get("visible").and_then(Value::as_bool), Some(false));
    assert_eq!(st.get("theme").and_then(Value::as_str), Some("dark"));
}

#[test]
fn test_safety_gate_blocks_mutations_allows_reads() {
    let sb = Sandbox::new("gate");
    let usb = sb.usb.to_string_lossy().to_string();

    // First set target cleanly outside gate so read commands have something to inspect
    let (rc, res) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);
    assert_eq!(res["done"], true);

    for (var, val) in [("CLAUDECODE", "1"), ("NFUA_BACKUP_READONLY", "1")] {
        let gate_env = [(var, val)];

        // Mutations MUST be refused
        let (rc, r) = sb.run_json(&["--target", &usb], &gate_env);
        assert_eq!(rc, 1);
        assert_eq!(r["done"], false);

        let (rc, r) = sb.run_json(&["--run"], &gate_env);
        assert_eq!(rc, 1);
        assert_eq!(r["done"], false);

        let (rc, r) = sb.run_json(&["--restore", "latest", "--yes"], &gate_env);
        assert_eq!(rc, 1);
        assert_eq!(r["done"], false);

        let (rc, r) = sb.run_json(&["--delete", "latest", "--yes"], &gate_env);
        assert_eq!(rc, 1);
        assert_eq!(r["done"], false);

        let (rc, r) = sb.run_json(&["--cancel"], &gate_env);
        assert_eq!(rc, 1);
        assert_eq!(r["done"], false);

        let out = sb.run(&["--set", "schedule=daily"], &gate_env);
        assert_eq!(out.status.code(), Some(1));

        // Read-only commands MUST succeed
        let (rc, list) = sb.run_json(&["--list", "--json"], &gate_env);
        assert_eq!(rc, 0);
        assert!(list["gate"].is_string());

        let (rc, plan) = sb.run_json(&["--plan", "backup"], &gate_env);
        assert_eq!(rc, 0);
        assert_eq!(plan["would_run"], true);

        let (rc, _st) = sb.run_json(&["--status"], &gate_env);
        assert_eq!(rc, 0);
    }
}

#[test]
fn test_harness_fence_blocks_without_fence() {
    let sb = Sandbox::new("fence");
    let usb = sb.usb.to_string_lossy().to_string();
    let (rc, res) = sb.run_json(&["--target", &usb], &[("NFUA_BACKUP_FENCE", "")]);
    assert_eq!(rc, 1);
    assert_eq!(res["done"], false);
    assert!(res["why"]
        .as_str()
        .unwrap_or("")
        .contains("NFUA_BACKUP_FENCE"));
}

#[test]
fn test_full_backup_incremental_restore_conflicts_and_delete() {
    let sb = Sandbox::new("full");
    let usb = sb.usb.to_string_lossy().to_string();

    let (rc, t) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);
    assert_eq!(t["drive"]["uuid"], "0A1B-2C3D");
    assert_eq!(t["drive"]["label"], "STICK");

    // Dry-run plan
    let (rc, plan) = sb.run_json(&["--plan", "backup"], &[]);
    assert_eq!(rc, 0);
    assert_eq!(plan["would_run"], true);
    assert!(plan["files"].as_u64().unwrap() >= 5);

    // Run backup #1
    let (rc, r1) = sb.run_json(&["--run"], &[]);
    assert_eq!(rc, 0, "backup #1 failed: {r1}");
    assert_eq!(r1["done"], true);
    assert_eq!(r1["mode"], "linked");
    let v1 = r1["name"].as_str().unwrap().to_string();

    let set_dir = sb.usb.join("NFUA Backup/jdoe-testpc");
    let v1_dir = set_dir.join(&v1);
    assert!(v1_dir.join("manifest.json").is_file());
    assert!(v1_dir.join("home/Documents/report.txt").is_file());
    assert!(v1_dir.join("home/.config/nfua/taskbar/settings.json").is_file());
    // Standard excludes respected
    assert!(!v1_dir.join("home/.cache/junk").exists());
    assert!(!v1_dir.join("home/Documents/proj/node_modules/dep.js").exists());

    // Modify report.txt, keep big.bin untouched, run backup #2
    thread::sleep(Duration::from_secs(1));
    write_file(&sb.home.join("Documents/report.txt"), "quarterly numbers v2\n");
    let (rc, r2) = sb.run_json(&["--run"], &[]);
    assert_eq!(rc, 0, "backup #2 failed: {r2}");
    let v2 = r2["name"].as_str().unwrap().to_string();
    assert_ne!(v1, v2);

    // Verify hard-link sharing on unchanged big.bin
    let m1 = fs::metadata(v1_dir.join("home/Documents/big.bin")).unwrap();
    let m2 = fs::metadata(set_dir.join(&v2).join("home/Documents/big.bin")).unwrap();
    assert_eq!(m1.ino(), m2.ino(), "unchanged file must be hard-linked");
    assert!(m2.nlink() >= 2);

    // List with sizes
    let (rc, listed) = sb.run_json(&["--list", "--json", "--sizes"], &[]);
    assert_eq!(rc, 0);
    let versions = listed["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert!(versions[0]["own_bytes"].as_u64().unwrap() < versions[0]["all_bytes"].as_u64().unwrap());

    // Restore without --yes MUST refuse
    let (rc, no_yes) = sb.run_json(&["--restore", &v1], &[]);
    assert_eq!(rc, 1);
    assert_eq!(no_yes["done"], false);

    // Plan restore
    let (rc, rplan) = sb.run_json(
        &[
            "--plan",
            "restore",
            &v1,
            "--item",
            "home/Documents/report.txt",
            "--conflict",
            "keep_both",
        ],
        &[],
    );
    assert_eq!(rc, 0);
    assert_eq!(rplan["both"], 1);

    // Restore v1 report.txt with keep_both -> leaves v2 in place & creates "(restored ...)"
    let (rc, rr) = sb.run_json(
        &[
            "--restore",
            &v1,
            "--item",
            "home/Documents/report.txt",
            "--conflict",
            "keep_both",
            "--yes",
        ],
        &[],
    );
    assert_eq!(rc, 0, "restore keep_both failed: {rr}");
    assert_eq!(rr["both"], 1);
    assert_eq!(
        fs::read_to_string(sb.home.join("Documents/report.txt")).unwrap(),
        "quarterly numbers v2\n"
    );
    let has_both = fs::read_dir(sb.home.join("Documents"))
        .unwrap()
        .flatten()
        .any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("report (restored ") && n.ends_with(").txt")
        });
    assert!(has_both, "keep_both restored copy should exist");

    // Restore v1 report.txt with replace -> overwrites report.txt back to v1 content
    let (rc, rr2) = sb.run_json(
        &[
            "--restore",
            &v1,
            "--item",
            "home/Documents/report.txt",
            "--conflict",
            "replace",
            "--yes",
        ],
        &[],
    );
    assert_eq!(rc, 0);
    assert_eq!(rr2["replaced"], 1);
    assert_eq!(
        fs::read_to_string(sb.home.join("Documents/report.txt")).unwrap(),
        "quarterly numbers\n"
    );

    // Restore to custom folder
    let out_dir = sb.root.join("restored_out");
    fs::create_dir_all(&out_dir).unwrap();
    let (rc, rr3) = sb.run_json(
        &[
            "--restore",
            &v1,
            "--item",
            "home/Documents/report.txt",
            "--to",
            out_dir.to_str().unwrap(),
            "--yes",
        ],
        &[],
    );
    assert_eq!(rc, 0);
    assert_eq!(rr3["new"], 1);
    assert_eq!(
        fs::read_to_string(out_dir.join("home/Documents/report.txt")).unwrap(),
        "quarterly numbers\n"
    );

    // Delete v1
    let (rc, del) = sb.run_json(&["--delete", &v1, "--yes"], &[]);
    assert_eq!(rc, 0);
    assert_eq!(del["deleted"], v1);
    assert!(!v1_dir.exists());
    assert!(set_dir.join(&v2).is_dir());
}

#[test]
fn test_drive_disconnect_and_uuid_rediscovery() {
    let sb = Sandbox::new("drive");
    let usb = sb.usb.to_string_lossy().to_string();
    let (rc, _) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);

    // Unmount USB -> target missing
    sb.set_mounted(false, None);
    let (rc, list) = sb.run_json(&["--list", "--json"], &[]);
    assert_eq!(rc, 0);
    assert!(list["target_now"].is_null());
    assert!(list["target_missing"]
        .as_str()
        .unwrap_or("")
        .contains("not connected"));

    // Remount same UUID at a new mount path -> rediscovered!
    let alt = sb.root.join("media/jdoe/STICK2");
    fs::create_dir_all(&alt).unwrap();
    sb.set_mounted(true, Some(&alt));
    let (rc, list2) = sb.run_json(&["--list", "--json"], &[]);
    assert_eq!(rc, 0);
    assert_eq!(
        list2["target_now"].as_str(),
        Some(alt.to_string_lossy().as_ref())
    );
}

#[test]
fn test_wait_conditions_and_anyway() {
    let sb = Sandbox::new("waits");
    let usb = sb.usb.to_string_lossy().to_string();
    let (rc, _) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);

    // Game Mode blocks manual run
    let (rc, r) = sb.run_json(&["--run"], &[("NFUA_BACKUP_GAMEMODE", "on")]);
    assert_eq!(rc, 1);
    assert_eq!(r["done"], false);
    assert_eq!(r["waiting"][0], "Game Mode is on");

    // --anyway overrides wait
    let (rc, r2) = sb.run_json(&["--run", "--anyway"], &[("NFUA_BACKUP_GAMEMODE", "on")]);
    assert_eq!(rc, 0);
    assert_eq!(r2["done"], true);

    // Low battery + power-saver reported in waits
    let batt = sb.root.join("sys/BAT0");
    write_file(&batt.join("type"), "Battery\n");
    write_file(&batt.join("status"), "Discharging\n");
    write_file(&batt.join("capacity"), "15\n");
    let (rc, list) = sb.run_json(
        &["--list", "--json"],
        &[("NFUA_BACKUP_POWER_PROFILE", "power-saver")],
    );
    assert_eq!(rc, 0);
    let waits = list["waits"].as_array().unwrap();
    assert!(waits.iter().any(|w| w.as_str() == Some("power saving is on")));
    assert!(waits
        .iter()
        .any(|w| w.as_str() == Some("the battery is low (15%)")));
}

#[test]
fn test_schedule_dropin_and_systemctl_standin() {
    let sb = Sandbox::new("sched");
    let out = sb.run(&["--set", "schedule=daily", "schedule_time=21:15"], &[]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let conf = sb
        .home
        .join(".config/systemd/user/nfua-backup.timer.d/schedule.conf");
    let body = fs::read_to_string(&conf).expect("schedule.conf created");
    assert!(body.contains("OnCalendar=*-*-* 21:15:00"));
    let calls = sb.calls();
    assert!(calls.contains("systemctl --user enable --now nfua-backup.timer"));

    let out2 = sb.run(&["--set", "schedule=off"], &[]);
    assert!(out2.status.success());
    assert!(!conf.exists(), "schedule.conf removed when schedule=off");
}

#[test]
fn test_live_x11_gui_navigation_ipc_and_geom_zero_drift() {
    let sb = Sandbox::new("x11gui");
    let usb = sb.usb.to_string_lossy().to_string();
    let (rc, _) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);
    let (rc, _) = sb.run_json(&["--run"], &[]);
    assert_eq!(rc, 0);

    let xvfb = XvfbGuard::start(456);
    let mut env = sb.base_env();
    env.insert("DISPLAY".into(), xvfb.disp.clone());
    env.insert("NFUA_SCALE_FACTOR".into(), "2".into());
    env.insert("NFUA_SHELL_THEME".into(), "dark:dark".into());

    // Set Xft.dpi = 192
    let _ = Command::new("xrdb")
        .arg("-merge")
        .env("DISPLAY", &xvfb.disp)
        .stdin(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            if let Some(ref mut sin) = c.stdin {
                let _ = sin.write_all(b"Xft.dpi: 192\n");
            }
            c.wait()
        });

    // Launch live GUI instance (single-instance socket enabled!)
    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(ref mut c) = self.0 {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let mut app_guard = ChildGuard(Some(
        Command::new("prlimit")
            .args(["--core=1:1", bin_path()])
            .env_clear()
            .envs(&env)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn nfua-backup-rs GUI"),
    ));

    let sock = sb.run_dir.join(format!(
        "nfua-backup-{}-456.sock",
        nfua_common_rs::paths::real_uid()
    ));
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut ready = false;
    while Instant::now() < deadline {
        if let AskResult::Reply(r) = ipc::ask(&sock, "PING", Duration::from_millis(400)) {
            if r == "OK" {
                ready = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(ready, "GUI IPC socket did not respond PING -> OK");

    // Check initial STATUS
    let AskResult::Reply(st_raw) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS failed");
    };
    let st: Value = serde_json::from_str(&st_raw).unwrap();
    assert_eq!(st["visible"], true);
    assert_eq!(st["page"], "home");
    assert_eq!(st["painted"], true);

    // Find mapped window origin on Xvfb and send real XTest clicks to each sidebar page!
    let (conn, screen_num) = RustConnection::connect(Some(&xvfb.disp)).unwrap();
    let root = conn.setup().roots[screen_num].root;
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    let win = *tree.children.last().expect("mapped app window");
    let geom = conn.get_geometry(win).unwrap().reply().unwrap();
    assert_eq!(geom.width, 1800, "200% HiDPI width = 900 * 2");
    assert_eq!(geom.height, 1280, "200% HiDPI height = 640 * 2");

    // Click each nav item in sidebar at 200% HiDPI:
    // menubar = 48px, top pad = 20px, item height = 60px -> centers at y = 98, 158, 218, 278, 338
    let nav_clicks = [
        (1, "what", 158),
        (2, "schedule", 218),
        (3, "restore", 278),
        (4, "versions", 338),
        (0, "home", 98),
    ];
    for &(_idx, expected_page, rel_y) in &nav_clicks {
        let sx = geom.x + 160;
        let sy = geom.y + rel_y;
        conn.xtest_fake_input(6, 0, 0, root, sx, sy, 0).unwrap(); // MotionNotify
        conn.xtest_fake_input(4, 1, 0, root, 0, 0, 0).unwrap(); // ButtonPress 1
        conn.xtest_fake_input(5, 1, 0, root, 0, 0, 0).unwrap(); // ButtonRelease 1
        conn.flush().unwrap();
        thread::sleep(Duration::from_millis(80));

        let AskResult::Reply(sr) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
            panic!("STATUS after click {expected_page} failed");
        };
        let sv: Value = serde_json::from_str(&sr).unwrap();
        assert_eq!(
            sv["page"].as_str(),
            Some(expected_page),
            "XTest click should navigate to {expected_page}"
        );
    }

    // IPC SHOW\tschedule
    assert_eq!(
        ipc::ask(&sock, "SHOW\tschedule", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let AskResult::Reply(sr) = ipc::ask(&sock, "STATUS", Duration::from_secs(2)) else {
        panic!("STATUS after SHOW failed");
    };
    let sv: Value = serde_json::from_str(&sr).unwrap();
    assert_eq!(sv["page"], "schedule");

    // Clean QUIT via IPC
    assert_eq!(
        ipc::ask(&sock, "QUIT", Duration::from_secs(2)),
        AskResult::Reply("OK".into())
    );
    let status = app_guard.0.take().unwrap().wait().expect("wait app exit");
    assert!(status.success(), "GUI exited with {status:?}");

    // Verify zero-drift window geometry saved to windows.json
    let wjson = sb.home.join(".config/nfua/nfua-backup/windows.json");
    assert!(wjson.is_file(), "windows.json should be saved on exit");
    let wg: Value = serde_json::from_str(&fs::read_to_string(&wjson).unwrap()).unwrap();
    assert_eq!(wg["main"]["px"]["w"], 1800);
    assert_eq!(wg["main"]["px"]["h"], 1280);

    // Verify --standalone --shot renders cleanly without touching single-instance lock
    let shot = sb.root.join("standalone_test.png");
    let out = Command::new("prlimit")
        .args([
            "--core=1:1",
            bin_path(),
            "--standalone",
            "--theme",
            "light",
            "--shot",
            shot.to_str().unwrap(),
        ])
        .env_clear()
        .envs(&env)
        .output()
        .expect("run --standalone --shot");
    assert!(out.status.success());
    assert!(fs::metadata(&shot).unwrap().len() > 10_000);
}
