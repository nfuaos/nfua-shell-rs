//! Comprehensive sandboxed unit & integration tests for `nfua-cleanup-rs`.
//!
//! CRITICAL SAFETY: Every filesystem test creates an isolated temp directory under
//! `/tmp/nfua-rust-lab-cleanup-test-*` cleaned up via RAII `Drop`. Real user files,
//! caches, Trash, and system directories are NEVER touched.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::categories;
use crate::cli::{self, CliMode};
use crate::drives;
use crate::fmt_size::{fmt_size, parse_size};
use crate::gate;
use crate::guard::{self, Fence};
use crate::icons::{CleanupIcon, IconCache};
use crate::model::{Ctx, DAY};
use crate::sense;
use crate::theme::Palette;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Sandbox {
    dir: PathBuf,
    home: PathBuf,
    root: PathBuf,
    proc: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-cleanup-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let home = dir.join("home");
        let root = dir.join("root");
        let proc = dir.join("proc");
        fs::create_dir_all(home.join(".cache/thumbnails/large")).unwrap();
        fs::create_dir_all(home.join(".local/share/Trash/files")).unwrap();
        fs::create_dir_all(home.join(".local/share/Trash/info")).unwrap();
        fs::create_dir_all(home.join(".local/state/nfua")).unwrap();
        fs::create_dir_all(home.join(".cache/pip/http")).unwrap();
        fs::create_dir_all(home.join(".cache/fontconfig")).unwrap();
        fs::create_dir_all(home.join(".cache/mesa_shader_cache")).unwrap();
        fs::create_dir_all(home.join(".cache/google-chrome/Cache")).unwrap();
        fs::create_dir_all(home.join(".config/google-chrome")).unwrap();
        fs::create_dir_all(home.join("Desktop")).unwrap();
        fs::create_dir_all(home.join("Documents/inner")).unwrap();
        fs::create_dir_all(home.join("Projects")).unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        fs::create_dir_all(root.join("var/tmp")).unwrap();
        fs::create_dir_all(root.join("var/crash")).unwrap();
        fs::create_dir_all(root.join("var/cache/apt/archives")).unwrap();
        fs::create_dir_all(root.join("var/lib/systemd/coredump")).unwrap();
        fs::create_dir_all(root.join("var/lib/snapd/snaps")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::create_dir_all(root.join("usr/share/applications")).unwrap();
        fs::create_dir_all(root.join("dev/disk/by-label")).unwrap();
        fs::create_dir_all(proc.join("self")).unwrap();

        fs::write(home.join("Desktop/notes.txt"), b"precious user notes").unwrap();
        fs::write(root.join("etc/fstab"), b"# fake fstab\n").unwrap();
        fs::write(
            proc.join("self/mountinfo"),
            "21 1 0:21 / / rw,relatime - ext4 /dev/nvme0n1p2 rw\n\
             22 21 0:22 / /mnt/win rw - ntfs /dev/sda1 rw\n\
             23 21 0:23 / /mnt/smb rw - cifs //nas/share rw\n\
             24 21 0:24 / /snap/core/1 ro - squashfs /dev/loop0 ro\n",
        )
        .unwrap();

        Self {
            dir,
            home,
            root,
            proc,
        }
    }

    fn put_file(&self, path: &Path, size: usize) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, vec![b'a'; size]).unwrap();
    }

    fn set_mtime(&self, path: &Path, epoch_secs: i64) {
        let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: epoch_secs,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: epoch_secs,
                tv_nsec: 0,
            },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed on {}", path.display());
    }

    fn ctx(&self, clean_env: bool, extra_env: &[(&str, &str)]) -> Ctx {
        let mut env = HashMap::new();
        env.insert("HOME".into(), self.home.to_string_lossy().into_owned());
        env.insert("NFUA_HARNESS".into(), "1".into());
        env.insert("NFUA_CLEANUP_UNAME".into(), "6.8.0-50-generic".into());
        if !clean_env {
            env.insert("CLAUDE_SESSION".into(), "1".into());
        }
        for (k, v) in extra_env {
            env.insert((*k).to_string(), (*v).to_string());
        }

        let runner = Arc::new(|argv: &[String], _timeout: u64| -> (i32, String, String) {
            let cmd = argv.first().map(String::as_str).unwrap_or("");
            match cmd {
                "journalctl" => (
                    0,
                    "Archived and active journals take up 1.5G in the file system.\n".into(),
                    String::new(),
                ),
                "dpkg-query" => (
                    0,
                    concat!(
                        "linux-image-6.8.0-50-generic\tinstall ok installed\t100000\n",
                        "linux-modules-6.8.0-50-generic\tinstall ok installed\t50000\n",
                        "linux-image-6.8.0-45-generic\tinstall ok installed\t100000\n",
                        "linux-image-6.8.0-40-generic\tinstall ok installed\t90000\n",
                        "linux-headers-6.8.0-40-generic\tinstall ok installed\t30000\n",
                        "linux-firmware\tinstall ok installed\t400000\n"
                    )
                    .into(),
                    String::new(),
                ),
                "snap" => (
                    0,
                    "Name Version Rev Tracking Publisher Notes\n\
                     core22 2026 112 latest/stable canonical -\n\
                     core22 2025 100 latest/stable canonical disabled\n"
                        .into(),
                    String::new(),
                ),
                "flatpak" => {
                    if argv.iter().any(|a| a == "--runtime") {
                        (
                            0,
                            "org.freedesktop.Platform/x86_64/23.08\t500.0 MB\n\
                             org.freedesktop.Platform/x86_64/24.08\t600.0 MB\n"
                                .into(),
                            String::new(),
                        )
                    } else {
                        (
                            0,
                            "org.freedesktop.Platform/x86_64/24.08\n".into(),
                            String::new(),
                        )
                    }
                }
                _ => (127, String::new(), format!("{cmd}: not installed")),
            }
        });

        Ctx {
            uid: unsafe { libc::getuid() },
            home: Some(self.home.to_string_lossy().into_owned()),
            root: self.root.to_string_lossy().into_owned(),
            proc: self.proc.to_string_lossy().into_owned(),
            fixed_now: Some(1_760_000_000.0),
            env,
            protect: Vec::new(),
            runner,
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn test_fmt_size_and_parse_size() {
    assert_eq!(fmt_size(0), "0 bytes");
    assert_eq!(fmt_size(1023), "1023 bytes");
    assert_eq!(fmt_size(1024), "1.00 KB");
    assert_eq!(fmt_size(640 * 1024), "640 KB");
    assert_eq!(fmt_size(1200 * 1024), "1.17 MB");
    assert_eq!(fmt_size(15 * 1024 * 1024), "15.0 MB");
    assert_eq!(fmt_size(1_213_486_160), "1.13 GB");

    assert_eq!(parse_size("500M"), Some(500 * 1024 * 1024));
    assert_eq!(parse_size("1.5G"), Some((1.5 * 1024.0 * 1024.0 * 1024.0) as u64));
    assert_eq!(parse_size("512K"), Some(512 * 1024));
    assert_eq!(parse_size("900B"), Some(900));
    assert_eq!(parse_size("none"), None);
}

#[test]
fn test_guard_rejects_hostile_roots_and_paths() {
    let sb = Sandbox::new("guard");
    let h = sb.home.to_string_lossy().into_owned();
    let r = sb.root.to_string_lossy().into_owned();
    let th = sb.home.join(".cache/thumbnails").to_string_lossy().into_owned();

    // Plant git repo inside .cache/yarn
    fs::create_dir_all(sb.home.join(".cache/yarn/.git")).unwrap();
    // Plant symlinked root to Desktop
    symlink(sb.home.join("Desktop"), sb.home.join(".cache/linked")).unwrap();

    let bad_roots = vec![
        "/".to_string(),
        h.clone(),
        format!("{h}/Desktop"),
        format!("{h}/Projects"),
        sb.dir.to_string_lossy().into_owned(),
        "relative/path".to_string(),
        format!("{th}/../.."),
        format!("{th}/"),
        format!("//{}", th.trim_start_matches('/')),
        format!("{h}/.cache/yarn"),
        format!("{h}/.cache/nothere"),
        format!("{h}/Desktop/notes.txt"),
        format!("{h}/.cache/linked"),
        r.clone(),
        format!("{r}/etc"),
        format!("{r}/var"),
    ];
    for bad in bad_roots {
        assert!(
            Fence::new(&[bad.clone()], Some(&h), &[], &r).is_err(),
            "hostile root must be refused: {bad}"
        );
    }

    // Protected path refusal
    assert!(Fence::new(&[th.clone()], Some(&h), &[format!("{h}/.cache")], &r).is_err());

    let fence = Fence::new(&[th.clone()], Some(&h), &[], &r).expect("valid root");
    assert!(fence.allows(&format!("{th}/large/a.png")));
    assert!(!fence.allows(&format!("{h}/Desktop/notes.txt")));
    let bad_paths = vec![
        th.clone(),
        format!("{h}/Desktop/notes.txt"),
        format!("{th}/../../Desktop/notes.txt"),
        format!("{th}/large/../../x"),
        "large/a.png".to_string(),
        format!("{th}//large/a.png"),
        format!("{th}x/a.png"),
        format!("{th}/large/a.png\0"),
        "/etc/passwd".to_string(),
        format!("{r}/etc/fstab"),
    ];
    for bp in bad_paths {
        assert!(
            fence.remove_file::<fn(&libc::stat) -> bool>(&bp, None).is_err(),
            "hostile path must be refused: {bp}"
        );
    }
    assert!(sb.home.join("Desktop/notes.txt").is_file());
}

#[test]
fn test_guard_symlinks_swap_dirs_and_dev() {
    let sb = Sandbox::new("links");
    let h = sb.home.to_string_lossy().into_owned();
    let r = sb.root.to_string_lossy().into_owned();
    let th_path = sb.home.join(".cache/thumbnails");
    let th = th_path.to_string_lossy().into_owned();

    sb.put_file(&th_path.join("large/a.png"), 4096);
    symlink(sb.home.join("Desktop/notes.txt"), th_path.join("note-link")).unwrap();
    symlink(sb.home.join("Desktop"), th_path.join("to-desktop")).unwrap();
    symlink(th_path.join("large/a.png"), th_path.join("inner-link")).unwrap();

    let mut fence = Fence::new(&[th.clone()], Some(&h), &[], &r).unwrap();

    // Links leading out refused
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/note-link"), None)
        .is_err());
    assert!(fs::symlink_metadata(th_path.join("note-link")).is_ok());
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/to-desktop/notes.txt"), None)
        .is_err());

    // Link staying inside root removed (target kept)
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/inner-link"), None)
        .is_ok());
    assert!(fs::symlink_metadata(th_path.join("inner-link")).is_err());
    assert!(th_path.join("large/a.png").is_file());

    // Swapped directory mid-way stops walk
    let sub = th_path.join("swap");
    sb.put_file(&sub.join("victim.txt"), 100);
    fs::rename(&sub, th_path.join("swap-moved")).unwrap();
    symlink(sb.home.join("Desktop"), &sub).unwrap();
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/swap/notes.txt"), None)
        .is_err());

    // Root dir itself cannot be removed; non-empty returns false; empty removed
    assert!(fence
        .remove_empty_dir::<fn(&libc::stat) -> bool>(&th, None)
        .is_err());
    assert_eq!(
        fence
            .remove_empty_dir::<fn(&libc::stat) -> bool>(&format!("{th}/large"), None)
            .unwrap(),
        false
    );
    fs::create_dir_all(th_path.join("empty")).unwrap();
    assert_eq!(
        fence
            .remove_empty_dir::<fn(&libc::stat) -> bool>(&format!("{th}/empty"), None)
            .unwrap(),
        true
    );

    // Device mismatch refuses removal
    if let Some(d) = fence.dev.get_mut(&th) {
        *d = d.wrapping_add(9999);
    }
    assert!(fence
        .remove_file::<fn(&libc::stat) -> bool>(&format!("{th}/large/a.png"), None)
        .is_err());
    assert!(th_path.join("large/a.png").is_file());
    assert!(sb.home.join("Desktop/notes.txt").is_file());
}

