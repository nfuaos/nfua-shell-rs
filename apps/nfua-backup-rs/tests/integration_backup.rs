//! Comprehensive fenced integration + live X11 XTest suite for `nfua-backup-rs`.
//!
//! Safety guarantees:
//! - Every test creates its own temp directory under `/tmp/nfua-rust-lab-backup-test-*`
//!   and sets `NFUA_BACKUP_TEST=1` + `NFUA_BACKUP_FENCE=<sandbox_root>`.
//! - Never touches real user home, real backups, real external drives, real keyring, or `:0`.
//! - Live X11 GUI test uses private `Xvfb :456` (or `$NFUA_BACKUP_TEST_DISPLAY`, never below
//!   `:100`) with `prlimit --core=1:1` and RAII `Drop` cleanup.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{self as unix_fs, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::agent_gate::READONLY_VAR;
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
        // SIGTERM to this exact server (its own PID), SIGKILL only if it ignores it.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Hidden display for the live GUI test (`NFUA_BACKUP_TEST_DISPLAY`, default 456).
fn test_display() -> u32 {
    std::env::var("NFUA_BACKUP_TEST_DISPLAY")
        .or_else(|_| std::env::var("NFUA_BACKUP_TEST_XVFB"))
        .ok()
        .and_then(|v| v.trim_start_matches(':').parse().ok())
        .filter(|n| *n >= 100)
        .unwrap_or(456)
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

    for (var, val) in [(READONLY_VAR, "1"), ("NFUA_BACKUP_READONLY", "1")] {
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

        // Non-schedule/target/kind keys must ALSO be refused by the automation gate
        let out2 = sb.run(&["--set", "excludes=[]"], &gate_env);
        assert_eq!(out2.status.code(), Some(1));
        let out3 = sb.run(&["--set", "my_files=[]"], &gate_env);
        assert_eq!(out3.status.code(), Some(1));

        // Read-only commands MUST succeed
        let (rc, list) = sb.run_json(&["--list", "--json"], &gate_env);
        assert_eq!(rc, 0);
        assert!(list["gate"].is_string());

        let (rc, plan) = sb.run_json(&["--plan", "backup"], &gate_env);
        assert_eq!(rc, 0);
        assert_eq!(plan["would_run"], true);
        // Planning counts files without writing anything (no scratch folder either).
        assert!(plan["files"].as_u64().unwrap_or(0) >= 5, "{plan}");
        assert!(
            !sb.run_dir.join("backup").exists(),
            "planning must not create a scratch folder"
        );

        // Exporting a profile writes a file: refused.
        let out_profile = sb.root.join("read-only-export.json");
        let (rc, r) = sb.run_json(&["--export-profile", out_profile.to_str().unwrap()], &gate_env);
        assert_eq!(rc, 1, "{r}");
        assert_eq!(r["done"], false);
        assert!(!out_profile.exists());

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

/// Every file and folder below `p` with its bytes and permission bits.
fn tree_bytes(p: &Path) -> Vec<(PathBuf, Vec<u8>, u32)> {
    let mut out = Vec::new();
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let path = e.path();
            let m = fs::symlink_metadata(&path).unwrap();
            let bytes = if m.is_dir() {
                stack.push(path.clone());
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            out.push((path, bytes, m.permissions().mode() & 0o7777));
        }
    }
    out.sort();
    out
}

#[test]
fn test_restore_replace_rolls_back_on_failure_and_keeps_undo_copy() {
    let sb = Sandbox::new("rollback");
    let usb = sb.usb.to_string_lossy().to_string();
    let (rc, _) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);
    let (rc, r1) = sb.run_json(&["--run"], &[]);
    assert_eq!(rc, 0, "backup failed: {r1}");
    let v1 = r1["name"].as_str().unwrap().to_string();

    // Change two files after the backup, so a replace restore has real work to undo.
    write_file(&sb.home.join("Documents/report.txt"), "edited after the backup\n");
    write_file(&sb.home.join("Documents/notes/todo.md"), "- bread\n- eggs\n");
    write_file(&sb.home.join("Documents/later.txt"), "made after the backup\n");
    let docs = sb.home.join("Documents");
    let before = tree_bytes(&docs);
    let restore = [
        "--restore",
        &v1,
        "--item",
        "home/Documents",
        "--conflict",
        "replace",
        "--yes",
    ];

    // The second replacement fails: the first one must be put back, exit code is 1.
    let (rc, rr) = sb.run_json(&restore, &[("NFUA_BACKUP_TEST_FAIL_RESTORE_AT", "1")]);
    assert_eq!(rc, 1, "a failed restore must exit non-zero: {rr}");
    assert_eq!(rr["done"], false);
    assert_eq!(rr["rolled_back"], true, "{rr}");
    assert_eq!(rr["rollback_incomplete"], false, "{rr}");
    assert_eq!(tree_bytes(&docs), before, "live files must be byte-identical");
    let undo = PathBuf::from(rr["undo_dir"].as_str().unwrap());
    assert!(undo.starts_with(sb.home.join(".local/state")), "{}", undo.display());
    let journal = fs::read_to_string(undo.join("restore-journal.txt")).unwrap();
    assert!(journal.trim_end().ends_with("rolled-back"), "{journal}");

    // Without the failure the restore lands and keeps the replaced files.
    let (rc, rr) = sb.run_json(&restore, &[]);
    assert_eq!(rc, 0, "{rr}");
    assert_eq!(rr["replaced"], 2, "{rr}");
    assert_eq!(
        fs::read_to_string(docs.join("report.txt")).unwrap(),
        "quarterly numbers\n"
    );
    assert_eq!(
        fs::read_to_string(docs.join("later.txt")).unwrap(),
        "made after the backup\n"
    );
    let undo = PathBuf::from(rr["undo_dir"].as_str().unwrap());
    let kept = undo
        .join("files")
        .join(sb.home.strip_prefix("/").unwrap())
        .join("Documents/report.txt");
    assert_eq!(fs::read_to_string(kept).unwrap(), "edited after the backup\n");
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

    let disp_num = test_display();
    let xvfb = XvfbGuard::start(disp_num);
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
        "nfua-backup-{}-{disp_num}.sock",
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

    // Verify Cozy Warm modern_colors + Modern Rounded & Classic Sharp UI styles render cleanly
    let warm_theme = sb.home.join(".config/nfua/shell/theme.json");
    write_file(
        &warm_theme,
        &serde_json::json!({
            "apps": "light",
            "shell": "light",
            "accent": "#c85a32",
            "ui_style": "modern",
            "active_preset": "warm-cream",
            "modern_colors": {
                "canvas": "#faf5eb",
                "sidebar": "#f2ece1",
                "card": "#fffdf8",
                "card2": "#f7f2e8",
                "hover": "#eae3d8",
                "border": "#ddd4c6",
                "border_strong": "#c4b9a9",
                "text": "#2c241e",
                "muted": "#645549"
            }
        })
        .to_string(),
    );
    let mut env_warm = sb.base_env();
    env_warm.insert("DISPLAY".into(), xvfb.disp.clone());
    env_warm.insert("NFUA_SCALE_FACTOR".into(), "2".into());
    let shot_warm = sb.root.join("cozy_warm_modern.png");
    let out_warm = Command::new("prlimit")
        .args([
            "--core=1:1",
            bin_path(),
            "--standalone",
            "--shot",
            shot_warm.to_str().unwrap(),
        ])
        .env_clear()
        .envs(&env_warm)
        .output()
        .expect("run Cozy Warm --shot");
    assert!(out_warm.status.success());
    assert!(fs::metadata(&shot_warm).unwrap().len() > 10_000);
}

