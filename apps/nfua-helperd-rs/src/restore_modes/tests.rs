use super::*;
use crate::runner::Output;
use crate::testing::{fail, ok, temp_root, MockRunner, TempRoot};
use std::sync::Mutex;

const EXT4: &str = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n";
const BTRFS: &str = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n";
const GIG: u64 = 1 << 30;
const STATE: &str = "/var/lib/nfua-restore";

fn root(tag: &str, mounts: &str, settings: &str) -> TempRoot {
    let r = temp_root(tag);
    r.write("/proc/1/mountinfo", mounts);
    r.write("/proc/sys/kernel/osrelease", "7.0.0-1-generic\n");
    r.write("/proc/cmdline", "BOOT_IMAGE=/vmlinuz root=UUID=aa ro quiet\n");
    r.write("/etc/nfua-restore/restore.json", settings);
    r.write("/etc/fstab", "UUID=aa / ext4 defaults 0 1\n");
    r.write("/etc/version", "v1");
    r.write("/usr/bin/x", "");
    r.write("/var/lib/dpkg/status", "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.2\n");
    r.write("/home/x", "");
    r.write("/usr/lib/systemd/system/nfua-restore-boot.service", "");
    r
}

/// Copies files below `from` into `to` (what rsync and cp would do for these small trees).
fn copy_tree(from: &Path, to: &Path) {
    let Ok(list) = fs::read_dir(from) else { return };
    fs::create_dir_all(to).unwrap();
    for e in list.flatten() {
        let (a, b) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_tree(&a, &b);
        } else {
            fs::copy(&a, &b).unwrap();
        }
    }
}

/// A system tree in `dir` that remembers the version of the system it was taken from.
fn fill(dir: &Path, version: &str) {
    for (f, t) in [
        ("etc/fstab", "UUID=aa / ext4 defaults 0 1\n"),
        ("etc/version", version),
        ("usr/bin/x", ""),
        ("var/lib/dpkg/status", "Package: bash\nStatus: install ok installed\nArchitecture: amd64\nVersion: 5.2\n"),
    ] {
        let p = dir.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, t).unwrap();
    }
}

/// rsync and friends on the fake system. `broken` = the restore copies of these sources fail.
fn system(r: &TempRoot, broken: Arc<Mutex<Vec<String>>>) -> Arc<MockRunner> {
    let top = r.path("/");
    MockRunner::new(move |t, a| match t {
        Tool::Rsync if a.contains(&"--delete") => {
            let (src, dst) = (a[a.len() - 2], a[a.len() - 1]);
            if broken.lock().unwrap().iter().any(|b| src.contains(b.as_str())) {
                return Ok(Output { ok: false, code: Some(23), stderr: "some files could not be written".into(), ..Output::default() });
            }
            copy_tree(Path::new(src), Path::new(dst));
            ok("  10  50%  1MB/s\rNumber of regular files transferred: 7\n")
        }
        Tool::Rsync => {
            let version = fs::read_to_string(top.join("etc/version")).unwrap_or_default();
            fill(Path::new(a[a.len() - 1]), &version);
            ok("Number of files: 10\n")
        }
        Tool::Blkid => ok("DEVNAME=/dev/sda1\nUUID=AA\nTYPE=ext4\n"),
        Tool::Du => ok("4096\t/x\n"),
        _ => ok(""),
    })
}

struct Rig {
    r: TempRoot,
    run: Arc<MockRunner>,
    said: Arc<Mutex<Vec<String>>>,
    broken: Arc<Mutex<Vec<String>>>,
    env: Vec<(String, String)>,
    euid: u32,
}

impl Rig {
    fn new(tag: &str, mounts: &str, settings: &str) -> Self {
        let r = root(tag, mounts, settings);
        let broken = Arc::new(Mutex::new(Vec::new()));
        let run = system(&r, broken.clone());
        Rig { r, run, said: Arc::default(), broken, env: Vec::new(), euid: 1000 }
    }

    fn job(&self) -> Job {
        let said = self.said.clone();
        Job {
            cfg: self.r.config(),
            runner: self.run.clone(),
            disk: Arc::new(|| Ok((200 * GIG, 100 * GIG))),
            env: self.env.clone(),
            euid: self.euid,
            log: Arc::new(move |t: &str| said.lock().unwrap().push(t.to_string())),
        }
    }

    fn points(&self) -> Points {
        self.job().points()
    }

    fn make_point(&self, kind: &str) -> String {
        let m = self.points().create("A point", kind, false, &|_, _, _| {}, &|| false).unwrap();
        m["id"].as_str().unwrap().to_string()
    }

    fn json(&self, p: &str) -> Value {
        serde_json::from_str(&self.r.read(p)).unwrap_or(Value::Null)
    }

    fn pend(&self, id: &str) {
        self.r.write(&format!("{STATE}/pending.json"), &json!({"id": id, "requested": 1.0, "by_uid": 1000, "engine": "rsync"}).to_string());
    }
}

// ---- --restore-boot

#[test]
fn boot_with_nothing_pending_is_an_instant_no_op() {
    let g = Rig::new("rb-none", EXT4, "{\"enabled\": true}");
    assert_eq!(g.job().boot(), 0);
    assert!(g.run.lines().is_empty());
    assert!(!g.r.path(STATE).exists(), "not even the state folder is made");
    assert!(g.said.lock().unwrap().is_empty());
}

#[test]
fn boot_carries_a_pending_restore_out_with_an_undo_point() {
    let g = Rig::new("rb-apply", EXT4, "{\"enabled\": true}");
    let id = g.make_point("Manual");
    g.r.write("/etc/version", "v2");
    g.pend(&id);
    assert_eq!(g.job().boot(), 0);
    // The system is back to v1; the undo point holds v2.
    assert_eq!(g.r.read("/etc/version"), "v1");
    let res = g.json(&format!("{STATE}/last-result.json"));
    assert_eq!((&res["ok"], &res["changed"], &res["attempt"], &res["interrupted_before"]), (&json!(true), &json!(true), &json!(1), &json!(false)));
    assert_eq!((&res["by_uid"], &res["id"]), (&json!(1000), &json!(id)));
    let undo = res["undo_id"].as_str().unwrap();
    assert_ne!(undo, id);
    assert_eq!(g.r.read(&format!("{STATE}/snapshots/{undo}/root/etc/version")), "v2");
    assert_eq!(g.json(&format!("{STATE}/points/{undo}/point.json"))["type"], "Undo");
    assert!(!g.r.path(&format!("{STATE}/pending.json")).exists() && !g.r.path(&format!("{STATE}/running.json")).exists());
    // The restore copy keeps the restore system, the personal folders and the points themselves.
    let lines = g.run.lines();
    let restore = lines.iter().find(|l| l.contains("--delete")).unwrap();
    for keep in ["--exclude=/home/*", "--exclude=/var/lib/nfua-restore/*", "--exclude=/etc/nfua-restore/*", "--exclude=/usr/libexec/nfua/nfua-helperd"] {
        assert!(restore.contains(keep), "{keep}");
    }
    assert_eq!(lines.last().unwrap(), "Systemctl --no-block reboot");
    assert!(g.r.read(&format!("{STATE}/changes.log")).contains(&format!("restored {id} (undo point {undo})")));
    // The restored point is never pruned while it is restored, and stays listed.
    assert!(g.points().get(&id).is_some());
}

