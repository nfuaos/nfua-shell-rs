//! End-to-end 1:1 parity, safety-gate, IPC, and live X11 interactive tests for `nfua-security-rs`.
//!
//! Strictly isolated:
//! - Uses temporary stand-in scripts and fake `$NFUA_SYSROOT` (never reads or modifies live system)
//! - X11 GUI tests run exclusively on private hidden `Xvfb :512` with `prlimit --core=1:1`
//! - Reaps every spawned process and cleans up all temporary directories via `Drop` guards

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nfua-security-rs"))
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "nfua-rust-lab-sec-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        Self { path: p }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }

    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            if c.try_wait().ok().flatten().is_none() {
                let pid = c.id() as libc::pid_t;
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
                let end = Instant::now() + Duration::from_secs(2);
                while Instant::now() < end {
                    if c.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let dst = root.join(rel.trim_start_matches('/'));
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(dst, bytes).unwrap();
}

/// Build a self-contained stand-in world (`mixed`, `good`, or `broken`).
fn build_world(base: &Path, kind: &str) -> HashMap<String, String> {
    let bin = base.join("bin");
    let root = base.join("root");
    let home = base.join("home");
    let run = base.join("run");
    let calls_log = base.join("calls.log");
    let opened_log = base.join("opened.jsonl");

    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(home.join(".local/bin")).unwrap();
    fs::create_dir_all(&run).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let day = 86_400i64;
    let efi = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

    let log_str = calls_log.to_string_lossy().into_owned();
    let make_cmd = |name: &str, script_body: &str| {
        let full = format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"{name}\" \"$*\" >> \"{log_str}\"\n{script_body}\n"
        );
        write_exec(&bin.join(name), &full);
    };

    match kind {
        "mixed" => {
            let fw_json = json!({
                "service": "1.0", "enabled": false, "status": "inactive",
                "defaults": {"incoming": "deny", "outgoing": "allow"},
                "networks": [{"name": "Wired connection 1", "category": "private"}],
                "block_all": {"private": false, "public": false}
            });
            make_cmd("nfua-firewall", &format!("printf '%s\\n' '{fw_json}'"));

            let upd_json = json!({
                "counts": {"total": 22, "security": 14},
                "last_checked": now - 3600,
                "auto": {"enabled": false},
                "errors": [],
                "updates": []
            });
            let clam_json = json!({"name": "clamav", "version": "1.5.4", "installed": null});
            make_cmd(
                "nfua-install",
                &format!(
                    "if [ \"$1\" = \"--show\" ]; then printf '%s\\n' '{clam_json}'; else printf '%s\\n' '{upd_json}'; fi"
                ),
            );

            let bak_json = json!({
                "settings": {"target": ""}, "last": null, "last_ok": null,
                "schedule": {"setting": "off", "text": "Off"},
                "target_missing": "No backup location chosen yet."
            });
            make_cmd("nfua-backup", &format!("printf '%s\\n' '{bak_json}'"));

            let acc_json = json!({
                "me": "jdoe",
                "users": [{"name": "jdoe", "type": "administrator", "password_mode": 0, "password": "Password protected", "is_current_user": true}],
                "autologin": {"effective_user": "jdoe"}
            });
            make_cmd("nfua-accounts", &format!("printf '%s\\n' '{acc_json}'"));

            let dm_json = json!({
                "present": true, "error": null,
                "devices": [
                    {"id": "a1", "name": "System firmware", "version": "1.0.2", "updatable": true,
                     "updates": [{"version": "1.0.4", "summary": "", "size": 0, "urgency": "high"}]},
                    {"id": "b2", "name": "SSD", "version": "3B2QGXA7", "updatable": true, "updates": []}
                ]
            });
            make_cmd("nfua-devmgr", &format!("printf '%s\\n' '{dm_json}'"));

            let lsblk_json = json!({
                "blockdevices": [{"name": "nvme0n1", "type": "disk", "fstype": null,
                    "children": [{"name": "nvme0n1p2", "type": "part", "fstype": "ext4"}]}]
            });
            make_cmd("lsblk", &format!("printf '%s\\n' '{lsblk_json}'"));

            let rem_json = json!({"Remotes": [{"Id": "lvfs", "Enabled": true, "Kind": "download", "Mtime": now - 3 * day}]});
            let sec_json = json!({"SecurityAttributes": [{"HsiLevel": 1, "Flags": ["success"]}, {"HsiLevel": 2, "Flags": []}]});
            make_cmd(
                "fwupdmgr",
                &format!(
                    "case \"$1\" in\n\
                     get-remotes) printf '%s\\n' '{rem_json}' ;;\n\
                     security) printf '%s\\n' '{sec_json}' ;;\n\
                     *) exit 2 ;;\n\
                     esac"
                ),
            );
            make_cmd("systemctl", "echo inactive; exit 3");
            make_cmd("mokutil", "echo 'SecureBoot disabled'");

            for opener in ["nfua-settings", "nfua-sysprop", "nfua-diskmgmt", "nfua-msinfo"] {
                make_cmd(opener, "exit 0");
            }

            write_file(
                &root,
                "/proc/self/mounts",
                b"/dev/nvme0n1p2 / ext4 rw,noatime 0 0\n/dev/nvme0n1p1 /boot/efi vfat rw 0 0\n",
            );
            write_file(
                &root,
                "/proc/swaps",
                b"Filename\tType\tSize\tUsed\tPriority\n/swapfile file 524284 0 -1\n/dev/zram0 partition 16777212 216 100\n",
            );
            write_file(
                &root,
                &format!("/sys/firmware/efi/efivars/SecureBoot-{efi}"),
                &[6, 0, 0, 0, 0],
            );
            write_file(
                &root,
                &format!("/sys/firmware/efi/efivars/SetupMode-{efi}"),
                &[6, 0, 0, 0, 0],
            );
            write_file(
                &root,
                "/sys/kernel/security/lockdown",
                b"[none] integrity confidentiality\n",
            );
            write_file(
                &root,
                "/proc/cmdline",
                b"BOOT_IMAGE=/vmlinuz root=/dev/nvme0n1p2 ro quiet splash\n",
            );
            write_file(
                &root,
                "/sys/devices/system/cpu/vulnerabilities/spectre_v2",
                b"Mitigation: Retpolines\n",
            );
            fs::create_dir_all(root.join("sys/class/tpm")).unwrap();
        }
        "good" => {
            let fw_json = json!({
                "service": "1.0", "enabled": true, "status": "active",
                "defaults": {"incoming": "deny", "outgoing": "allow"},
                "networks": [{"name": "Wired connection 1", "category": "private"}],
                "block_all": {"private": false, "public": false}
            });
            make_cmd("nfua-firewall", &format!("printf '%s\\n' '{fw_json}'"));

            let upd_json = json!({
                "counts": {"total": 0, "security": 0},
                "last_checked": now - 600,
                "auto": {"enabled": true},
                "errors": [],
                "updates": []
            });
            make_cmd("nfua-install", &format!("printf '%s\\n' '{upd_json}'"));

            let rst_json = json!({
                "protection": true,
                "points": [{"id": "20261119-090000", "time": now - day, "type": "Manual"}]
            });
            make_cmd("nfua-restore", &format!("printf '%s\\n' '{rst_json}'"));

            let bak_json = json!({
                "settings": {"target": "/media/jdoe/Backup"},
                "last": {"done": true, "finished": now - day},
                "last_ok": {"done": true, "finished": now - day},
                "schedule": {"setting": "daily", "text": "Every day at 19:00"},
                "target_missing": null
            });
            make_cmd("nfua-backup", &format!("printf '%s\\n' '{bak_json}'"));

            let acc_json = json!({
                "me": "jdoe",
                "users": [{"name": "jdoe", "type": "administrator", "password_mode": 0, "password": "Password protected", "is_current_user": true}],
                "autologin": {"effective_user": ""}
            });
            make_cmd("nfua-accounts", &format!("printf '%s\\n' '{acc_json}'"));

            let lsblk_json = json!({
                "blockdevices": [{"name": "nvme0n1", "type": "disk", "fstype": null,
                    "children": [{"name": "nvme0n1p3", "type": "part", "fstype": "crypto_LUKS",
                        "children": [{"name": "root", "type": "crypt", "fstype": "ext4"}]}]}]
            });
            make_cmd("lsblk", &format!("printf '%s\\n' '{lsblk_json}'"));

            let rem_json = json!({"Remotes": [{"Id": "lvfs", "Enabled": true, "Kind": "download", "Mtime": now - 3 * day}]});
            let sec_json = json!({"SecurityAttributes": [{"HsiLevel": 1, "Flags": ["success"]}]});
            make_cmd(
                "fwupdmgr",
                &format!(
                    "case \"$1\" in\n\
                     get-remotes) printf '%s\\n' '{rem_json}' ;;\n\
                     security) printf '%s\\n' '{sec_json}' ;;\n\
                     get-updates) exit 2 ;;\n\
                     *) exit 0 ;;\n\
                     esac"
                ),
            );
            make_cmd(
                "systemctl",
                "case \"$2\" in clamav-freshclam.service|clamav-daemon.service) echo active; exit 0 ;; *) echo inactive; exit 3 ;; esac",
            );
            make_cmd("clamscan", "echo 'ClamAV 1.5.4'");

            write_file(
                &root,
                "/proc/self/mounts",
                b"/dev/mapper/root / ext4 rw 0 0\n",
            );
            write_file(
                &root,
                "/proc/swaps",
                b"Filename\tType\tSize\tUsed\tPriority\n/dev/zram0 partition 16777212 216 100\n",
            );
            write_file(
                &root,
                &format!("/sys/firmware/efi/efivars/SecureBoot-{efi}"),
                &[6, 0, 0, 0, 1],
            );
            write_file(
                &root,
                &format!("/sys/firmware/efi/efivars/SetupMode-{efi}"),
                &[6, 0, 0, 0, 0],
            );
            write_file(&root, "/sys/class/tpm/tpm0/tpm_version_major", b"2\n");
            write_file(
                &root,
                "/sys/kernel/security/lockdown",
                b"none [integrity] confidentiality\n",
            );
            write_file(&root, "/var/lib/clamav/daily.cld", b"sig");
            write_file(&root, "/proc/cmdline", b"BOOT_IMAGE=/vmlinuz ro\n");
            write_file(
                &root,
                "/sys/devices/system/cpu/vulnerabilities/spectre_v2",
                b"Mitigation: Retpolines\n",
            );
        }
        "broken" => {
            make_cmd("nfua-firewall", "echo 'not json at all'; echo boom >&2; exit 1");
            make_cmd("nfua-install", "sleep 20; echo '{}'");
            make_cmd("nfua-backup", "echo '[1, 2'");
            make_cmd("fwupdmgr", "echo 'Failed to connect to daemon' >&2; exit 1");
            make_cmd("systemctl", "exit 1");
            write_file(&root, "/proc/self/mounts", b"overlay /x overlay rw 0 0\n");
        }
        _ => panic!("unknown world {kind}"),
    }

    let mut env = HashMap::new();
    env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
    env.insert("NFUA_SYSROOT".into(), root.to_string_lossy().into_owned());
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    env.insert(
        "XDG_CONFIG_HOME".into(),
        home.join(".config").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".into(),
        home.join(".local/share").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CACHE_HOME".into(),
        home.join(".cache").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_STATE_HOME".into(),
        home.join(".local/state").to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_RUNTIME_DIR".into(),
        run.to_string_lossy().into_owned(),
    );
    env.insert("NFUA_SECURITY_TEST".into(), "1".into());
    env.insert("NFUA_SECURITY_TIMEOUT".into(), "1.5".into());
    env.insert(
        "NFUA_SECURITY_OPENED".into(),
        opened_log.to_string_lossy().into_owned(),
    );
    env.insert("QT_NO_XDG_DESKTOP_PORTAL".into(), "1".into());
    env
}