#[test]
fn test_portable_profile_cli_export_inspect_dry_run_gate_and_import() {
    let sb_src = Sandbox::new("prof_src");
    let sb_dst = Sandbox::new("prof_dst");

    // Populate source personality configs in sb_src
    let nfua_src = sb_src.home.join(".config/nfua");
    write_file(
        &nfua_src.join("shell/theme.json"),
        &serde_json::json!({
            "apps": "dark",
            "shell": "dark",
            "accent": "#f59e0b",
            "ui_style": "modern",
            "active_preset": "amber-dusk"
        })
        .to_string(),
    );
    write_file(
        &nfua_src.join("desktop/config.json"),
        &serde_json::json!({
            "wallpaper": {
                "mode": "picture",
                "image": format!("{}/Pictures/home-view.png", sb_src.home.display())
            }
        })
        .to_string(),
    );
    write_file(&nfua_src.join("locale.json"), r#"{"locale":"uk"}"#);
    write_file(
        &nfua_src.join("wm/config.json"),
        r#"{"window_physics":"springs","snap":true}"#,
    );
    // Secret file that must never be exported
    write_file(
        &nfua_src.join("actioncenter/home-assistant.json"),
        r#"{"token":"secret-ha-xyz"}"#,
    );

    // 1. --export-profile
    let bundle = sb_src.root.join("portable-home.nfua-profile.json");
    let (rc, exp) = sb_src.run_json(&["--export-profile", bundle.to_str().unwrap()], &[]);
    assert_eq!(rc, 0, "export failed: {exp}");
    assert_eq!(exp["done"], true);
    assert_eq!(exp["summary"]["theme_name"], "Amber Dusk");
    assert_eq!(exp["summary"]["language_code"], "uk");
    // 4 added above + shell/fonts.json seeded by Sandbox::new
    assert_eq!(exp["summary"]["section_count"], 5);

    let raw_bundle = fs::read_to_string(&bundle).unwrap();
    assert!(raw_bundle.contains("~/Pictures/home-view.png"));
    assert!(!raw_bundle.contains(&format!("{}/", sb_src.home.display())));
    assert!(!raw_bundle.contains("secret-ha-xyz"));

    // 2. --inspect-profile works under both read-only markers
    for (var, val) in [(READONLY_VAR, "1"), ("NFUA_BACKUP_READONLY", "1")] {
        let (rc, insp) = sb_dst.run_json(&["--inspect-profile", bundle.to_str().unwrap()], &[(var, val)]);
        assert_eq!(rc, 0, "inspect failed: {insp}");
        assert_eq!(insp["valid"], true);
        assert_eq!(insp["summary"]["theme_name"], "Amber Dusk");
        assert_eq!(insp["summary"]["language"], "Ukrainian (uk)");

        // 3. --import-profile --dry-run succeeds under gate and touches nothing
        let (rc, dry) = sb_dst.run_json(
            &["--import-profile", bundle.to_str().unwrap(), "--dry-run"],
            &[(var, val)],
        );
        assert_eq!(rc, 0, "dry-run failed: {dry}");
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["valid"], true);
        assert!(!sb_dst.home.join(".config/nfua/locale.json").exists());

        // 4. Live --import-profile MUST be refused under the read-only gate
        let (rc, blocked) = sb_dst.run_json(
            &["--import-profile", bundle.to_str().unwrap()],
            &[(var, val)],
        );
        assert_eq!(rc, 1, "import must be refused under {var}");
        assert_eq!(blocked["done"], false);
        assert!(!sb_dst.home.join(".config/nfua/locale.json").exists());
    }

    // 5. Copy bundle into sb_dst's fence and run real --import-profile
    let dst_bundle = sb_dst.root.join("imported-home.nfua-profile.json");
    fs::copy(&bundle, &dst_bundle).unwrap();
    let (rc, imp) = sb_dst.run_json(&["--import-profile", dst_bundle.to_str().unwrap()], &[]);
    assert_eq!(rc, 0, "import failed: {imp}");
    assert_eq!(imp["done"], true);
    assert_eq!(imp["report"]["applied_count"], 5);
    assert_eq!(
        imp["report"]["backed_up_sections"],
        serde_json::json!(["shell/fonts.json", "shell/theme.json"])
    );
    assert!(sb_dst.home.join(".config/nfua/shell/theme.json.bak").is_file());
    assert!(sb_dst.home.join(".config/nfua/shell/fonts.json.bak").is_file());

    let dst_desktop: Value = serde_json::from_str(
        &fs::read_to_string(sb_dst.home.join(".config/nfua/desktop/config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        dst_desktop["wallpaper"]["image"],
        format!("{}/Pictures/home-view.png", sb_dst.home.display())
    );
    let dst_locale: Value = serde_json::from_str(
        &fs::read_to_string(sb_dst.home.join(".config/nfua/locale.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(dst_locale["locale"], "uk");

    // 6. Path-traversal profile rejected cleanly
    let bad_bundle = sb_dst.root.join("evil.json");
    write_file(
        &bad_bundle,
        &serde_json::json!({
            "schema_version": 1,
            "exported_at": "2026-12-06T00:00:00Z",
            "configs": {
                "../../.ssh/authorized_keys": {"evil": true}
            }
        })
        .to_string(),
    );
    let (rc, bad_imp) = sb_dst.run_json(&["--import-profile", bad_bundle.to_str().unwrap()], &[]);
    assert_eq!(rc, 1);
    assert_eq!(bad_imp["done"], false);
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn write_script(path: &Path, body: &str) {
    write_file(path, body);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn version_dirs(set_dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(set_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with("20"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[test]
fn test_partial_folder_run_never_prunes_and_does_not_count() {
    let Some(real_rsync) = find_on_path("rsync") else {
        return;
    };
    let sb = Sandbox::new("partial");
    let usb = sb.usb.to_string_lossy().to_string();
    let (rc, _) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);
    assert!(sb.run(&["--set", "keep_last=1"], &[]).status.success());

    // Stand-in rsync: copies for real, then reports exit 23 (some files not transferred).
    let partial_rsync = sb.root.join("bin/rsync-partial");
    write_script(
        &partial_rsync,
        &format!(
            "#!/bin/sh\n\"{}\" \"$@\"\nrc=$?\ncase \" $* \" in *\" --dry-run \"*) exit $rc ;; esac\ncase \" $* \" in *\" --info=progress2 \"*) exit 23 ;; esac\nexit $rc\n",
            real_rsync.display()
        ),
    );
    let partial_env = [("NFUA_BACKUP_RSYNC", partial_rsync.to_str().unwrap())];
    let set_dir = sb.usb.join("NFUA Backup/jdoe-testpc");

    let (rc, r1) = sb.run_json(&["--run"], &[]);
    assert_eq!(rc, 0, "complete run failed: {r1}");
    assert_eq!(r1["complete"], true);
    let v1 = r1["name"].as_str().unwrap().to_string();

    // Two partial runs in a row: nothing is pruned, the complete version stays.
    let mut partial_names = Vec::new();
    for _ in 0..2 {
        let (rc, rp) = sb.run_json(&["--run"], &partial_env);
        assert_eq!(rc, 0, "partial run failed: {rp}");
        assert_eq!(rp["complete"], false, "{rp}");
        assert_eq!(rp["status"], "warnings");
        assert_eq!(rp["prune_skipped"], true);
        assert_eq!(rp["pruned"], serde_json::json!([]));
        partial_names.push(rp["name"].as_str().unwrap().to_string());
    }
    let names = version_dirs(&set_dir);
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(names.contains(&v1));
    let man: Value = serde_json::from_str(
        &fs::read_to_string(set_dir.join(&partial_names[0]).join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(man["complete"], false);

    // The next complete run prunes by complete versions only: the older complete one goes
    // (keep_last=1) and the superseded partial ones with it.
    let (rc, r3) = sb.run_json(&["--run"], &[]);
    assert_eq!(rc, 0, "{r3}");
    assert_eq!(r3["complete"], true);
    let v3 = r3["name"].as_str().unwrap().to_string();
    assert_eq!(version_dirs(&set_dir), vec![v3]);
}

#[test]
fn test_encrypted_partial_run_is_tagged_and_never_prunes() {
    let sb = Sandbox::new("restic_partial");
    let usb = sb.usb.to_string_lossy().to_string();
    let log = sb.root.join("restic.log");
    let seen = sb.root.join("restic.password-seen");
    let restic = sb.root.join("bin/restic");
    write_script(
        &restic,
        &format!(
            r#"#!/bin/sh
pwfile=""
if [ "$1" = "--password-file" ]; then pwfile="$2"; shift 2; fi
if [ -n "$pwfile" ]; then cat "$pwfile" > "{seen}"; fi
echo "$*" >> "{log}"
case "$1" in
  version) echo "restic 0.17.3 compiled with go"; exit 0 ;;
  init) mkdir -p "$RESTIC_REPOSITORY" && : > "$RESTIC_REPOSITORY/config"; exit 0 ;;
  snapshots) echo '[]'; exit 0 ;;
  backup)
    echo '{{"message_type":"summary","snapshot_id":"0123abcd","backup_start":"2026-12-06T10:00:00Z","total_files_processed":3}}'
    exit "${{NFUA_STANDIN_RESTIC_RC:-0}}" ;;
  *) exit 0 ;;
esac
"#,
            seen = seen.display(),
            log = log.display()
        ),
    );
    let keyring = sb.root.join("bin/secret-tool");
    write_script(
        &keyring,
        "#!/bin/sh\ncase \"$1\" in\n  lookup) printf '%s' 'correct horse battery staple' ;;\n  store) cat > /dev/null ;;\nesac\nexit 0\n",
    );
    let base = [
        ("NFUA_BACKUP_RESTIC", restic.to_str().unwrap()),
        ("NFUA_BACKUP_SECRET_TOOL", keyring.to_str().unwrap()),
    ];
    let (rc, _) = sb.run_json(&["--target", &usb], &[]);
    assert_eq!(rc, 0);
    let set = sb.run(&["--set", "kind=encrypted"], &base);
    assert!(set.status.success(), "{}", String::from_utf8_lossy(&set.stderr));
    let with_rc = |rc: &'static str| {
        let mut e = base.to_vec();
        e.push(("NFUA_STANDIN_RESTIC_RC", rc));
        e
    };

    // Exit 3: some files could not be read.
    let (rc, r) = sb.run_json(&["--run"], &with_rc("3"));
    assert_eq!(rc, 0, "{r}");
    assert_eq!(r["complete"], false, "{r}");
    assert_eq!(r["prune_skipped"], true);
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        calls.lines().any(|l| l.starts_with("backup ") && l.contains("--tag nfua-partial")),
        "{calls}"
    );
    assert!(calls.contains("tag --add nfua-warnings:1 0123abcd"), "{calls}");
    assert!(!calls.contains("nfua-complete"), "{calls}");
    assert!(
        !calls.lines().any(|l| l.starts_with("forget") || l.starts_with("prune")),
        "a partial run must never prune: {calls}"
    );
    assert_eq!(
        fs::read_to_string(&seen).unwrap(),
        "correct horse battery staple"
    );

    // Clean exit: the partial tag is swapped and retention runs over complete versions only.
    fs::remove_file(&log).unwrap();
    let (rc, r) = sb.run_json(&["--run"], &with_rc("0"));
    assert_eq!(rc, 0, "{r}");
    assert_eq!(r["complete"], true, "{r}");
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("tag --remove nfua-partial --add nfua-complete 0123abcd"),
        "{calls}"
    );
    assert!(
        calls
            .lines()
            .any(|l| l.starts_with("forget --tag nfua,nfua-complete ")),
        "{calls}"
    );
}