#[test]
fn a_failed_restore_puts_the_undo_point_back() {
    let g = Rig::new("rb-fail", EXT4, "{\"enabled\": true}");
    let id = g.make_point("Manual");
    g.r.write("/etc/version", "v2");
    g.pend(&id);
    g.broken.lock().unwrap().push(format!("snapshots/{id}/"));
    let res = g.job().boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"], &res["reboot"]), (&json!(false), &json!(false), &json!(false)));
    assert!(res["message"].as_str().unwrap().contains("Your system was put back; nothing was changed"));
    assert_eq!(g.r.read("/etc/version"), "v2");
    // And when the way back fails too, it says so and names the undo point.
    g.pend(&id);
    g.broken.lock().unwrap().push("snapshots/".into());
    let res = g.job().boot_run().unwrap();
    assert_eq!((&res["changed"], &res["reboot"]), (&json!(true), &json!(true)));
    assert!(res["message"].as_str().unwrap().contains(res["undo_id"].as_str().unwrap()));
}

#[test]
fn boot_refusals_never_change_the_system() {
    let g = Rig::new("rb-refuse", EXT4, "{\"enabled\": true}");
    let id = g.make_point("Manual");
    // A damaged point: refused, the schedule is cleared, the reason is written down.
    fs::remove_dir_all(g.r.path(&format!("{STATE}/snapshots/{id}/root/var/lib/dpkg"))).unwrap();
    g.pend(&id);
    let before = g.run.lines().len();
    let res = g.job().boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"]), (&json!(false), &json!(false)));
    assert!(res["message"].as_str().unwrap().starts_with("The restore did not start"));
    assert!(!g.run.lines()[before..].iter().any(|l| l.contains("--delete")));
    assert!(!g.r.path(&format!("{STATE}/pending.json")).exists());
    // Garbage in pending.json is not a path.
    g.r.write(&format!("{STATE}/pending.json"), "{\"id\": \"../../etc\"}");
    assert_eq!(g.job().boot_run().unwrap()["changed"], false);
    // The boot option leaves it pending.
    g.pend(&id);
    g.r.write("/proc/cmdline", "quiet nfua-restore.skip\n");
    assert_eq!(g.job().boot_run().unwrap()["skipped"], true);
    assert!(g.r.path(&format!("{STATE}/pending.json")).exists());
}

#[test]
fn an_interrupted_restore_is_tried_twice_then_given_up() {
    let g = Rig::new("rb-twice", EXT4, "{\"enabled\": true}");
    let id = g.make_point("Manual");
    let undo = g.make_point("Undo");
    g.r.write(&format!("{STATE}/running.json"), &json!({"id": id, "attempt": 1, "undo_id": undo, "by_uid": 1000}).to_string());
    let before = g.points().all().len();
    let res = g.job().boot_run().unwrap();
    // The second attempt reuses the undo point made the first time.
    assert_eq!((&res["ok"], &res["attempt"], &res["interrupted_before"], &res["undo_id"]), (&json!(true), &json!(2), &json!(true), &json!(undo)));
    assert_eq!(g.points().all().len(), before);
    g.r.write(&format!("{STATE}/running.json"), &json!({"id": id, "attempt": 2, "undo_id": undo}).to_string());
    let res = g.job().boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"], &res["attempt"]), (&json!(false), &json!(true), &json!(3)));
    assert!(res["message"].as_str().unwrap().contains("given up"));
    assert!(!g.r.path(&format!("{STATE}/running.json")).exists());
}

#[test]
fn the_guard_keeps_automation_away_from_the_real_system() {
    let mut g = Rig::new("rb-guard", EXT4, "{\"enabled\": true}");
    g.env = vec![("CLAUDECODE".into(), "1".into())];
    // A test root and a test state folder: allowed.
    assert!(g.job().guard(true).is_ok());
    // The real /var/lib, or the real system tree: refused, also for root.
    g.euid = 0;
    let mut real_state = g.job();
    real_state.cfg.state_base = "/var/lib".into();
    assert!(real_state.guard(false).unwrap_err().contains("automation"));
    let mut real_root = g.job();
    real_root.cfg.root = "/".into();
    real_root.cfg.state_base = g.r.path("/state");
    assert!(real_root.guard(true).is_err());
    assert!(real_root.guard(false).is_ok());
    g.env = vec![("ANTIGRAVITY_AGENT".into(), "1".into())];
    let mut a = g.job();
    a.cfg.state_base = "/var/lib/x".into();
    assert!(a.guard(false).is_err());
    // Without automation: only root touches the real places.
    g.env.clear();
    g.euid = 1000;
    let mut user = g.job();
    user.cfg.state_base = "/var/lib".into();
    assert!(user.guard(false).unwrap_err().contains("root"));
    user.euid = 0;
    assert!(user.guard(false).is_ok());
    // A pending restore under automation with the real tree: refused, nothing run.
    g.env = vec![("CLAUDECODE".into(), "1".into())];
    let id = g.make_point("Manual");
    g.pend(&id);
    let mut j = g.job();
    j.cfg.root = "/".into();
    j.cfg.state_base = g.r.path("/var/lib");
    let before = g.run.lines().len();
    assert_eq!(j.boot(), 3);
    assert_eq!(g.run.lines().len(), before);
    assert!(g.r.path(&format!("{STATE}/pending.json")).exists());
}

#[test]
fn a_btrfs_restore_swaps_the_subvolume_and_keeps_the_old_one() {
    let g = Rig::new("rb-btrfs", BTRFS, "{\"enabled\": true}");
    let top = g.r.path("/run/nfua-restore/top");
    fill(&top.join("@"), "v1");
    fs::create_dir_all(top.join("@/var/lib/machines/box")).unwrap();
    fs::write(top.join("@/var/lib/machines/box/disk"), "data").unwrap();
    fs::create_dir_all(top.join("@/var/log")).unwrap();
    fs::write(top.join("@/var/log/syslog"), "today").unwrap();
    let run = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
            let (src, dst) = (a[a.len() - 2], a[a.len() - 1]);
            if a.contains(&"-r") {
                fill(Path::new(dst), &fs::read_to_string(Path::new(src).join("etc/version")).unwrap());
            } else {
                copy_tree(Path::new(src), Path::new(dst));
            }
            ok("")
        }
        (Tool::Btrfs, Some("subvolume")) if a[1] == "list" => ok("ID 9 gen 1 top level 5 path @/var/lib/machines/box\n"),
        (Tool::Btrfs, Some("subvolume")) if a[1] == "delete" => {
            fs::remove_dir_all(a[2]).unwrap();
            ok("")
        }
        (Tool::Cp, _) => {
            let (src, dst) = (Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            if src.is_dir() { copy_tree(src, dst) } else { fs::copy(src, dst).map(drop).unwrap() }
            ok("")
        }
        (Tool::Blkid, _) => ok("UUID=AA\n"),
        _ => ok(""),
    });
    let mut job = g.job();
    job.runner = run.clone();
    let p = job.points();
    assert_eq!(p.kind, points::Kind::Btrfs);
    let id = p.create("Before", "Manual", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    fs::write(top.join("@/etc/version"), "v2").unwrap();
    fs::create_dir_all(top.join("@/etc/nfua-restore")).unwrap();
    fs::write(top.join("@/etc/nfua-restore/restore.json"), "{\"enabled\": true, \"keep_count\": 7}").unwrap();
    g.pend(&id);
    let res = job.boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"], &res["reboot"]), (&json!(true), &json!(true), &json!(true)), "{res}");
    let undo = res["undo_id"].as_str().unwrap();
    // The new @ is the point; the old @ is the undo point.
    assert_eq!(fs::read_to_string(top.join("@/etc/version")).unwrap(), "v1");
    assert_eq!(fs::read_to_string(top.join(format!("@nfua-restore/{undo}/etc/version"))).unwrap(), "v2");
    // Kept paths, logs and container data come along.
    assert!(fs::read_to_string(top.join("@/etc/nfua-restore/restore.json")).unwrap().contains("keep_count"));
    assert_eq!(fs::read_to_string(top.join("@/var/log/syslog")).unwrap(), "today");
    assert_eq!(fs::read_to_string(top.join("@/var/lib/machines/box/disk")).unwrap(), "data");
    assert!(!top.join("@.nfua-new").exists());
    // The restored system finds the result and its undo point.
    let next = top.join("@/var/lib/nfua-restore");
    assert_eq!(serde_json::from_str::<Value>(&fs::read_to_string(next.join("last-result.json")).unwrap()).unwrap()["undo_id"], json!(undo));
    assert!(next.join(format!("points/{undo}/point.json")).is_file());
    // The old @ is never made read-only while it may still be the mounted root ...
    assert!(!run.lines().iter().any(|l| l.ends_with(&format!("{undo} ro true"))), "{:?}", run.lines());
    // ... the next start seals it, once it is not `/` any more.
    assert_eq!(job.points().seal_pending(), [undo]);
    assert!(run.lines().iter().any(|l| l.ends_with(&format!("{undo} ro true"))));
    assert!(job.points().seal_pending().is_empty(), "sealed once");
}

