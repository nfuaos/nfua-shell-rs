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
    assert!(run.lines().iter().any(|l| l.ends_with(&format!("{undo} ro true"))));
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
    let _lock = JobLock::take(&g.r.config(), Duration::ZERO).unwrap();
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