#[test]
fn test_automation_gate_refuses_clean_and_sense_writes() {
    let sb = Sandbox::new("gate");
    sb.put_file(&sb.home.join(".cache/thumbnails/large/t.png"), 8192);

    for var in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_ANYTHING",
        "ANTIGRAVITY_AGENT",
        "AGY_TEST",
        "NFUA_AUTOMATION",
    ] {
        let ctx = sb.ctx(true, &[(var, "1")]);
        assert!(gate::refusal(Some(&ctx.env)).is_some(), "expected refusal for {var}");
        let err = categories::clean_run::<fn(&str, u64)>(
            &ctx,
            &["thumbnails".to_string()],
            &HashMap::new(),
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("automation session"), "unexpected error: {err}");
        let set_err = sense::save_setting(&ctx, "storage_sense", "true").unwrap_err();
        assert!(set_err.contains("automation session"));
        let rep = sense::run(&ctx, false, true);
        assert_eq!(rep.get("dry_run").and_then(Value::as_bool), Some(true));
    }
    assert!(sb.home.join(".cache/thumbnails/large/t.png").is_file());
}

#[test]
fn test_drives_parsing_and_unescape() {
    assert_eq!(drives::unescape("My\\040Drive\\x201"), "My Drive 1");
    let sb = Sandbox::new("drives");
    let ctx = sb.ctx(true, &[]);
    let ds = drives::drives(&ctx);
    assert_eq!(ds.len(), 1, "only ext4 / should be offered, not ntfs/cifs/squashfs");
    assert_eq!(ds[0].mount, "/");
    assert_eq!(ds[0].name, "System (/)");
}