#[test]
fn btrfs_separate_boot_skips_update_grub_keeps_orphan_and_preserves_pending_on_running_fail() {
    // 1. Separate /boot on btrfs restore uses --delay-updates --delete-after --fsync and NEVER runs update-grub.
    let mut r_btrfs = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n".to_string();
    r_btrfs += "3 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n";
    let g = Rig::new("rb-btrfs-boot", &r_btrfs, "{\"enabled\": true}");
    let top = g.r.path("/run/nfua-restore/top");
    fill(&top.join("@"), "v1");
    fs::create_dir_all(top.join("@/usr/lib/modules/7.0.0-1-generic")).unwrap();
    fs::write(top.join("@/usr/lib/modules/7.0.0-1-generic/modules.dep"), "").unwrap();
    g.r.write("/boot/vmlinuz-7.0.0-1-generic", "oldboot");
    g.r.write("/boot/initrd.img-7.0.0-1-generic", "oldinitrd");
    g.r.write("/boot/grub/grub.cfg", "menuentry 'old' {}\n");
    // Leftover staging directory must be renamed to .orphan-<uid>, not deleted via btrfs subvolume delete.
    fs::create_dir_all(top.join("@.nfua-new")).unwrap();
    let run = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
            let (src, dst) = (a[a.len() - 2], a[a.len() - 1]);
            copy_tree(Path::new(src), Path::new(dst));
            ok("")
        }
        (Tool::Cp, _) => {
            let (src, dst) = (Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            if src.is_dir() { copy_tree(src, dst) } else { fs::copy(src, dst).map(drop).unwrap() }
            ok("")
        }
        (Tool::Rsync, _) => {
            copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            ok("")
        }
        (Tool::Blkid, _) => ok("UUID=AA\n"),
        _ => ok(""),
    });
    let mut job = g.job();
    job.runner = run.clone();
    let id = job.points().create("Before", "Manual", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    fs::write(top.join("@/etc/version"), "v2").unwrap();
    g.pend(&id);
    let res = job.boot_run().unwrap();
    assert_eq!(res["ok"], json!(true));
    assert!(!run.lines().iter().any(|l| l.starts_with("UpdateGrub")));
    assert!(run.lines().iter().any(|l| l.contains("--delay-updates --delete-after --fsync")));
    assert!(fs::read_dir(top.join("@nfua-restore")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".orphan-")));

    // 2. If running.json cannot be written, boot_run aborts WITHOUT removing pending.json.
    let g2 = Rig::new("rb-run-err", EXT4, "{\"enabled\": true}");
    let id2 = g2.make_point("Manual");
    g2.pend(&id2);
    // Block creating running.json by planting a non-empty directory at running.json.
    fs::create_dir_all(g2.r.path(&format!("{STATE}/running.json/keep"))).unwrap();
    let res2 = g2.job().boot_run().unwrap();
    assert_eq!((&res2["ok"], &res2["changed"], &res2["reboot"]), (&json!(false), &json!(false), &json!(false)));
    assert!(g2.r.path(&format!("{STATE}/pending.json")).is_file(), "pending.json must remain when running.json fails");

    // 3. Post-swap failure on btrfs invokes put_back via atomic exchange(), restores @ to v2, and removes .failed-<uid>.
    let mut r_btrfs2 = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n".to_string();
    r_btrfs2 += "3 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n";
    let g3 = Rig::new("rb-putback", &r_btrfs2, "{\"enabled\": true}");
    let top3 = g3.r.path("/run/nfua-restore/top");
    fill(&top3.join("@"), "v1");
    fs::create_dir_all(top3.join("@/usr/lib/modules/7.0.0-1-generic")).unwrap();
    fs::write(top3.join("@/usr/lib/modules/7.0.0-1-generic/modules.dep"), "").unwrap();
    g3.r.write("/boot/vmlinuz-7.0.0-1-generic", "oldboot");
    g3.r.write("/boot/initrd.img-7.0.0-1-generic", "oldinitrd");
    g3.r.write("/boot/grub/grub.cfg", "menuentry 'old' {}\n");
    let fail_once = std::sync::atomic::AtomicBool::new(true);
    let run3 = MockRunner::new(move |t, a| match (t, a.first().copied()) {
        (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
            copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            ok("")
        }
        (Tool::Btrfs, Some("subvolume")) if a[1] == "delete" => {
            fs::remove_dir_all(a[2]).unwrap();
            ok("")
        }
        (Tool::Cp, _) => {
            let (src, dst) = (Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            if src.is_dir() { copy_tree(src, dst) } else { fs::copy(src, dst).map(drop).unwrap() }
            ok("")
        }
        (Tool::Rsync, _) => {
            let dst = a[a.len() - 1];
            if dst.ends_with("/boot/")
                && a.contains(&"--delete-after")
                && fail_once.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return fail("boot restore disk full");
            }
            copy_tree(Path::new(a[a.len() - 2]), Path::new(dst));
            ok("")
        }
        (Tool::Blkid, _) => ok("UUID=AA\n"),
        _ => ok(""),
    });
    let mut job3 = g3.job();
    job3.runner = run3.clone();
    let id3 = job3.points().create("Before", "Manual", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    fs::write(top3.join("@/etc/version"), "v2").unwrap();
    g3.pend(&id3);
    let res3 = job3.boot_run().unwrap();
    assert_eq!((&res3["ok"], &res3["changed"]), (&json!(false), &json!(false)));
    assert_eq!(fs::read_to_string(top3.join("@/etc/version")).unwrap(), "v2");
    assert!(run3.lines().iter().any(|l| l.starts_with("Btrfs subvolume delete") && l.contains(".failed-")));
}

// ---- --restore-scheduled