fn run_cli(args: &[&str], env: &HashMap<String, String>) -> (i32, String, String) {
    let out = Command::new(bin_path())
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .output()
        .expect("run nfua-security-rs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn test_cli_mixed_good_broken_and_mitigations_off() {
    // 1. Mixed world
    let tmp_m = TempDirGuard::new("mixed");
    let env_m = build_world(tmp_m.path(), "mixed");
    let (rc, out, err) = run_cli(&["--list", "--json"], &env_m);
    assert_eq!(rc, 1, "mixed world exits 1 (err={err})");
    let v: Value = serde_json::from_str(&out).expect("valid json");
    let tiles = v["tiles"].as_array().expect("tiles array");
    assert_eq!(tiles.len(), 10);
    let ids: Vec<&str> = tiles.iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        vec![
            "firewall",
            "updates",
            "restore",
            "backup",
            "encryption",
            "secureboot",
            "account",
            "firmware",
            "antivirus",
            "mitigations"
        ]
    );
    assert_eq!(v["summary"]["state"], "warn");
    assert_eq!(v["summary"]["title"], "Worth a look");

    let by_id: HashMap<&str, &Value> = tiles
        .iter()
        .map(|t| (t["id"].as_str().unwrap(), t))
        .collect();
    assert_eq!(by_id["firewall"]["state"], "warn");
    assert_eq!(by_id["firewall"]["tier"], "recommended");
    assert_eq!(by_id["firewall"]["fix"]["args"], json!(["--page", "onoff"]));
    assert_eq!(by_id["updates"]["state"], "warn");
    assert!(by_id["updates"]["status"]
        .as_str()
        .unwrap()
        .contains("14 security updates"));
    assert_eq!(by_id["restore"]["state"], "off");
    assert!(by_id["restore"]["fix"].is_null());
    assert_eq!(by_id["backup"]["state"], "warn");
    assert_eq!(by_id["encryption"]["state"], "off");
    assert_eq!(by_id["secureboot"]["state"], "off");
    assert_eq!(by_id["account"]["state"], "off");
    assert_eq!(by_id["firmware"]["state"], "warn");
    assert_eq!(
        by_id["firmware"]["source"],
        "nfua-devmgr --drivers --firmware --json"
    );
    assert!(by_id["firmware"]["details"]
        .to_string()
        .contains("HSI:1 of 5"));
    assert_eq!(by_id["antivirus"]["state"], "off");
    assert!(by_id["antivirus"]["details"].to_string().contains("1.5.4"));
    assert_eq!(by_id["mitigations"]["state"], "good");

    // Flip mitigations=off in sysroot and verify calm optional state
    write_file(
        &tmp_m.path().join("root"),
        "/proc/cmdline",
        b"BOOT_IMAGE=/vmlinuz ro mitigations=off\n",
    );
    write_file(
        &tmp_m.path().join("root"),
        "/sys/devices/system/cpu/vulnerabilities/spectre_v2",
        b"Vulnerable\n",
    );
    let (rc_mit, out_mit, _) = run_cli(&["--list", "--json", "--area", "mitigations"], &env_m);
    assert_eq!(rc_mit, 0, "only optional tile -> summary good -> exit 0");
    let vm: Value = serde_json::from_str(&out_mit).unwrap();
    assert_eq!(vm["tiles"][0]["state"], "off");
    assert!(vm["tiles"][0]["status"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("max performance"));

    // Usage errors
    assert_eq!(run_cli(&["--list"], &env_m).0, 2);
    assert_eq!(run_cli(&["--list", "--json", "--area", "nope"], &env_m).0, 2);
    assert_eq!(run_cli(&["--bogus"], &env_m).0, 2);
    assert_eq!(run_cli(&["--page", "nowhere"], &env_m).0, 2);
    let (rc_v, out_v, _) = run_cli(&["--version"], &env_m);
    assert_eq!(rc_v, 0);
    assert!(out_v.starts_with("nfua-security "));
    let (rc_k, out_k, _) = run_cli(&["--keys"], &env_m);
    assert_eq!(rc_k, 0);
    assert!(out_k.contains("dismissed") && out_k.contains("theme"));

    // 2. Good world
    let tmp_g = TempDirGuard::new("good");
    let env_g = build_world(tmp_g.path(), "good");
    let (rc_g, out_g, err_g) = run_cli(&["--summary", "--json"], &env_g);
    assert_eq!(rc_g, 0, "good world exits 0 (err={err_g})");
    let vg: Value = serde_json::from_str(&out_g).unwrap();
    assert_eq!(vg["state"], "good");
    assert_eq!(vg["title"], "All good \u{2713}");

    // 3. Broken world (tests timeout on hanging nfua-install)
    let tmp_b = TempDirGuard::new("broken");
    let env_b = build_world(tmp_b.path(), "broken");
    let t0 = Instant::now();
    let (rc_b, out_b, _) = run_cli(&["--list", "--json"], &env_b);
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(6),
        "hanging helper must be cut off by timeout, took {elapsed:?}"
    );
    assert_eq!(rc_b, 1);
    let vb: Value = serde_json::from_str(&out_b).unwrap();
    assert_eq!(vb["summary"]["state"], "unknown");
    let bmap: HashMap<&str, &Value> = vb["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["id"].as_str().unwrap(), t))
        .collect();
    assert_eq!(bmap["firewall"]["state"], "unknown");
    assert_eq!(bmap["updates"]["state"], "unknown");
    assert!(bmap["updates"]["details"]
        .to_string()
        .contains("did not answer"));
    assert_eq!(bmap["backup"]["state"], "unknown");
    assert_eq!(bmap["account"]["state"], "off");
    assert_eq!(bmap["encryption"]["state"], "unknown");
    assert_eq!(bmap["secureboot"]["state"], "off");
    assert_eq!(bmap["firmware"]["state"], "unknown");
}

#[test]
fn test_safety_gate_plan_and_offline_settings() {
    let tmp = TempDirGuard::new("gate");
    let env = build_world(tmp.path(), "mixed");

    // Custom automation marker file test
    let auto_file = tmp.path().join("automation.txt");
    fs::write(&auto_file, "prefix TESTBOT_\n").unwrap();

    let mut gated_env = env.clone();
    gated_env.insert(
        "NFUA_AUTOMATION_FILE".into(),
        auto_file.to_string_lossy().into_owned(),
    );
    gated_env.insert("TESTBOT_SESSION".into(), "1".into());

    // --plan open works even when gated, reporting would_open=false
    let (rc_p, out_p, _) = run_cli(&["--plan", "open", "firewall"], &gated_env);
    assert_eq!(rc_p, 0);
    let pl: Value = serde_json::from_str(&out_p).unwrap();
    assert_eq!(pl["would_open"], false);
    assert!(pl["why"].as_str().unwrap().contains("automation"));
    assert_eq!(pl["buttons"][0]["argv"][1], "--page");
    assert_eq!(pl["buttons"][0]["argv"][2], "onoff");

    // --set refused when gated, writes nothing
    let (rc_s, out_s, _) = run_cli(&["--set", "dismissed=encryption"], &gated_env);
    assert_ne!(rc_s, 0);
    assert!(out_s.contains("automation"));
    let cfg_file = tmp.path().join("home/.config/nfua/security/settings.json");
    assert!(!cfg_file.exists(), "gated --set must not create settings.json");

    // --plan open restore -> empty buttons when missing
    let (rc_r, out_r, _) = run_cli(&["--plan", "open", "restore"], &env);
    assert_eq!(rc_r, 0);
    let pr: Value = serde_json::from_str(&out_r).unwrap();
    assert_eq!(pr["buttons"], json!([]));

    // Without gate, --set and --get work and affect --summary
    assert_eq!(run_cli(&["--set", "dismissed=firewall,updates,backup,firmware"], &env).0, 0);
    let (rc_get, out_get, _) = run_cli(&["--get", "dismissed"], &env);
    assert_eq!(rc_get, 0);
    assert!(out_get.contains("firewall"));
    let (rc_sum, out_sum, _) = run_cli(&["--summary", "--json"], &env);
    assert_eq!(rc_sum, 0, "dismissing all active warnings reaches All good");
    let sv: Value = serde_json::from_str(&out_sum).unwrap();
    assert_eq!(sv["state"], "good");
    assert_eq!(sv["title"], "All good \u{2713}");

    // Offline --status reflects theme setting
    assert_eq!(run_cli(&["--set", "theme=light"], &env).0, 0);
    let (rc_st, out_st, _) = run_cli(&["--status"], &env);
    assert_eq!(rc_st, 0);
    let st: Value = serde_json::from_str(&out_st).unwrap();
    assert_eq!(st["running"], false);
    assert_eq!(st["visible"], false);
    assert_eq!(st["theme"], "light");
    assert_eq!(st["theme_setting"], "light");
}

#[test]
fn test_live_x11_interactive_ipc_gate_and_sigterm() {
    // Runs on private hidden Xvfb :512 (within assigned slice :510..:514)
    let disp = ":512";
    let tmp = TempDirGuard::new("x11live");
    let mut env = build_world(tmp.path(), "mixed");
    env.insert("DISPLAY".into(), disp.into());
    env.insert("NFUA_SCALE_FACTOR".into(), "2".into());
    env.insert("NFUA_SHELL_THEME".into(), "dark".into());

    let xvfb_child = Command::new("prlimit")
        .args([
            "--core=1:1",
            "Xvfb",
            disp,
            "-screen",
            "0",
            "3840x2160x24",
            "-nolisten",
            "tcp",
            "-noreset",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Xvfb :512");
    let _xvfb = ChildGuard::new(xvfb_child);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < deadline {
        if x11rb::connect(Some(disp)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(ready, "Xvfb {disp} failed to accept X11 connections");

    let start_app = |env_map: &HashMap<String, String>, extra: &[&str]| -> ChildGuard {
        let mut cmd = Command::new("prlimit");
        cmd.arg("--core=1:1")
            .arg(bin_path())
            .args(extra)
            .env_clear()
            .envs(env_map)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        ChildGuard::new(cmd.spawn().expect("spawn nfua-security-rs"))
    };

    let get_status = |env_map: &HashMap<String, String>| -> Value {
        let (_, out, _) = run_cli(&["--status"], env_map);
        serde_json::from_str(&out).unwrap_or(Value::Null)
    };

    let wait_until = |timeout: Duration, mut cond: Box<dyn FnMut() -> bool>| -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        cond()
    };

    let mut proc_guard = start_app(&env, &[]);

    assert!(
        wait_until(
            Duration::from_secs(12),
            Box::new(|| {
                let s = get_status(&env);
                s["running"] == true
                    && s["painted"] == true
                    && s["checking"] == false
                    && s["tiles"].as_object().map(|m| m.len()) == Some(10)
            })
        ),
        "window came up, painted, and finished all 10 checks"
    );

    let st = get_status(&env);
    assert_eq!(st["summary"], "warn");
    assert_eq!(st["page"], "home");
    assert_eq!(st["tiles"]["firewall"], "warn");

    // Second start hands over --page firewall
    let (rc_ho, _, err_ho) = run_cli(&["--page", "firewall"], &env);
    assert_eq!(rc_ho, 0, "handover failed: {err_ho}");
    assert!(
        wait_until(
            Duration::from_secs(4),
            Box::new(|| get_status(&env)["page"] == "firewall")
        ),
        "running window switched to firewall page"
    );

    // Gated --set AND raw socket SET from a process with NFUA_AUTOMATION=1 must be refused
    let mut gated_env = env.clone();
    gated_env.insert("NFUA_AUTOMATION".into(), "1".into());
    let (rc_gs, _, _) = run_cli(&["--set", "theme=light"], &gated_env);
    assert_ne!(rc_gs, 0, "gated --set refused");
    assert_eq!(get_status(&env)["theme"], "dark");

    // Raw socket SET from a gated subprocess to verify SO_PEERCRED /proc/<pid>/environ fail-closed check
    let uid = unsafe { libc::getuid() };
    let ipc_sock = tmp.path().join(format!("run/nfua-security-{uid}.sock"));
    let raw_child = Command::new("/usr/bin/python3")
        .args([
            "-c",
            "import socket, sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.sendall(b'SET theme \"light\"\\n'); print(s.recv(4096).decode().strip())",
            ipc_sock.to_str().unwrap(),
        ])
        .env_clear()
        .envs(&gated_env)
        .output()
        .expect("raw socket gated test");
    let raw_reply = String::from_utf8_lossy(&raw_child.stdout);
    assert!(
        raw_reply.starts_with("ERR") && raw_reply.contains("automation"),
        "raw socket SET from automation caller must be refused, got: {raw_reply}"
    );
    assert_eq!(get_status(&env)["theme"], "dark");

    // Verify raw socket PING -> PONG
    {
        let mut s = UnixStream::connect(&ipc_sock).expect("connect ipc");
        s.write_all(b"PING\n").unwrap();
        let mut buf = String::new();
        s.read_to_string(&mut buf).unwrap();
        assert_eq!(buf.trim(), "PONG");
    }

    // Live --set theme=light and --set dismissed=encryption
    assert_eq!(run_cli(&["--set", "theme=light"], &env).0, 0);
    assert!(wait_until(
        Duration::from_secs(4),
        Box::new(|| get_status(&env)["theme"] == "light")
    ));
    assert_eq!(run_cli(&["--set", "dismissed=encryption"], &env).0, 0);
    assert!(wait_until(
        Duration::from_secs(4),
        Box::new(|| get_status(&env)["tiles"]["encryption"] == "dismissed")
    ));

    // Real X11 interactive keyboard + mouse input via XTEST on private Xvfb :512!
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt, InputFocus};
        use x11rb::protocol::xtest::ConnectionExt as XTestExt;
        use x11rb::wrapper::ConnectionExt as WrapperExt;

        let (conn, screen_num) = x11rb::connect(Some(disp)).expect("connect Xvfb");
        let root = conn.setup().roots[screen_num].root;
        let tree = conn.query_tree(root).unwrap().reply().unwrap();
        let app_win = *tree.children.last().expect("app window mapped");
        let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, app_win, x11rb::CURRENT_TIME);
        conn.sync().unwrap();

        let pkeys = nfua_common_rs::shm_surface::PhysicalKeys::from_connection(&conn);
        let esc_kc = pkeys
            .code_for_keysym(nfua_common_rs::shm_surface::XK_ESCAPE)
            .expect("Escape keycode");

        // Send Escape key -> must return from "firewall" to "home"!
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, esc_kc, 0, root, 0, 0, 0)
            .unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, esc_kc, 0, root, 0, 0, 0)
            .unwrap();
        conn.sync().unwrap();

        assert!(
            wait_until(
                Duration::from_secs(4),
                Box::new(|| get_status(&env)["page"] == "home")
            ),
            "X11 Escape key must return to Home page"
        );

        // Query window origin on root and click on the "Account" nav row (index 7: home=0, fw=1, upd=2, rst=3, bak=4, enc=5, sb=6, acc=7)
        let geom = conn.get_geometry(app_win).unwrap().reply().unwrap();
        let tr = conn
            .translate_coordinates(app_win, root, 0, 0)
            .unwrap()
            .reply()
            .unwrap();
        let wx = i32::from(tr.dst_x);
        let wy = i32::from(tr.dst_y);
        assert!(geom.width >= 2000 && geom.height >= 1400, "200% HiDPI window size");

        // At scale 2: nav_y = 24 + 7 * (72 + 4) + 36 = 592; nav_x = 120
        let click_x = (wx + 140) as i16;
        let click_y = (wy + 24 + 7 * 76 + 36) as i16;
        conn.xtest_fake_input(x11rb::protocol::xproto::MOTION_NOTIFY_EVENT, 0, 0, root, click_x, click_y, 0)
            .unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)
            .unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)
            .unwrap();
        conn.sync().unwrap();

        assert!(
            wait_until(
                Duration::from_secs(4),
                Box::new(|| get_status(&env)["page"] == "account")
            ),
            "real X11 mouse click on Account nav item must open Account page"
        );

        // Send Escape back to Home
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, esc_kc, 0, root, 0, 0, 0)
            .unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, esc_kc, 0, root, 0, 0, 0)
            .unwrap();
        conn.sync().unwrap();
        assert!(wait_until(
            Duration::from_secs(4),
            Box::new(|| get_status(&env)["page"] == "home")
        ));

        // Send F5 refresh shortcut
        let f5_kc = pkeys.code_for_keysym(0xffc2).expect("F5 keycode");
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_PRESS_EVENT, f5_kc, 0, root, 0, 0, 0)
            .unwrap();
        conn.xtest_fake_input(x11rb::protocol::xproto::KEY_RELEASE_EVENT, f5_kc, 0, root, 0, 0, 0)
            .unwrap();
        conn.sync().unwrap();
        assert!(wait_until(
            Duration::from_secs(8),
            Box::new(|| {
                let s = get_status(&env);
                s["checking"] == false && s["tiles"].as_object().map(|m| m.len()) == Some(10)
            })
        ));
    }

    // --standalone runs cleanly alongside the active instance (isolated, no lock conflict)
    let standalone_shot = tmp.path().join("standalone.png");
    let (rc_sa, _, err_sa) = run_cli(
        &[
            "--standalone",
            "--theme",
            "dark",
            "--shot",
            standalone_shot.to_str().unwrap(),
        ],
        &env,
    );
    assert_eq!(rc_sa, 0, "--standalone failed alongside running instance: {err_sa}");
    assert!(standalone_shot.is_file());

    // SIGTERM while idle exits cleanly in < 2.0 s
    std::thread::sleep(Duration::from_millis(600));
    let pid = proc_guard.as_mut().unwrap().id() as libc::pid_t;
    let t_sig = Instant::now();
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let st_exit = proc_guard.take().unwrap().wait().expect("wait SIGTERM");
    assert!(
        t_sig.elapsed() < Duration::from_secs(2),
        "SIGTERM while idle must exit < 2s, took {:?}",
        t_sig.elapsed()
    );
    assert_eq!(st_exit.code(), Some(0), "SIGTERM exit code must be 0");

    // Restart and verify --quit closes cleanly
    let mut proc2 = start_app(&env, &[]);
    assert!(wait_until(
        Duration::from_secs(10),
        Box::new(|| get_status(&env)["painted"] == true)
    ));
    assert_eq!(run_cli(&["--quit"], &env).0, 0);
    assert!(
        wait_until(
            Duration::from_secs(5),
            Box::new(|| proc2.as_mut().unwrap().try_wait().ok().flatten().is_some())
        ),
        "--quit must close the window"
    );
    assert_eq!(get_status(&env)["running"], false);
}