#[test]
fn test_scan_plan_and_clean_in_sandbox() {
    let sb = Sandbox::new("scan_clean");
    let ctx = sb.ctx(true, &[]);
    let old_ts = (ctx.now() - 10.0 * DAY) as i64;
    let fresh_ts = (ctx.now() - 1.0 * DAY) as i64;

    // Seed sandbox files
    sb.put_file(&sb.home.join(".cache/thumbnails/large/thumb.png"), 16384);
    sb.put_file(&sb.home.join(".local/share/Trash/files/del.bin"), 8192);
    fs::write(
        sb.home.join(".local/share/Trash/info/del.bin.trashinfo"),
        "[Trash Info]\nPath=/home/user/del.bin\nDeletionDate=2025-09-01T10:00:00\n",
    )
    .unwrap();
    let old_tmp = sb.root.join("tmp/stale.tmp");
    let fresh_tmp = sb.root.join("tmp/fresh.tmp");
    let x11_tmp = sb.root.join("tmp/.X11-unix/X0");
    sb.put_file(&old_tmp, 4096);
    sb.put_file(&fresh_tmp, 4096);
    sb.put_file(&x11_tmp, 4096);
    sb.set_mtime(&old_tmp, old_ts);
    sb.set_mtime(&fresh_tmp, fresh_ts);
    sb.set_mtime(&x11_tmp, old_ts);

    let old_log = sb.home.join(".local/state/nfua/app.log.1");
    sb.put_file(&old_log, 4096);
    sb.set_mtime(&old_log, old_ts);

    // Browser running lock -> greyed out
    sb.put_file(&sb.home.join(".cache/google-chrome/Cache/c0"), 12288);
    fs::create_dir_all(sb.proc.join("4242")).unwrap();
    symlink("host-4242", sb.home.join(".config/google-chrome/SingletonLock")).unwrap();

    // System scan files
    sb.put_file(&sb.root.join("var/cache/apt/archives/pkg_1.deb"), 32768);
    sb.put_file(&sb.root.join("var/lib/snapd/snaps/core22_100.snap"), 65536);

    // 1. User scan
    let user_rep = categories::scan_run::<fn(usize, usize, &str)>(&ctx, Some("/"), false, None, None).unwrap();
    let ids: HashSet<&str> = user_rep.categories.iter().map(|c| c.id.as_str()).collect();
    assert!(ids.contains("thumbnails") && ids.contains("trash") && ids.contains("temp"));
    assert!(!ids.contains("apt"));

    let chrome = user_rep.categories.iter().find(|c| c.id == "browser-chrome").unwrap();
    assert!(!chrome.available, "running browser must be unavailable");
    assert!(chrome.reason.contains("is open"));
    assert!(chrome.name.starts_with("Web browser cache"), "no hardcoded brand name");

    // 2. System scan
    let sys_rep = categories::scan_run::<fn(usize, usize, &str)>(&ctx, Some("/"), true, None, None).unwrap();
    let kernels = sys_rep.categories.iter().find(|c| c.id == "kernels").unwrap();
    let krows = kernels.kernels();
    assert_eq!(krows.len(), 3);
    assert!(krows.iter().find(|k| k.version == "6.8.0-50").unwrap().blocked); // running
    assert!(krows.iter().find(|k| k.version == "6.8.0-45").unwrap().blocked); // fallback
    assert!(!krows.iter().find(|k| k.version == "6.8.0-40").unwrap().blocked); // removable
    assert_eq!(kernels.offered_kernels_size(), (90000 + 30000) * 1024);

    // 3. Plan with kernels & journal
    let mut opts = HashMap::new();
    opts.insert("journal".into(), json!({"vacuum_size": "100M"}));
    opts.insert(
        "kernels".into(),
        json!({"versions": ["6.8.0-40", "6.8.0-45", "6.8.0-50"]}),
    );
    let plan = categories::plan_run(
        &ctx,
        &["thumbnails".into(), "journal".into(), "kernels".into()],
        Some("/"),
        &opts,
    )
    .unwrap();
    assert_eq!(plan.get("deletes_nothing").and_then(Value::as_bool), Some(true));
    let kplan = plan["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == "kernels")
        .unwrap();
    assert_eq!(kplan["chosen"].as_array().unwrap().len(), 1);
    assert_eq!(kplan["chosen"][0]["version"], "6.8.0-40");
    assert_eq!(kplan["refused"], json!(["6.8.0-45", "6.8.0-50"]));

    // Invalid journal size refused
    let mut bad_opts = HashMap::new();
    bad_opts.insert("journal".into(), json!({"vacuum_size": "7K"}));
    assert!(categories::plan_run(&ctx, &["journal".into()], Some("/"), &bad_opts).is_err());

    // 4. Real clean in clean sandbox env
    let res = categories::clean_run::<fn(&str, u64)>(
        &ctx,
        &[
            "thumbnails".into(),
            "temp".into(),
            "shell-logs".into(),
            "browser-chrome".into(),
        ],
        &HashMap::new(),
        None,
        None,
    )
    .unwrap();
    assert!(!sb.home.join(".cache/thumbnails/large/thumb.png").exists());
    assert!(!old_tmp.exists(), "old temp file should be cleaned");
    assert!(fresh_tmp.exists(), "fresh temp file must stay");
    assert!(x11_tmp.exists(), ".X11-unix must stay");
    assert!(!old_log.exists(), "old shell log should be cleaned");
    // Running browser cache was skipped!
    assert!(sb.home.join(".cache/google-chrome/Cache/c0").exists());
    let br_res = res.iter().find(|r| r.id == "browser-chrome").unwrap();
    assert_eq!(br_res.skipped, vec!["browser-chrome"]);
    assert!(sb.home.join("Desktop/notes.txt").exists(), "decoy intact");
}

#[test]
fn test_xdg_desktop_cache_is_fenced_and_greyed() {
    let sb = Sandbox::new("xdg_fence");
    sb.put_file(&sb.home.join("Desktop/thumbnails/keep.png"), 4096);
    let desktop = sb.home.join("Desktop").to_string_lossy().into_owned();
    let ctx = sb.ctx(true, &[("XDG_CACHE_HOME", &desktop), ("XDG_DATA_HOME", "/")]);
    assert_eq!(ctx.data_home(), format!("{}/.local/share", sb.home.display()));
    let (_meta, scan) = categories::scan_one("thumbnails", &ctx);
    assert!(!scan.available);
    assert!(scan.reason.contains("visible folder"));
    let res = categories::clean_run::<fn(&str, u64)>(
        &ctx,
        &["thumbnails".into()],
        &HashMap::new(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(res[0].files, 0);
    assert!(sb.home.join("Desktop/thumbnails/keep.png").exists());
}

#[test]
fn test_storage_sense_old_trash_and_settings() {
    let sb = Sandbox::new("sense");
    let ctx = sb.ctx(true, &[]);
    assert_eq!(sense::load_settings(&ctx).storage_sense, false);

    // Plant one old trash item (DeletionDate 40 days ago) and one recent (2 days ago)
    let files = sb.home.join(".local/share/Trash/files");
    let info = sb.home.join(".local/share/Trash/info");
    sb.put_file(&files.join("ancient.txt"), 4096);
    sb.put_file(&files.join("recent.txt"), 4096);
    // fixed_now = 1_760_000_000 (Oct 2025): 2025-08-01 is >60d old, 2025-10-08 is ~1d old
    fs::write(
        info.join("ancient.txt.trashinfo"),
        "[Trash Info]\nPath=/home/user/ancient.txt\nDeletionDate=2025-08-01T10:00:00\n",
    )
    .unwrap();
    fs::write(
        info.join("recent.txt.trashinfo"),
        "[Trash Info]\nPath=/home/user/recent.txt\nDeletionDate=2025-10-08T10:00:00\n",
    )
    .unwrap();

    // Dry-run plans ancient.txt only
    let dry = sense::run(&ctx, true, false);
    assert_eq!(dry["planned_items"], 1);
    assert!(files.join("ancient.txt").exists());

    // Toggle on and run
    let (cfg, _) = sense::save_setting(&ctx, "storage_sense", "true").unwrap();
    assert!(cfg.storage_sense);
    let ran = sense::run(&ctx, false, false);
    assert_eq!(ran["ran"], true);
    assert_eq!(ran["items_removed"], 1);
    assert!(!files.join("ancient.txt").exists());
    assert!(!info.join("ancient.txt.trashinfo").exists());
    assert!(files.join("recent.txt").exists());

    // Out-of-range settings rejected
    assert!(sense::save_setting(&ctx, "trash_days", "0").is_err());
    assert!(sense::save_setting(&ctx, "low_space_percent", "99").is_err());
}

#[test]
fn test_cli_arg_parsing() {
    let to_vec = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    let p = cli::parse_args(&to_vec(&["--scan", "--json", "--system", "--drive", "/"])).unwrap();
    assert_eq!(p.mode, CliMode::Scan);
    assert!(p.json && p.system && p.drive.as_deref() == Some("/"));

    let p2 = cli::parse_args(&to_vec(&[
        "--plan",
        "--only",
        "thumbnails,journal",
        "--journal",
        "100M",
        "--kernel",
        "6.8.0-40",
    ]))
    .unwrap();
    assert_eq!(p2.mode, CliMode::Plan);
    assert_eq!(p2.only.unwrap(), vec!["thumbnails", "journal"]);
    assert_eq!(p2.journal.as_deref(), Some("100M"));
    assert_eq!(p2.kernels, vec!["6.8.0-40"]);

    let p3 = cli::parse_args(&to_vec(&["--standalone", "--theme", "light", "--drive=/"])).unwrap();
    assert_eq!(p3.mode, CliMode::Gui);
    assert!(p3.standalone);
    assert_eq!(p3.theme_override.as_deref(), Some("light"));
    assert_eq!(p3.drive.as_deref(), Some("/"));

    assert_eq!(cli::parse_args(&to_vec(&["--scan", "--list"])).unwrap_err(), 2);
    assert_eq!(cli::parse_args(&to_vec(&["--bogus"])).unwrap_err(), 2);
}

#[test]
fn test_icons_and_theme_palettes() {
    let dark = Palette::for_mode(false, "#0078d7");
    let light = Palette::for_mode(true, "#0078d7");
    assert!(!dark.light);
    assert!(light.light);
    assert_eq!(dark.dialog, dark.tok.canvas);
    assert_eq!(dark.card, dark.tok.card);
    assert_eq!(light.dialog, (0xf5, 0xf6, 0xf9));
    assert_eq!(light.card, (0xff, 0xff, 0xff));
    assert_eq!(dark.tok.r_card, 12);
    assert_eq!(dark.tok.r_input, 10);
    assert_eq!(dark.tok.r_pill, 999);
    assert_ne!(dark.dialog, light.dialog);
    assert_ne!(dark.warn_text, dark.card);
    assert_ne!(light.warn_text, light.card);
    assert_eq!(dark.category_color("trash"), dark.danger);
    assert_eq!(dark.category_color("browser-chrome"), dark.accent);

    let mut cache = IconCache::new();
    let all = [
        CleanupIcon::App,
        CleanupIcon::Drive,
        CleanupIcon::Trash,
        CleanupIcon::Files,
        CleanupIcon::Pictures,
        CleanupIcon::Web,
        CleanupIcon::Crash,
        CleanupIcon::Code,
        CleanupIcon::Package,
        CleanupIcon::Shield,
        CleanupIcon::Programs,
        CleanupIcon::Snapshots,
        CleanupIcon::Warning,
    ];
    for ic in all {
        let pm = cache.get(ic, 32, dark.text);
        assert_eq!((pm.w, pm.h), (32, 32));
        assert!(pm.rgba.chunks_exact(4).any(|px| px[3] > 0), "empty icon {ic:?}");
    }
}

#[test]
fn test_kernel_pkg_parsing_and_fallbacks() {
    assert_eq!(
        categories::parse_kernel_pkg_version("linux-image-6.8.0-40-generic").as_deref(),
        Some("6.8.0-40")
    );
    assert_eq!(
        categories::parse_kernel_pkg_version("linux-modules-nvidia-550-6.8.0-45-generic").as_deref(),
        Some("6.8.0-45")
    );
    assert_eq!(
        categories::parse_kernel_pkg_version("linux-firmware"),
        None
    );

    let imgs = vec![
        "6.8.0-30".to_string(),
        "6.8.0-40".to_string(),
        "6.8.0-50".to_string(),
    ];
    // Booted from 6.8.0-50 -> fallback is 6.8.0-40
    let fb = categories::kernel_fallbacks(&imgs, "6.8.0-50");
    assert_eq!(fb, HashSet::from(["6.8.0-40".to_string()]));
    // Booted from custom kernel -> newest two stay
    let fb2 = categories::kernel_fallbacks(&imgs, "6.12.0-custom");
    assert_eq!(
        fb2,
        HashSet::from(["6.8.0-50".to_string(), "6.8.0-40".to_string()])
    );
    assert!(guard::normal("/tmp/foo"));
    assert!(!guard::normal("/tmp/../foo"));
}