#[test]
fn scheduled_points_only_when_chosen_and_due() {
    let g = Rig::new("rs-off", EXT4, "{\"enabled\": true}");
    assert_eq!(g.job().scheduled().unwrap_err(), "no schedule chosen");
    g.r.write("/etc/nfua-restore/restore.json", "{\"enabled\": false, \"schedule\": \"daily\"}");
    assert_eq!(g.job().scheduled().unwrap_err(), "system protection is off");
    assert!(g.run.lines().is_empty() && !g.r.path(STATE).exists());

    g.r.write("/etc/nfua-restore/restore.json", "{\"enabled\": true, \"schedule\": \"weekly\"}");
    let m = g.job().scheduled().unwrap();
    assert_eq!((&m["type"], &m["description"]), (&json!("Scheduled"), &json!("Scheduled restore point")));
    assert!(g.job().scheduled().unwrap_err().starts_with("the newest point is recent enough"));
}

#[test]
fn scheduled_points_wait_for_game_mode_and_a_running_restore() {
    let g = Rig::new("rs-wait", EXT4, "{\"enabled\": true, \"schedule\": \"daily\"}");
    // SAFETY: `geteuid` has no preconditions.
    let me = unsafe { libc::geteuid() };
    g.r.write("/run/systemd/seats/seat0", &format!("ACTIVE=c1\nACTIVE_UID={me}\n"));
    g.r.write(&format!("/run/user/{me}/nfua/gamemode/state.json"), "{\"on\": true}");
    assert_eq!(g.job().scheduled().unwrap_err(), "Game Mode is on");
    // A planted link is never followed.
    fs::remove_file(g.r.path(&format!("/run/user/{me}/nfua/gamemode/state.json"))).unwrap();
    g.r.write("/elsewhere.json", "{\"on\": true}");
    g.r.link(&format!("/run/user/{me}/nfua/gamemode/state.json"), g.r.path("/elsewhere.json").to_str().unwrap());
    assert!(!g.job().gamemode_on());
    g.r.write(&format!("{STATE}/running.json"), "{\"id\": \"20260101-000000\"}");
    assert_eq!(g.job().scheduled().unwrap_err(), "a restore is running");
}

#[test]
fn scheduled_points_apply_the_retention() {
    let g = Rig::new("rs-keep", EXT4, "{\"enabled\": true, \"schedule\": \"daily\", \"keep_count\": 2}");
    let a = g.make_point("Install");
    let b = g.make_point("Manual");
    // Make the newest point old enough for the timer.
    let mut m = g.json(&format!("{STATE}/points/{b}/point.json"));
    m["time"] = json!(1.0);
    g.r.write(&format!("{STATE}/points/{b}/point.json"), &m.to_string());
    let mut m = g.json(&format!("{STATE}/points/{a}/point.json"));
    m["time"] = json!(0.5);
    g.r.write(&format!("{STATE}/points/{a}/point.json"), &m.to_string());
    let c = g.job().scheduled().unwrap()["id"].as_str().unwrap().to_string();
    let ids: Vec<String> = g.points().all().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, [b, c], "the oldest automatic point went first");
}

// ---- --restore-apt-hook

const UPGRADE: &str = "VERSION 3\nAPT::Architecture=amd64\n\nbash 5.1 amd64 same < 5.2 amd64 same **CONFIGURE**\nbash 5.1 amd64 same < 5.2 amd64 same /var/cache/apt/archives/bash_5.2_amd64.deb\n";

#[test]
fn the_apt_hook_is_quiet_when_protection_is_off() {
    let g = Rig::new("ra-off", EXT4, "{}");
    assert_eq!(g.job().apt_hook(UPGRADE).unwrap_err(), "system protection is off");
    g.r.write("/etc/nfua-restore/restore.json", "{\"enabled\": true, \"auto_before_changes\": false}");
    assert_eq!(g.job().apt_hook(UPGRADE).unwrap_err(), "automatic points before changes are off");
    assert!(g.run.lines().is_empty() && g.said.lock().unwrap().is_empty() && !g.r.path(STATE).exists());
}

#[test]
fn the_apt_hook_makes_one_point_before_package_changes() {
    let mut g = Rig::new("ra-on", EXT4, "{\"enabled\": true}");
    let m = g.job().apt_hook(UPGRADE).unwrap();
    assert_eq!((&m["type"], &m["description"]), (&json!("Update"), &json!("Before updating bash")));
    // At most one per rate_minutes.
    assert!(g.job().apt_hook(UPGRADE).unwrap_err().starts_with("a restore point was made 0 minutes ago"));
    // Only configuring: nothing to protect. The caller made its own point: skipped.
    assert!(g.job().apt_hook("VERSION 3\n\nbash 5.1 amd64 same < 5.2 amd64 same **CONFIGURE**\n").is_err());
    g.env = vec![("NFUA_RESTORE_SKIP".into(), "1".into())];
    assert_eq!(g.job().apt_hook(UPGRADE).unwrap_err(), "the caller made its own restore point");
    // A failing copy is reported, never raised: the package manager goes on.
    g.env.clear();
    g.r.write("/etc/nfua-restore/restore.json", "{\"enabled\": true, \"rate_minutes\": 0}");
    let mut j = g.job();
    j.runner = MockRunner::new(|t, _| if t == Tool::Rsync { fail("disk error") } else { ok("") });
    assert!(j.apt_hook(UPGRADE).is_err());
    assert!(g.said.lock().unwrap().last().unwrap().starts_with("NFUA OS: no restore point made"));
    // A held lock (a restore point job of the window) is not waited for.
    let _lock = JobLock::take(&g.r.config(), Duration::from_secs(1)).unwrap();
    assert!(g.job().apt_hook(UPGRADE).unwrap_err().contains("another restore point job"));
}

#[test]
fn package_lists_are_read_and_labelled() {
    let v2 = "VERSION 2\nx\n\nnvidia-driver-595 - < 595.1 **CONFIGURE**\nnvidia-driver-595 - < 595.1 /x.deb\nfoo 1 > 0.9 /y.deb\nold 1 < - **REMOVE**\n";
    let a = parse_hook_input(v2);
    let kinds: Vec<&str> = a.iter().map(|x| x.3).collect();
    assert_eq!(kinds, ["configure", "install", "downgrade", "remove"]);
    assert_eq!(label(&a, None, None), ("Driver", "Before installing nvidia-driver-595; downgrading foo; removing old".to_string()));
    assert_eq!(parse_hook_input("/var/cache/apt/archives/zip_3.0_amd64.deb\n")[0].0, "zip");
    assert_eq!(label(&parse_hook_input(UPGRADE), Some("Settings"), Some("Before a\nchange")), ("Settings", "Before a change".into()));
    // Undo and Scheduled are never taken from the caller.
    assert_eq!(label(&parse_hook_input(UPGRADE), Some("Undo"), None).0, "Update");
    let many = "VERSION 3\n\na 1 x s < 2 x s /a.deb\nb 1 x s < 2 x s /b.deb\nc 1 x s < 2 x s /c.deb\nd 1 x s < 2 x s /d.deb\n";
    assert_eq!(label(&parse_hook_input(many), None, None).1, "Before updating a, b, c and 1 more");
    assert!(parse_hook_input("").is_empty() && parse_hook_input("VERSION 3\nno blank line").is_empty());
}

#[test]
fn btrfs_tx_journal_recovers_from_swapped_phase_without_reswapping() {
    let mut r_btrfs = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n".to_string();
    r_btrfs += "3 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n";
    let g = Rig::new("rb-tx-resume", &r_btrfs, "{\"enabled\": true}");
    let top = g.r.path("/run/nfua-restore/top");
    let store_dir = top.join("@nfua-restore");
    let id = "20261206-100000";
    let uid = "20261206-100500";
    // Simulate state right after swap: `@` is already the restored v1 system, `@nfua-restore/<uid>` is old v2.
    fill(&top.join("@"), "v1");
    fs::create_dir_all(top.join("@/usr/lib/modules/7.0.0-1-generic")).unwrap();
    fs::write(top.join("@/usr/lib/modules/7.0.0-1-generic/modules.dep"), "").unwrap();
    fill(&store_dir.join(id), "v1");
    fs::create_dir_all(store_dir.join(id).join("usr/lib/modules/7.0.0-1-generic")).unwrap();
    fs::write(store_dir.join(id).join("usr/lib/modules/7.0.0-1-generic/modules.dep"), "").unwrap();
    fill(&store_dir.join(uid), "v2");
    // Archived boots for target & undo
    let src_boot = store_dir.join(format!(".nfua-boot-archive-{id}"));
    fs::create_dir_all(src_boot.join("grub")).unwrap();
    fs::write(src_boot.join("vmlinuz-7.0.0-1-generic"), "v1kern").unwrap();
    fs::write(src_boot.join("initrd.img-7.0.0-1-generic"), "v1initrd").unwrap();
    fs::write(src_boot.join("grub/grub.cfg"), "menuentry 'v1' {}\n").unwrap();
    let undo_boot = store_dir.join(format!(".nfua-boot-archive-{uid}"));
    fs::create_dir_all(undo_boot.join("grub")).unwrap();
    fs::write(undo_boot.join("vmlinuz-7.0.0-1-generic"), "v2kern").unwrap();
    fs::write(undo_boot.join("initrd.img-7.0.0-1-generic"), "v2initrd").unwrap();
    fs::write(undo_boot.join("grub/grub.cfg"), "menuentry 'v2' {}\n").unwrap();
    g.r.write("/boot/vmlinuz-7.0.0-1-generic", "v2kern");
    g.r.write("/boot/initrd.img-7.0.0-1-generic", "v2initrd");
    g.r.write("/boot/grub/grub.cfg", "menuentry 'v2' {}\n");
    // Index target point
    g.r.write(
        &format!("{STATE}/points/{id}/point.json"),
        &json!({"id": id, "complete": true, "engine": "btrfs", "description": "Before"}).to_string(),
    );
    // Write durable journal at `swapped` and interrupted running.json with `undo_id: null` (Attempt 1 crash).
    fs::write(
        store_dir.join(".tx.json"),
        json!({
            "id": id, "undo_id": uid, "phase": "swapped",
            "undo_boot_saved": true, "has_src_boot": true,
            "nested": [], "crypttab_fixed": false, "initramfs_rebuilt": false
        })
        .to_string(),
    )
    .unwrap();
    g.r.write(
        &format!("{STATE}/running.json"),
        &json!({"id": id, "attempt": 1, "undo_id": null, "by_uid": 1000}).to_string(),
    );

    let run = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Rsync, _) => {
            copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            ok("")
        }
        (Tool::Blkid, _) => ok("UUID=AA\n"),
        _ => ok(""),
    });
    let mut job = g.job();
    job.runner = run.clone();
    let res = job.boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"], &res["undo_id"], &res["attempt"]), (&json!(true), &json!(true), &json!(uid), &json!(2)), "{res}");
    // Must NOT have snapshotted or re-swapped `@`.
    assert!(!run.lines().iter().any(|l| l.starts_with("Btrfs subvolume snapshot")));
    assert_eq!(fs::read_to_string(top.join("@/etc/version")).unwrap(), "v1");
    assert_eq!(fs::read_to_string(store_dir.join(uid).join("etc/version")).unwrap(), "v2");
    // grub.cfg committed atomically, undo indexed with archived kernels, and `.tx.json` cleaned up.
    assert_eq!(g.r.read("/boot/grub/grub.cfg"), "menuentry 'v1' {}\n");
    let undo_meta: Value = serde_json::from_str(
        &fs::read_to_string(top.join(format!("@/var/lib/nfua-restore/points/{uid}/point.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(undo_meta["kernels"], json!(["7.0.0-1-generic"]));
    assert!(!store_dir.join(".tx.json").exists());
    assert!(!run.lines().iter().any(|l| l.ends_with(&format!("{uid} ro true"))));
    assert_eq!(job.points().seal_pending(), [uid]);
}

#[test]
fn btrfs_crypttab_fix_rebuilds_initramfs_and_fails_closed_on_error() {
    use std::os::unix::fs::PermissionsExt;
    let mounts = "1 0 0:20 /@ / rw - btrfs /dev/mapper/cryptroot rw\n2 1 8:2 / /boot rw - ext4 /dev/sda2 rw\n3 1 0:20 /@home /home rw - btrfs /dev/mapper/cryptroot rw\n";
    let setup_case = |tag: &str, fail_initramfs: bool| {
        let g = Rig::new(tag, mounts, "{\"enabled\": true}");
        let top = g.r.path("/run/nfua-restore/top");
        fill(&top.join("@"), "v1");
        fs::create_dir_all(top.join("@/usr/lib/modules/7.0.0-1-generic")).unwrap();
        fs::write(top.join("@/usr/lib/modules/7.0.0-1-generic/modules.dep"), "").unwrap();
        fs::write(top.join("@/etc/crypttab"), "cryptroot UUID=1111-old none luks,discard\n").unwrap();
        g.r.write("/etc/crypttab", "cryptroot UUID=2222-live none luks,discard\n");
        g.r.write("/boot/vmlinuz-7.0.0-1-generic", "kern");
        g.r.write("/boot/initrd.img-7.0.0-1-generic", "initrd");
        fs::set_permissions(g.r.path("/boot/initrd.img-7.0.0-1-generic"), fs::Permissions::from_mode(0o644)).unwrap();
        g.r.write("/boot/grub/grub.cfg", "menuentry 'NFUA' {}\n");

        let run = MockRunner::new(move |t, a| match (t, a.first().copied()) {
            (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
                copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
                ok("")
            }
            (Tool::Btrfs, Some("subvolume")) if a[1] == "delete" => {
                let _ = fs::remove_dir_all(a[2]);
                ok("")
            }
            (Tool::Cp, _) => {
                let (src, dst) = (Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
                if src.is_dir() { copy_tree(src, dst) } else { fs::copy(src, dst).map(drop).unwrap() }
                ok("")
            }
            (Tool::Rsync, _) => {
                copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
                ok("")
            }
            (Tool::Blkid, _) => ok("UUID=AA\nUUID=2222-live\n"),
            (Tool::UpdateInitramfs, _) => {
                if fail_initramfs {
                    fail("cryptsetup hook failed")
                } else {
                    ok("")
                }
            }
            _ => ok(""),
        });
        let mut job = g.job();
        job.runner = run.clone();
        let id = job.points().create("Before", "Manual", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
        // Update live `@` to v2 with live crypttab UUID while snapshot still has old UUID.
        fs::write(top.join("@/etc/version"), "v2").unwrap();
        fs::write(top.join("@/etc/crypttab"), "cryptroot UUID=2222-live none luks,discard\n").unwrap();
        g.pend(&id);
        (g, job, run, top)
    };

    // 1. Success path: bind-mounts /dev,/proc,/sys,/boot, runs update-initramfs -u -k all, unmounts, tightens initrd to 0600.
    let (g1, job1, run1, top1) = setup_case("rb-luks-ok", false);
    let res1 = job1.boot_run().unwrap();
    assert_eq!(res1["ok"], json!(true), "{res1}");
    let lines = run1.lines();
    assert!(lines.iter().any(|l| l == "UpdateInitramfs -u -k all"), "{lines:?}");
    assert_eq!(lines.iter().filter(|l| l.starts_with("Mount --bind ")).count(), 4);
    assert_eq!(lines.iter().filter(|l| l.starts_with("Umount ")).count(), 4);
    let mode = fs::metadata(g1.r.path("/boot/initrd.img-7.0.0-1-generic")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(fs::read_to_string(top1.join("@/etc/version")).unwrap(), "v1");
    assert!(fs::read_to_string(top1.join("@/etc/crypttab")).unwrap().contains("2222-live"));

    // 2. Failure path: update-initramfs failure fails closed via failed_swap and puts v2 `@` back!
    let (_g2, job2, run2, top2) = setup_case("rb-luks-fail", true);
    let res2 = job2.boot_run().unwrap();
    assert_eq!((&res2["ok"], &res2["changed"]), (&json!(false), &json!(false)), "{res2}");
    assert_eq!(fs::read_to_string(top2.join("@/etc/version")).unwrap(), "v2");
    assert_eq!(run2.lines().iter().filter(|l| l.starts_with("Umount ")).count(), 4);
    assert!(!top2.join("@nfua-restore/.tx.json").exists());
}

#[test]
fn tx_undo_id_mounts_top_volume_and_unmounts_on_drop() {
    use std::os::unix::fs::PermissionsExt;
    let g = Rig::new("rb-tx-mount", BTRFS, r#"{"enabled": true}"#);
    let top = g.r.path("/run/nfua-restore/top");
    let top_for_run = top.clone();
    let run = MockRunner::new(move |t, a| match t {
        Tool::Mount if a.contains(&"subvolid=5") => {
            fs::create_dir_all(top_for_run.join("@")).unwrap();
            fs::create_dir_all(top_for_run.join("@nfua-restore")).unwrap();
            fs::write(
                top_for_run.join("@nfua-restore/.tx.json"),
                r#"{"id":"20260101-010101","undo_id":"20260102-020202","phase":"swapped"}"#,
            )
            .unwrap();
            ok("")
        }
        Tool::Umount => {
            let _ = fs::remove_dir_all(&top_for_run);
            ok("")
        }
        _ => ok(""),
    });
    let mut job = g.job();
    job.runner = run.clone();
    let found = job.points().tx_undo_id("20260101-010101");
    assert_eq!(found.as_deref(), Some("20260102-020202"));
    let lines = run.lines();
    assert!(lines.iter().any(|l| l.starts_with("Mount -o subvolid=5 ")), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("Umount ")), "{lines:?}");
    let run_dir_mode = fs::metadata(g.r.path("/run/nfua-restore")).unwrap().permissions().mode() & 0o7777;
    assert_eq!(run_dir_mode, 0o700);
}

#[test]
fn resumed_btrfs_restore_reconciles_nested_subvolumes_on_rollback() {
    let g = Rig::new("rb-nested-resume", BTRFS, r#"{"enabled": true}"#);
    let top = g.r.path("/run/nfua-restore/top");
    fs::create_dir_all(top.join("@/var/lib/docker")).unwrap();
    fs::write(top.join("@/var/lib/docker/data"), "precious").unwrap();
    fs::create_dir_all(top.join("@/etc")).unwrap();
    fs::create_dir_all(top.join("@/usr/bin")).unwrap();
    fs::create_dir_all(top.join("@/var/lib/nfua-restore")).unwrap();
    fs::create_dir_all(top.join("@nfua-restore/20260101-010101/etc")).unwrap();
    fs::create_dir_all(top.join("@nfua-restore/20260101-010101/usr/bin")).unwrap();
    fs::create_dir_all(top.join("@nfua-restore/20260101-010101/usr/lib")).unwrap();
    fs::create_dir_all(top.join("@nfua-restore/20260101-010101/var/lib/dpkg")).unwrap();
    fs::write(top.join("@nfua-restore/20260101-010101/var/lib/dpkg/status"), "").unwrap();
    fs::write(top.join("@nfua-restore/20260101-010101/etc/fstab"), "UUID=aa / btrfs subvol=@ 0 0\n").unwrap();
    fs::write(top.join("@nfua-restore/20260101-010101/etc/version"), "restored").unwrap();
    g.r.write(
        "/var/lib/nfua-restore/points/20260101-010101/point.json",
        r#"{"id":"20260101-010101","complete":true,"engine":"btrfs","time":1.0}"#,
    );
    fs::create_dir_all(top.join("@nfua-restore/20260102-020202/var/lib")).unwrap();
    fs::create_dir_all(top.join("@nfua-restore/20260102-020202/etc")).unwrap();
    fs::write(top.join("@nfua-restore/20260102-020202/etc/version"), "old-system").unwrap();
    // Simulate crash right after nested subvolume `var/lib/docker` was moved from `undo` into `cur`,
    // in `boot_committed` phase where initramfs rebuild will fail on resume.
    fs::write(
        top.join("@nfua-restore/.tx.json"),
        serde_json::json!({
            "id": "20260101-010101",
            "undo_id": "20260102-020202",
            "phase": "boot_committed",
            "undo_boot_saved": false,
            "has_src_boot": false,
            "nested": ["var/lib/docker"],
            "moved_nested": ["var/lib/docker"],
            "crypttab_fixed": true,
            "initramfs_rebuilt": false,
        })
        .to_string(),
    )
    .unwrap();
    let run = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Blkid, _) => ok("UUID=AA\n"),
        (Tool::UpdateInitramfs, _) => fail("initramfs failed"),
        (Tool::Btrfs, Some("subvolume")) if a.get(1) == Some(&"delete") => {
            let _ = fs::remove_dir_all(a[2]);
            ok("")
        }
        _ => ok(""),
    });
    let mut job = g.job();
    job.runner = run;
    g.r.write("/var/lib/nfua-restore/running.json", r#"{"id":"20260101-010101","attempt":1}"#);
    let res = job.boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"]), (&json!(false), &json!(false)), "{res}");
    // Old system is back as `@` AND `var/lib/docker/data` was moved back into `@`!
    assert_eq!(fs::read_to_string(top.join("@/etc/version")).unwrap(), "old-system");
    assert_eq!(fs::read_to_string(top.join("@/var/lib/docker/data")).unwrap(), "precious");
}

#[test]
fn btrfs_create_respects_cancellation_and_apply_schedule_checks_exit_codes() {
    let g = Rig::new("rb-btrfs-cancel", BTRFS, r#"{"enabled": true}"#);
    let top = g.r.path("/run/nfua-restore/top");
    fs::create_dir_all(top.join("@/etc")).unwrap();
    let run = MockRunner::new(|t, a| match t {
        Tool::Systemctl if a == ["daemon-reload"] => fail("dbus unavailable"),
        Tool::Btrfs if a.first() == Some(&"subvolume") && a.get(1) == Some(&"snapshot") => {
            fs::create_dir_all(a[a.len() - 1]).unwrap();
            ok("")
        }
        Tool::Btrfs if a.first() == Some(&"subvolume") && a.get(1) == Some(&"delete") => {
            let _ = fs::remove_dir_all(a[2]);
            ok("")
        }
        _ => ok(""),
    });
    let mut job = g.job();
    job.runner = run;
    let pts = job.points();
    let err = pts.create("Cancel me", "Manual", false, &|_, _, _| {}, &|| true).unwrap_err();
    assert_eq!(err.kind, crate::error::Kind::Cancelled);
    assert!(pts.all().is_empty());
    let mut cfg_map = serde_json::Map::new();
    cfg_map.insert("enabled".into(), json!(true));
    cfg_map.insert("schedule".into(), json!("daily"));
    assert!(pts.apply_schedule(&cfg_map).is_err());
}

/// The btrfs programs on the fake system: snapshots are copies, deletes remove the folder.
fn btrfs_system() -> Arc<MockRunner> {
    MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
            let (src, dst) = (a[a.len() - 2], a[a.len() - 1]);
            copy_tree(Path::new(src), Path::new(dst));
            ok("")
        }
        (Tool::Btrfs, Some("subvolume")) if a[1] == "delete" => {
            fs::remove_dir_all(a[2]).unwrap();
            ok("")
        }
        (Tool::Cp, _) => {
            let (src, dst) = (Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            if src.is_dir() { copy_tree(src, dst) } else { fs::copy(src, dst).map(drop).unwrap() }
            ok("")
        }
        (Tool::Blkid, _) => ok("UUID=AA\n"),
        _ => ok(""),
    })
}

/// A btrfs system with the current `@` in the top level, accounts and a separate `/var/cache`.
fn identity_rig(tag: &str, settings: &str) -> (Rig, Arc<MockRunner>, PathBuf) {
    let mounts = format!("{BTRFS}3 1 0:20 /@var_cache /var/cache rw - btrfs /dev/sda1 rw\n4 1 8:2 / /boot/efi rw - vfat /dev/sda2 rw\n");
    let g = Rig::new(tag, &mounts, settings);
    let top = g.r.path("/run/nfua-restore/top");
    fill(&top.join("@"), "v1");
    for (f, t) in [
        ("etc/shadow", "u:OLD-HASH:1::::::\n"),
        ("etc/passwd", "u:x:1000:1000::/home/u:/bin/bash\n"),
        ("var/lib/AccountsService/users/u", "[User]\nLanguage=uk_UA\n"),
        ("usr/libexec/nfua/nfua-helperd", "helper v1"),
        ("etc/nfua-restore/restore.json", settings),
    ] {
        let p = top.join("@").join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, t).unwrap();
    }
    // The live debconf database (what the snapshot saves) and @var_cache (what a restore writes).
    g.r.write("/var/cache/debconf/config.dat", "Name: a\nValue: then\n");
    fs::create_dir_all(top.join("@var_cache/debconf")).unwrap();
    (g, btrfs_system(), top)
}

#[test]
fn f3_a_restore_keeps_todays_accounts_and_labels_the_broken_system() {
    let (g, run, top) = identity_rig("rb-identity", "{\"enabled\": true}");
    let mut job = g.job();
    job.runner = run.clone();
    let id = job.points().create("Before", "Update", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    // The snapshot is nested, with debconf saved beside it.
    let store = top.join("@nfua-restore");
    assert!(store.join(&id).join("snapshot/etc/shadow").is_file());
    assert!(store.join(&id).join("extra/debconf/config.dat").is_file());
    // After the point: a new password, a new user, a broken update, a newer debconf answer.
    fs::write(top.join("@/etc/shadow"), "u:NEW-HASH:2::::::\nv:V-HASH:2::::::\n").unwrap();
    fs::write(top.join("@/var/lib/AccountsService/users/v"), "[User]\n").unwrap();
    fs::write(top.join("@/etc/version"), "broken").unwrap();
    fs::write(top.join("@var_cache/debconf/config.dat"), "Name: a\nValue: now\n").unwrap();
    // A failed-start counter is pending on the ESP.
    g.r.write("/boot/efi/EFI/ubuntu/shimx64.efi", "");
    crate::bootmenu::esp_update(&g.r.config(), true, |e| e.set("nfua_tries", "2")).unwrap();
    g.pend(&id);
    let res = job.boot_run().unwrap();
    assert_eq!(res["ok"], true, "{res}");
    // The system is the point again ...
    assert_eq!(fs::read_to_string(top.join("@/etc/version")).unwrap(), "v1");
    // ... but today's accounts stay: the keyring in /home still matches the password.
    assert_eq!(fs::read_to_string(top.join("@/etc/shadow")).unwrap(), "u:NEW-HASH:2::::::\nv:V-HASH:2::::::\n");
    assert!(top.join("@/var/lib/AccountsService/users/v").is_file());
    // Debconf is back in step with the restored dpkg state.
    assert_eq!(fs::read_to_string(top.join("@var_cache/debconf/config.dat")).unwrap(), "Name: a\nValue: then\n");
    // The broken system is kept as the labelled undo point.
    let undo = res["undo_id"].as_str().unwrap();
    let m: Value = serde_json::from_str(&fs::read_to_string(top.join(format!("@/var/lib/nfua-restore/points/{undo}/point.json"))).unwrap()).unwrap();
    assert_eq!((&m["type"], &m["label"]), (&json!("Undo"), &json!(format!("@broken-{undo}"))));
    assert_eq!(m["reason"], json!(format!("rollback to {id}")));
    // The restored system starts normally.
    let env = crate::bootmenu::esp_env(&g.r.config()).unwrap();
    assert_eq!((env.get("nfua_tries"), env.get("nfua_next")), (Some("0"), Some("")));
}

#[test]
fn keep_identity_off_rolls_the_accounts_back_too() {
    let (g, run, top) = identity_rig("rb-identity-off", "{\"enabled\": true, \"keep_identity\": false}");
    let mut job = g.job();
    job.runner = run;
    let id = job.points().create("Before", "Update", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    fs::write(top.join("@/etc/shadow"), "u:NEW-HASH:2::::::\n").unwrap();
    g.pend(&id);
    assert_eq!(job.boot_run().unwrap()["ok"], true);
    assert_eq!(fs::read_to_string(top.join("@/etc/shadow")).unwrap(), "u:OLD-HASH:1::::::\n");
}

#[test]
fn an_emergency_promote_carries_state_but_no_programs() {
    let (g, run, top) = identity_rig("rb-emergency", "{\"enabled\": true}");
    let mut job = g.job();
    job.runner = run;
    let p = job.points();
    let id = p.create("Before", "Update", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    // The broken system brought a broken helper and new settings.
    fs::write(top.join("@/usr/libexec/nfua/nfua-helperd"), "helper BROKEN").unwrap();
    fs::write(top.join("@/etc/nfua-restore/restore.json"), "{\"enabled\": true, \"keep_count\": 3}").unwrap();
    fs::write(top.join("@/etc/shadow"), "u:NEW-HASH:2::::::\n").unwrap();
    let log = |_: &str| {};
    let out = p.restore_with(&id, None, points::CarryPolicy::Emergency, &|_, _, _| {}, &log).unwrap();
    assert_eq!(out.result["ok"], true, "{}", out.result);
    assert_eq!(fs::read_to_string(top.join("@/usr/libexec/nfua/nfua-helperd")).unwrap(), "helper v1", "no programs from a broken @");
    assert!(fs::read_to_string(top.join("@/etc/nfua-restore/restore.json")).unwrap().contains("keep_count"));
    assert_eq!(fs::read_to_string(top.join("@/etc/shadow")).unwrap(), "u:NEW-HASH:2::::::\n");
    // The scheduled policy carries the restore system itself.
    let p2 = job.points();
    let id2 = p2.create("Again", "Update", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    fs::write(top.join("@/usr/libexec/nfua/nfua-helperd"), "helper v3").unwrap();
    let out = p2.restore_with(&id2, None, points::CarryPolicy::Scheduled, &|_, _, _| {}, &log).unwrap();
    assert_eq!(out.result["ok"], true);
    assert_eq!(fs::read_to_string(top.join("@/usr/libexec/nfua/nfua-helperd")).unwrap(), "helper v3");
}

#[test]
fn the_boot_menu_promote_entry_restores_from_the_running_snapshot() {
    let (g, run, top) = identity_rig("rb-promote", "{\"enabled\": true}");
    let mut job = g.job();
    job.runner = run.clone();
    let id = job.points().create("Before", "Update", false, &|_, _, _| {}, &|| false).unwrap()["id"].as_str().unwrap().to_string();
    fs::write(top.join("@/etc/version"), "broken").unwrap();
    let treeid = job.points().get(&id).unwrap()["subvol"]["treeid"].as_u64().unwrap();
    // The machine now runs the snapshot as an overlay from the "restore it now" entry.
    g.r.write("/proc/1/mountinfo", "1 0 0:30 / / rw - overlay overlay rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n");
    let cmd = format!("root=UUID=aa rootflags=subvol=@nfua-restore/{id}/snapshot ro nfua.snapshot={id} nfua.snapshot.mode=promote quiet\n");
    for (mode, tree, cmdline, want) in [
        ("trial", treeid, cmd.clone(), "broken"),
        ("promote", treeid + 1, cmd.clone(), "broken"),
        ("promote", treeid, cmd.replace("mode=promote", "mode=trial"), "broken"),
        ("promote", treeid, cmd.clone(), "v1"),
    ] {
        g.r.write("/proc/cmdline", &cmdline);
        g.r.write(points::TRIAL_FILE, &json!({"id": id, "mode": mode, "device": "/dev/sda1", "treeid": tree}).to_string());
        assert_eq!(job.boot(), 0);
        assert_eq!(fs::read_to_string(top.join("@/etc/version")).unwrap(), want, "{mode} {tree} {cmdline}");
    }
    let res: Value = serde_json::from_str(&fs::read_to_string(top.join("@/var/lib/nfua-restore/last-result.json")).unwrap()).unwrap();
    assert_eq!((&res["ok"], &res["from"]), (&json!(true), &json!("boot-menu")));
    assert!(run.lines().iter().any(|l| l == "Systemctl --no-block reboot"));
    // Automation sessions never promote.
    fs::write(top.join("@/etc/version"), "broken").unwrap();
    let mut j2 = g.job();
    j2.runner = run;
    j2.env = vec![("NFUA_HARNESS".into(), "1".into())];
    j2.cfg.root = "/".into();
    j2.cfg.state_base = g.r.path("/var/lib");
    assert_eq!(j2.boot(), 0, "nothing on a real root that is not in promote mode");
}

/// A swap cut short by a power loss leaves its journal in the snapshot store (outside both roots).
/// The boot step finds it even when neither root has pending.json or running.json, at most three
/// times; afterwards it is left for the user.
#[test]
fn an_interrupted_journal_is_found_outside_both_roots() {
    let v2 = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n\
              5 1 0:20 /@snapshots /.snapshots rw - btrfs /dev/sda1 rw\n";
    let mut g = Rig::new("rb-journal", v2, "{\"enabled\": true}");
    g.euid = 0;
    let (id, undo) = ("20261206-100000", "20261206-100500");
    g.r.write("/.snapshots/.tx.json", &json!({"id": id, "undo_id": undo, "phase": "boot_staged", "opened": 1.0}).to_string());
    assert!(g.job().points().interrupted_journal().is_some());
    for n in 1..=3u64 {
        assert_eq!(g.job().boot(), 0);
        let tx: Value = serde_json::from_str(&g.r.read("/.snapshots/.tx.json")).unwrap();
        assert_eq!(tx["discovered"], n, "the journal is kept and counted");
        let res: Value = serde_json::from_str(&g.r.read(&format!("{STATE}/last-result.json"))).unwrap();
        assert_eq!(res["id"], id, "the boot step carried the interrupted restore on: {res}");
        let _ = fs::remove_file(g.r.path(&format!("{STATE}/last-result.json")));
    }
    // A fourth time: left alone (System Restore shows it).
    assert_eq!(g.job().boot(), 0);
    assert!(!g.r.path(&format!("{STATE}/last-result.json")).exists());
    let said = g.said.lock().unwrap().join("\n");
    assert!(said.contains("keeps failing"), "{said}");
    // A finished journal is nothing to do.
    g.r.write("/.snapshots/.tx.json", &json!({"id": id, "undo_id": undo, "phase": "done"}).to_string());
    assert!(g.job().points().interrupted_journal().is_none());
}

/// A new restore never overwrites the journal of another one that did not finish.
#[test]
fn a_foreign_incomplete_journal_is_never_overwritten() {
    let g = Rig::new("rb-journal-foreign", BTRFS, "{\"enabled\": true}");
    let top = g.r.path("/run/nfua-restore/top");
    fill(&top.join("@"), "v2");
    let store = top.join("@nfua-restore");
    fs::create_dir_all(&store).unwrap();
    let journal = json!({"id": "20261206-100000", "undo_id": "20261206-100500", "phase": "swapped"}).to_string();
    fs::write(store.join(".tx.json"), &journal).unwrap();
    let id = "20261207-090000";
    fill(&store.join(id), "v1");
    g.r.write(&format!("{STATE}/points/{id}/point.json"), &json!({"id": id, "complete": true, "engine": "btrfs", "description": "x"}).to_string());
    let mut job = g.job();
    job.runner = MockRunner::new(|t, _| match t {
        Tool::Blkid => ok("UUID=AA\n"),
        _ => ok(""),
    });
    g.pend(id);
    let res = job.boot_run().unwrap();
    assert_eq!((&res["ok"], &res["changed"]), (&json!(false), &json!(false)), "{res}");
    assert!(res["message"].as_str().unwrap().contains("must finish first"), "{res}");
    assert_eq!(fs::read_to_string(store.join(".tx.json")).unwrap(), journal);
    assert_eq!(fs::read_to_string(top.join("@/etc/version")).unwrap(), "v2", "nothing swapped");
}

/// An undo point that is still mounted somewhere is never sealed; it waits for a later start.
#[test]
fn a_mounted_undo_point_is_not_sealed() {
    let uid = "20261206-100500";
    let mounts = format!("{BTRFS}9 1 0:20 /@nfua-restore/{uid} /mnt/old rw - btrfs /dev/sda1 rw\n");
    let g = Rig::new("rb-seal-mounted", &mounts, "{\"enabled\": true}");
    let top = g.r.path("/run/nfua-restore/top");
    fill(&top.join("@"), "v1");
    let store = top.join("@nfua-restore");
    fill(&store.join(uid), "v2");
    fs::create_dir_all(store.join(".nfua")).unwrap();
    fs::write(store.join(".nfua/seal.json"), json!({"pending": [uid]}).to_string()).unwrap();
    let mut job = g.job();
    let run = MockRunner::new(|_, _| ok(""));
    job.runner = run.clone();
    assert!(job.points().seal_pending().is_empty());
    assert!(!run.lines().iter().any(|l| l.contains("ro true")));
    assert!(fs::read_to_string(store.join(".nfua/seal.json")).unwrap().contains(uid), "still queued");
}
