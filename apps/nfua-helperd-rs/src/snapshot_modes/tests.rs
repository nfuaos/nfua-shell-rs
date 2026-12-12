use super::*;
use crate::runner::Output;
use crate::testing::{ok, temp_root, MockRunner, TempRoot};
use std::sync::Mutex;

const GB: u64 = 1 << 30;
const V2: &str = "1 0 0:20 /@ / rw - btrfs /dev/sda1 rw\n\
                  2 1 0:20 /@home /home rw - btrfs /dev/sda1 rw\n\
                  3 1 0:20 /@var_log /var/log rw - btrfs /dev/sda1 rw\n\
                  4 1 0:20 /@var_cache /var/cache rw - btrfs /dev/sda1 rw\n\
                  5 1 0:20 /@snapshots /.snapshots rw - btrfs /dev/sda1 rw\n\
                  6 1 8:1 / /boot/efi rw - vfat /dev/sda2 rw\n";
const EXT4: &str = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n";
const HOOK: u32 = 500;
const APT: u32 = 300;

fn status(pkgs: &[(&str, &str, &str)]) -> String {
    pkgs.iter()
        .map(|(n, v, s)| format!("Package: {n}\nStatus: install ok {s}\nArchitecture: amd64\nVersion: {v}\n"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn stat(pid: u32, comm: &str, ppid: u32, start: u64) -> String {
    format!("{pid} ({comm}) S {ppid}{} {start} 0 0\n", " 0".repeat(17))
}

/// A btrfs (layout v2) or ext4 system with a process chain hook -> sh -> apt-get -> sudo -> bash.
fn system(tag: &str, mounts: &str, settings: &str) -> TempRoot {
    let r = temp_root(tag);
    r.write("/proc/1/mountinfo", mounts);
    r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
    r.write("/proc/sys/kernel/random/boot_id", "b007\n");
    r.write("/proc/cmdline", "BOOT_IMAGE=/@/boot/vmlinuz-7.3.8-nfua2 root=UUID=aa ro quiet splash\n");
    r.write(points::CONF, settings);
    r.write("/etc/fstab", "UUID=aa / btrfs defaults,subvol=@ 0 0\n");
    r.write("/usr/bin/x", "");
    r.write("/var/lib/dpkg/status", &status(&[("bash", "5.2", "installed"), ("nfua-testpkg", "1.0", "installed")]));
    r.write("/boot/vmlinuz-7.3.8-nfua2", "k");
    r.write("/boot/initrd.img-7.3.8-nfua2", "i");
    r.write("/usr/lib/modules/7.3.8-nfua2/modules.dep", "");
    r.write("/boot/grub/grub.cfg", "");
    r.write("/boot/efi/EFI/ubuntu/shimx64.efi", "");
    for (pid, comm, ppid, start) in [(HOOK, "nfua-snapshot", 400, 9000), (400, "sh", APT, 8999), (APT, "apt-get", 200, 12345), (200, "sudo", 100, 100), (100, "bash", 1, 50)] {
        r.write(&format!("/proc/{pid}/stat"), &stat(pid, comm, ppid, start));
        r.write(&format!("/proc/{pid}/environ"), "PATH=/usr/bin\0");
    }
    r
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).into_iter().flatten().flatten() {
        let (a, b) = (e.path(), to.join(e.file_name()));
        let t = e.file_type().unwrap();
        if t.is_dir() && !matches!(e.file_name().to_str(), Some(".snapshots" | "proc" | "run")) {
            copy_tree(&a, &b);
        } else if t.is_file() {
            fs::copy(&a, &b).unwrap();
        }
    }
}

fn runner() -> Arc<MockRunner> {
    MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Btrfs, Some("subvolume")) if a[1] == "snapshot" => {
            copy_tree(Path::new(a[a.len() - 2]), Path::new(a[a.len() - 1]));
            ok("")
        }
        (Tool::Btrfs, Some("subvolume")) if a[1] == "delete" => {
            fs::remove_dir_all(a[2]).unwrap();
            ok("")
        }
        (Tool::Btrfs, Some("subvolume")) if a[1] == "list" => ok(""),
        (Tool::Blkid, _) if a.last() == Some(&"/dev/sda2") => ok("1A2B-3C4D\n"),
        (Tool::Blkid, _) => ok("5f0c0a1b-0000-4000-8000-00000000abcd\n"),
        (Tool::Lsinitramfs, _) => ok("scripts/local-bottom/nfua-snapshot-overlay\n"),
        (Tool::Systemctl, Some("show")) => ok("LoadState=loaded\nActiveState=active\nNRestarts=0\n"),
        (Tool::Loginctl, Some("list-sessions")) => ok("2 1000 user seat0 tty7 active no -\n"),
        (Tool::Loginctl, Some("show-session")) => ok("Type=x11\nClass=user\nState=active\n"),
        (Tool::Rsync, _) => ok("Number of files: 1\n"),
        _ => ok(""),
    })
}

/// A desktop as logind and the display manager report it: `session` = `Type=..\nClass=..\nState=..`
/// of the one session (`None` = no session), `dm` = the display manager's `systemctl show`.
fn desktop(session: Option<&'static str>, dm: &'static str) -> Arc<MockRunner> {
    MockRunner::new(move |t, a| match (t, a.first().copied()) {
        (Tool::Systemctl, Some("show")) => ok(dm),
        (Tool::Loginctl, Some("list-sessions")) => ok(if session.is_some() { "c1 120 lightdm seat0 tty7\n" } else { "" }),
        (Tool::Loginctl, Some("show-session")) => ok(session.unwrap_or("")),
        _ => ok(""),
    })
}

struct Rig {
    r: TempRoot,
    run: Arc<MockRunner>,
    said: Arc<Mutex<Vec<String>>>,
    env: Vec<(String, String)>,
}

impl Rig {
    fn new(tag: &str, mounts: &str, settings: &str) -> Self {
        Rig { r: system(tag, mounts, settings), run: runner(), said: Arc::default(), env: Vec::new() }
    }

    fn snap(&self) -> Snap {
        let said = self.said.clone();
        Snap {
            cfg: self.r.config(),
            runner: self.run.clone(),
            disk: Arc::new(|| Ok((200 * GB, 100 * GB))),
            env: self.env.clone(),
            euid: 0,
            pid: HOOK,
            log: Arc::new(move |t: &str| said.lock().unwrap().push(t.to_string())),
            subvols: None,
        }
    }

    fn snapshots(&self) -> Vec<Value> {
        self.snap().points().all()
    }

    fn said(&self) -> String {
        self.said.lock().unwrap().join("\n")
    }

    fn btrfs_calls(&self) -> usize {
        self.run.lines().iter().filter(|l| l.starts_with("Btrfs subvolume snapshot")).count()
    }
}

const ON: &str = r#"{"enabled": true, "rate_minutes": 0}"#;

#[test]
fn disabled_or_ext4_does_nothing() {
    let g = Rig::new("sm-off", V2, r#"{"enabled": false}"#);
    assert_eq!(g.snap().apt_pre(), 0);
    assert_eq!(g.btrfs_calls(), 0);
    assert!(g.said().is_empty(), "quiet when protection is off");
    let g = Rig::new("sm-ext4", EXT4, ON);
    assert_eq!(g.snap().apt_pre(), 0);
    assert!(g.run.lines().is_empty());
    assert!(!g.r.path("/.snapshots").exists());
}

#[test]
fn one_snapshot_per_apt_run() {
    let g = Rig::new("sm-pre", V2, ON);
    assert_eq!(g.snap().apt_pre(), 0, "{}", g.said());
    assert_eq!(g.btrfs_calls(), 1);
    assert!(g.said().contains("NFUA OS: snapshot"), "{}", g.said());
    let tx = g.r.path("/.snapshots/.nfua/tx/apt-300-12345.json");
    assert!(tx.is_file());
    // A second Pre-Invoke of the same apt run (apt calls dpkg several times).
    assert_eq!(g.snap().apt_pre(), 0);
    assert_eq!(g.btrfs_calls(), 1);
    // The run ends; a new apt run, even with the same package state (files or settings may have
    // changed since): its own snapshot, never an older one reused.
    assert_eq!(g.snap().apt_post(), 0);
    assert!(!tx.exists());
    g.r.write("/etc/some.conf", "edited after the first snapshot");
    g.r.write(&format!("/proc/{APT}/stat"), &stat(APT, "apt-get", 200, 22222));
    assert_eq!(g.snap().apt_pre(), 0);
    assert_eq!(g.btrfs_calls(), 2, "a new package run: a new snapshot");
    assert!(!g.said().contains("no new snapshot needed"));
    let newest = g.snapshots().pop().unwrap();
    let id = newest["id"].as_str().unwrap();
    assert!(g.r.path(&format!("/.snapshots/{id}/snapshot/etc/some.conf")).is_file(), "the edit is in the new baseline");
    // The next run (no 30-minute rate limit on btrfs) again.
    g.snap().apt_post();
    g.r.write(&format!("/proc/{APT}/stat"), &stat(APT, "apt-get", 200, 33333));
    assert_eq!(g.snap().apt_pre(), 0);
    assert_eq!(g.btrfs_calls(), 3);
    assert_eq!(g.snapshots().len(), 3);
}

#[test]
fn plan_labels_and_post_records_what_changed() {
    let g = Rig::new("sm-plan", V2, ON);
    assert_eq!(g.snap().apt_pre(), 0);
    let input = "VERSION 3\nAPT::Architecture=amd64\n\nnvidia-driver-595-open 595.24 amd64 same < 595.31 amd64 same /var/cache/apt/archives/x.deb\n";
    assert_eq!(g.snap().apt_plan(input), 0);
    let m = g.snapshots().pop().unwrap();
    assert_eq!(m["type"], "Driver");
    assert!(m["description"].as_str().unwrap().contains("nvidia-driver-595-open"));
    assert_eq!(m["apt"]["planned"][0], json!(["nvidia-driver-595-open", "595.24", "595.31", "upgrade"]));
    // dpkg changed the system; one package is left half-configured.
    g.r.write(
        "/var/lib/dpkg/status",
        &status(&[("bash", "5.2", "installed"), ("nfua-testpkg", "2.0", "half-configured"), ("newpkg", "1", "installed")]),
    );
    assert_eq!(g.snap().apt_post(), 0);
    let id = m["id"].as_str().unwrap();
    let m = g.snap().points().get(id).unwrap();
    assert_eq!(m["apt"]["result"], "failed");
    assert_eq!(m["apt"]["changed"]["added"], json!([["newpkg:amd64", "1"]]));
    assert_eq!(m["apt"]["changed"]["removed"], json!([["nfua-testpkg:amd64", "1.0"]]), "half-configured is not installed");
    assert_eq!(m["apt"]["kernels_after"], json!(["7.3.8-nfua2"]));
    // The full record beside the snapshot says the same.
    let info: Value = serde_json::from_str(&g.r.read(&format!("/.snapshots/{id}/info.json"))).unwrap();
    assert_eq!(info["apt"]["result"], "failed");
    // The boot menu was refreshed with the snapshot as an entry.
    let cfg = g.r.read(bootmenu::GRUB_CFG);
    assert!(cfg.contains(&format!("--id nfua-snap-{id} ")), "{cfg}");
    assert!(cfg.contains("search --no-floppy --fs-uuid --set=nfua_esp 1A2B-3C4D"));
}

#[test]
fn an_interrupted_run_is_closed_later() {
    let g = Rig::new("sm-stale", V2, ON);
    assert_eq!(g.snap().apt_pre(), 0);
    // apt was killed: its process is gone, Post-Invoke never ran.
    fs::remove_dir_all(g.r.path(&format!("/proc/{APT}"))).unwrap();
    g.r.write("/proc/400/stat", &stat(400, "sh", 200, 8999));
    assert_eq!(g.snap().boot_sync(), 0);
    let m = g.snapshots().pop().unwrap();
    assert_eq!(m["apt"]["result"], "interrupted");
    assert!(crate::safety::list(&g.r.path("/.snapshots/.nfua/tx")).is_empty());
}

#[test]
fn a_trial_stops_apt_unless_overridden() {
    let mut g = Rig::new("sm-trial", "1 0 0:30 / / rw - overlay overlay rw\n5 1 0:20 /@snapshots /.snapshots rw - btrfs /dev/sda1 rw\n", ON);
    g.r.write(points::TRIAL_FILE, r#"{"id": "20261209-211400", "mode": "trial", "device": "/dev/sda1"}"#);
    assert_eq!(g.snap().apt_pre(), STOP_APT);
    assert!(g.said().contains("as a trial"));
    assert_eq!(g.snap().dpkg_pre(), STOP_APT);
    g.env = vec![("NFUA_SNAPSHOT_ALLOW_APT".into(), "1".into())];
    assert_eq!(g.snap().apt_pre(), 0);
    assert_eq!(g.btrfs_calls(), 0);
}

#[test]
fn an_automation_session_anywhere_up_the_chain_makes_no_snapshot() {
    // The marker sits two levels up, behind sudo (which dropped it from apt's own environment).
    for (marker, strict, want) in [("NFUA_AUTOMATION=1", false, 0), ("NFUA_AGENT_READONLY=1", true, STOP_APT)] {
        let settings = if strict { r#"{"enabled": true, "strict_apt": true}"# } else { ON };
        let g = Rig::new("sm-agent", V2, settings);
        g.r.write("/proc/100/environ", &format!("PATH=/usr/bin\0{marker}\0"));
        assert_eq!(g.snap().apt_pre(), want, "{marker}");
        assert_eq!(g.btrfs_calls(), 0, "{marker}");
        assert!(g.said().contains("automation"), "{}", g.said());
        assert_eq!(g.snap().boot_good(), 3, "the boot state is never changed either");
        assert!(bootmenu::esp_env(&g.r.config()).is_none());
    }
    // A chain that cannot be read is refused too.
    let g = Rig::new("sm-agent-unknown", V2, ON);
    fs::remove_file(g.r.path("/proc/200/environ")).unwrap();
    assert_eq!(g.snap().apt_pre(), 0);
    assert_eq!(g.btrfs_calls(), 0);
}

#[test]
fn strict_apt_stops_apt_when_no_snapshot_can_be_made() {
    let g = Rig::new("sm-strict", V2, r#"{"enabled": true, "strict_apt": true}"#);
    let mut s = g.snap();
    s.disk = Arc::new(|| Ok((200 * GB, GB / 2)));
    assert_eq!(s.apt_pre(), STOP_APT);
    assert!(g.said().contains("no snapshot"));
    let g = Rig::new("sm-lenient", V2, ON);
    let mut s = g.snap();
    s.disk = Arc::new(|| Ok((200 * GB, GB / 2)));
    assert_eq!(s.apt_pre(), 0, "without strict_apt apt continues");
}

#[test]
fn dpkg_pre_is_a_no_op_inside_apt() {
    let mut g = Rig::new("sm-dpkg", V2, ON);
    g.env = vec![("DPKG_FRONTEND_LOCKED".into(), "true".into())];
    assert_eq!(g.snap().dpkg_pre(), 0);
    assert_eq!(g.btrfs_calls(), 0);
    g.env.clear();
    assert_eq!(g.snap().dpkg_pre(), 0);
    assert_eq!(g.btrfs_calls(), 1, "a direct dpkg -i gets its snapshot");
}

#[test]
fn ext4_apt_plan_is_the_classic_restore_point() {
    let g = Rig::new("sm-ext4-plan", EXT4, ON);
    let input = "VERSION 3\nAPT::Architecture=amd64\n\nhello - - none < 2.0 amd64 none /x.deb\n";
    let mut s = g.snap();
    s.euid = 0;
    // As in the --restore-apt-hook path, a test root is allowed.
    assert_eq!(s.apt_plan(input), 0);
    assert!(g.run.lines().iter().any(|l| l.starts_with("Rsync")), "{:?}", g.run.lines());
}

#[test]
fn boot_good_blesses_only_a_healthy_desktop() {
    let g = Rig::new("sm-good", V2, ON);
    const DM_OK: &str = "LoadState=loaded\nActiveState=active\nNRestarts=0\n";
    let with = |run: Arc<MockRunner>| {
        let mut s = g.snap();
        s.runner = run;
        s
    };
    // No graphical session and no login screen yet.
    assert_eq!(with(desktop(None, DM_OK)).boot_good(), 1);
    assert!(bootmenu::esp_env(&g.r.config()).is_none());
    // A text console session does not count.
    assert_eq!(with(desktop(Some("Type=tty\nClass=user\nState=active\n"), DM_OK)).boot_good(), 1);
    bootmenu::esp_update(&g.r.config(), true, |e| e.set("nfua_tries", "2")).unwrap();
    // An X11 desktop: good.
    assert_eq!(g.snap().boot_good(), 0, "{}", g.said());
    assert_eq!(bootmenu::esp_env(&g.r.config()).unwrap().get("nfua_tries"), Some("0"));
    assert_eq!(g.snap().points().good_boots()[0]["boot_id"], "b007");
    // A native Wayland session and a login screen (greeter) are good starts too; no X socket needed.
    assert_eq!(with(desktop(Some("Type=wayland\nClass=user\nState=active\n"), DM_OK)).health(), Health::Good);
    assert_eq!(with(desktop(Some("Type=x11\nClass=greeter\nState=online\n"), DM_OK)).health(), Health::Good);
    // A display manager that keeps crashing, or one that is not running, is not a good start.
    assert_eq!(with(desktop(Some("Type=x11\nClass=user\nState=active\n"), "LoadState=loaded\nActiveState=active\nNRestarts=5\n")).boot_good(), 1);
    assert!(matches!(with(desktop(Some("Type=x11\nClass=user\nState=active\n"), "LoadState=loaded\nActiveState=failed\nNRestarts=0\n")).health(), Health::NotYet(_)));
    // No display manager unit at all: logind alone decides.
    assert_eq!(with(desktop(Some("Type=x11\nClass=user\nState=active\n"), "LoadState=not-found\nActiveState=inactive\nNRestarts=0\n")).health(), Health::Good);
    // A query that fails is neither good nor "0 restarts": asked again.
    let broken_dm = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Systemctl, Some("show")) => Ok(Output { ok: false, code: Some(1), stderr: "Failed to connect to bus".into(), ..Output::default() }),
        _ => ok(""),
    });
    assert!(matches!(with(broken_dm).health(), Health::Unknown(_)));
    let broken_logind = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Systemctl, Some("show")) => ok(DM_OK),
        (Tool::Loginctl, _) => Err("loginctl could not be started".into()),
        _ => ok(""),
    });
    let s = with(broken_logind);
    assert!(matches!(s.health(), Health::Unknown(_)));
    assert_eq!(s.boot_good(), 1);
    assert!(g.said().contains("asking again"), "{}", g.said());
    // graphical.target not reached.
    let not_yet = MockRunner::new(|t, a| match (t, a.first().copied()) {
        (Tool::Systemctl, Some("is-active")) => Ok(Output { ok: false, code: Some(3), ..Output::default() }),
        _ => ok("0"),
    });
    assert_eq!(with(not_yet).boot_good(), 1);
}

#[test]
fn a_live_nfua_greeter_is_a_good_start_without_a_logind_session() {
    let g = Rig::new("sm-greeter", V2, ON);
    const DM_OK: &str = "LoadState=loaded\nActiveState=active\nNRestarts=0\n";
    let no_session = || {
        let mut s = g.snap();
        s.runner = desktop(None, DM_OK);
        s
    };
    // The audit case: nfua-dm's greeter has no logind session, nobody signed in yet.
    assert!(matches!(no_session().health(), Health::NotYet(_)));
    g.r.write(NFUA_DM_GREETER_READY, "pid=4242\n");
    // A marker without a live process behind it is not a login screen.
    assert!(matches!(no_session().health(), Health::NotYet(_)));
    g.r.write("/proc/4242/comm", "nfua-greeter\n");
    g.r.write("/proc/4242/stat", &stat(4242, "nfua-greeter", 900, 7000));
    assert_eq!(no_session().health(), Health::Good);
    bootmenu::esp_update(&g.r.config(), true, |e| e.set("nfua_tries", "1")).unwrap();
    assert_eq!(no_session().boot_good(), 0, "{}", g.said());
    assert_eq!(bootmenu::esp_env(&g.r.config()).unwrap().get("nfua_tries"), Some("0"));
    // The installed binary name of the greeter package counts too.
    g.r.write("/proc/4242/comm", "nfua-greeter-rs\n");
    assert_eq!(no_session().health(), Health::Good);
    // A zombie, a reused pid with another program, or junk in the marker: not good.
    g.r.write("/proc/4242/stat", "4242 (nfua-greeter) Z 900 0 0\n");
    assert!(matches!(no_session().health(), Health::NotYet(_)));
    g.r.write("/proc/4242/stat", &stat(4242, "nfua-greeter", 900, 7000));
    g.r.write("/proc/4242/comm", "bash\n");
    assert!(matches!(no_session().health(), Health::NotYet(_)));
    g.r.write("/proc/4242/comm", "nfua-greeter\n");
    for junk in ["pid=1\n", "pid=../../1\n", "", "4242\n"] {
        g.r.write(NFUA_DM_GREETER_READY, junk);
        assert!(matches!(no_session().health(), Health::NotYet(_)), "{junk:?}");
    }
    // The marker never outweighs a crash-looping or stopped display manager.
    g.r.write(NFUA_DM_GREETER_READY, "pid=4242\n");
    let mut s = g.snap();
    s.runner = desktop(None, "LoadState=loaded\nActiveState=active\nNRestarts=4\n");
    assert!(matches!(s.health(), Health::NotYet(_)));
    s.runner = desktop(None, "LoadState=loaded\nActiveState=activating\nNRestarts=0\n");
    assert!(matches!(s.health(), Health::NotYet(_)));
    // Without the nfua-dm unit (another display manager) the marker is not ours to trust.
    s.runner = desktop(None, "LoadState=not-found\nActiveState=inactive\nNRestarts=0\n");
    assert!(matches!(s.health(), Health::NotYet(_)));
}

#[test]
fn a_trial_chosen_by_the_boot_guard_keeps_the_counter_one_picked_by_hand_resets_it() {
    let g = Rig::new(
        "sm-good-trial",
        "1 0 0:30 / / rw - overlay overlay rw\n5 1 0:20 /@snapshots /.snapshots rw - btrfs /dev/sda1 rw\n6 1 8:1 / /boot/efi rw - vfat /dev/sda2 rw\n",
        ON,
    );
    g.r.write(points::TRIAL_FILE, r#"{"id": "20261209-211400", "mode": "trial", "device": "/dev/sda1"}"#);
    // The boot guard's automatic fallback (tagged on the command line): the counter stays, so the
    // machine keeps starting the working snapshot until the user decides.
    g.r.write("/proc/cmdline", "root=UUID=aa rootflags=subvol=@snapshots/20261209-211400/snapshot ro nfua.snapshot=20261209-211400 nfua.snapshot.mode=trial nfua.snapshot.auto=1\n");
    bootmenu::esp_update(&g.r.config(), true, |e| e.set("nfua_tries", "2")).unwrap();
    assert_eq!(g.snap().boot_good(), 0);
    assert_eq!(bootmenu::esp_env(&g.r.config()).unwrap().get("nfua_tries"), Some("2"));
    assert!(g.r.path("/run/nfua-snap/trial-ok").is_file());
    // The same snapshot picked by hand from the menu: the person is there; the counter goes to 0.
    g.r.write("/proc/cmdline", "root=UUID=aa rootflags=subvol=@snapshots/20261209-211400/snapshot ro nfua.snapshot=20261209-211400 nfua.snapshot.mode=trial\n");
    assert_eq!(g.snap().boot_good(), 0);
    assert_eq!(bootmenu::esp_env(&g.r.config()).unwrap().get("nfua_tries"), Some("0"));
}

#[test]
fn boot_entries_init_and_check() {
    let g = Rig::new("sm-entries", V2, ON);
    assert_eq!(g.snap().boot_entries(true, false), 0, "{}", g.said());
    let env = g.r.path("/boot/efi/EFI/nfua/grubenv");
    assert_eq!(fs::metadata(&env).unwrap().len(), 1024);
    assert!(g.r.path("/.snapshots/.nfua/tx").is_dir());
    assert_eq!(g.snap().boot_entries(false, true), 0, "fresh");
    g.snap().apt_pre();
    assert_eq!(g.snap().boot_entries(false, true), 1, "stale after a new snapshot");
    assert_eq!(g.snap().boot_entries(false, false), 0);
    assert_eq!(g.snap().boot_entries(false, true), 0);
    let list: Value = serde_json::from_str(&g.snap().list(true)).unwrap();
    assert_eq!((&list["engine"], &list["layout"]), (&json!("btrfs"), &json!("v2")));
}

#[test]
fn diff_and_dpkg_state() {
    let before: BTreeMap<String, String> = [("a".into(), "1".into()), ("b".into(), "1".into())].into();
    let after: BTreeMap<String, String> = [("a".into(), "2".into()), ("c".into(), "1".into())].into();
    assert_eq!(diff(&before, &after), json!({"added": [["c", "1"]], "removed": [["b", "1"]], "changed": [["a", "1", "2"]]}));
    let r = temp_root("sm-dpkg-clean");
    r.write("/s", &status(&[("a", "1", "installed"), ("b", "1", "config-files")]));
    assert!(dpkg_clean(&r.path("/s")));
    for bad in ["half-configured", "unpacked", "triggers-pending", "half-installed"] {
        r.write("/s", &status(&[("a", "1", bad)]));
        assert!(!dpkg_clean(&r.path("/s")), "{bad}");
    }
}

#[test]
fn shipped_files_call_the_right_jobs() {
    let apt = include_str!("../../data/snapshot/etc/apt/apt.conf.d/80-nfua-btrfs-snapshot");
    let lines: Vec<&str> = apt.lines().filter(|l| !l.starts_with("//")).collect();
    assert_eq!(
        lines,
        [
            r#"DPkg::Pre-Invoke { "/usr/libexec/nfua/nfua-snapshot apt-pre"; };"#,
            r#"DPkg::Pre-Install-Pkgs { "/usr/libexec/nfua/nfua-snapshot apt-plan"; };"#,
            r#"DPkg::Tools::Options::/usr/libexec/nfua/nfua-snapshot::Version "3";"#,
            r#"DPkg::Post-Invoke { "/usr/libexec/nfua/nfua-snapshot apt-post || true"; };"#,
        ]
    );
    let dpkg = include_str!("../../data/snapshot/etc/dpkg/dpkg.cfg.d/80-nfua-btrfs-snapshot");
    assert!(dpkg.contains("pre-invoke \"/usr/libexec/nfua/nfua-snapshot dpkg-pre\""));
    assert!(dpkg.contains("post-invoke \"/usr/libexec/nfua/nfua-snapshot dpkg-post || true\""));
    let overlay = include_str!("../../data/snapshot/usr/share/initramfs-tools/scripts/local-bottom/nfua-snapshot-overlay");
    assert!(overlay.contains("nfua-snapshot initrd-overlay --rootmnt \"${rootmnt}\"") && overlay.contains("initrd-fallback"));
    let good = include_str!("../../data/snapshot/usr/lib/systemd/system/nfua-snapshot-good.service");
    assert!(good.contains("ExecStart=/usr/libexec/nfua/nfua-snapshot boot-good") && good.contains("\nWantedBy=graphical.target\n"));
    // after graphical.target, so never before boot-complete.target: grub2-common.service (after
    // boot-complete.target, wanted by multi-user.target) would close an ordering cycle
    assert!(good.contains("\nAfter=graphical.target\n"));
    assert!(!good.lines().any(|l| (l.starts_with("Before=") || l.starts_with("RequiredBy=")) && l.contains("boot-complete.target")));
    let boot = include_str!("../../data/restore/nfua-restore-boot.service");
    assert!(boot.contains("ConditionKernelCommandLine=|nfua.snapshot.mode=promote"));
    for f in [apt, dpkg, overlay, good, boot] {
        assert!(!f.to_lowercase().contains("python"));
    }
    // Every job the files name exists in the command line.
    for job in ["apt-pre", "apt-plan", "apt-post", "dpkg-pre", "dpkg-post", "boot-good", "boot-sync", "initrd-overlay", "initrd-fallback"] {
        assert!(USAGE.contains(&format!("  {job}")), "{job}");
    }
}

/// The Pre-Install-Pkgs hook sees what dpkg is really about to do, under apt's lock: a removal that
/// would take the last usable signed generic kernel (or the running one) stops dpkg before it starts.
#[test]
fn the_pre_dpkg_hook_blocks_a_purge_that_breaks_the_kernel_invariants() {
    let mut g = Rig::new("sm-kguard", EXT4, r#"{"enabled": false}"#);
    let rows = "linux-image-7.3.8-nfua2\t7.3.8-nfua2-1\tamd64\tlinux-nfua\tii \t1000\n\
                linux-image-7.0.0-48-generic\t7.0.0-48.48\tamd64\tlinux-signed\tii \t1000\n\
                linux-modules-7.0.0-48-generic\t7.0.0-48.48\tamd64\tlinux\tii \t1000\n";
    g.run = MockRunner::new(move |t, _| match t {
        Tool::DpkgQuery => ok(rows),
        _ => ok(""),
    });
    g.r.write("/boot/vmlinuz-7.0.0-48-generic", "k");
    g.r.write("/boot/initrd.img-7.0.0-48-generic", "i");
    g.r.write("/usr/lib/modules/7.0.0-48-generic/modules.dep", "");
    let head = "VERSION 3\nAPT::Architecture=amd64\n\n";
    let purge_signed = format!("{head}linux-image-7.0.0-48-generic 7.0.0-48.48 amd64 same > - - none **REMOVE**\n");
    assert_eq!(g.snap().apt_plan(&purge_signed), STOP_APT);
    assert!(g.said().contains("last usable generic-signed"), "{}", g.said());
    let purge_running = format!("{head}linux-image-7.3.8-nfua2 7.3.8-nfua2-1 amd64 same > - - none **REMOVE**\n");
    assert_eq!(g.snap().apt_plan(&purge_running), STOP_APT);
    assert!(g.said().contains("running kernel"));
    // A typed override lets that one (non-running) kernel go.
    g.env = vec![(KERNEL_OVERRIDE_ENV.into(), "7.0.0-48-generic".into())];
    assert_eq!(g.snap().apt_plan(&purge_signed), 0);
    // ... never the running one.
    g.env = vec![(KERNEL_OVERRIDE_ENV.into(), "7.3.8-nfua2".into())];
    assert_eq!(g.snap().apt_plan(&purge_running), STOP_APT);
    // Ordinary package runs never read the kernels at all.
    g.env.clear();
    let plain = format!("{head}bash 5.1 amd64 same < 5.2 amd64 same /var/cache/apt/archives/bash_5.2_amd64.deb\n");
    assert_eq!(g.snap().apt_plan(&plain), 0);
    // Fail closed: kernel packages go, but the kernels cannot be read.
    g.run = MockRunner::new(|_, _| ok(""));
    assert_eq!(g.snap().apt_plan(&purge_signed), STOP_APT);
}

/// Run 1 of a session installs a broken driver; run 2 of the same (blessed) session snapshots a system
/// that already holds it. Only a snapshot whose package state a blessed start ran with is known good,
/// so the boot menu never falls back into the broken driver.
#[test]
fn known_good_needs_the_package_state_of_a_blessed_start() {
    let g = Rig::new("sm-known-good", V2, ON);
    assert_eq!(g.snap().boot_good(), 0, "{}", g.said());
    let boots = g.snap().points().good_boots();
    assert_eq!(boots[0]["dpkg_status_hash"].as_str().unwrap().len(), 64);
    // Run 1: the snapshot before it is the blessed state.
    assert_eq!(g.snap().apt_pre(), 0);
    let s1 = g.snapshots().pop().unwrap();
    assert_eq!(s1["boot"]["known_good"], true, "{s1}");
    g.r.write("/var/lib/dpkg/status", &status(&[("bash", "5.2", "installed"), ("nvidia-driver-595-open", "595.99", "installed")]));
    g.snap().apt_post();
    // Run 2, same session: its snapshot holds run 1's driver, which never started.
    g.r.write(&format!("/proc/{APT}/stat"), &stat(APT, "apt-get", 200, 44444));
    assert_eq!(g.snap().apt_pre(), 0);
    let s2 = g.snapshots().pop().unwrap();
    assert_ne!(s1["id"], s2["id"]);
    assert_eq!(s2["boot"]["known_good"], false, "{s2}");
    // "Previous working" is the blessed one.
    g.r.write("/var/lib/dpkg/status", &status(&[("bash", "5.2", "installed"), ("nvidia-driver-595-open", "596.01", "installed")]));
    assert_eq!(g.snap().points().previous_working().unwrap()["id"], s1["id"]);
}

/// A nested (schema 2) snapshot whose record is missing or damaged is never deleted by "whatever tree
/// is at that path now".
#[test]
fn a_schema_2_snapshot_without_its_record_is_not_deleted() {
    let g = Rig::new("sm-del-norecord", V2, ON);
    assert_eq!(g.snap().apt_pre(), 0);
    let id = g.snapshots().pop().unwrap()["id"].as_str().unwrap().to_string();
    let info = g.r.path(&format!("/.snapshots/{id}/info.json"));
    for damaged in ["", "{\"subvol\": {\"treeid\": 5, \"uuid\": \"x\"}}", "{\"subvol\": {\"treeid\": 300}}"] {
        fs::write(&info, damaged).unwrap();
        let e = g.snap().points().delete(&id).unwrap_err();
        assert_eq!(e.kind, crate::error::Kind::Damaged, "{damaged}: {}", e.message);
        assert!(g.r.path(&format!("/.snapshots/{id}/snapshot")).is_dir(), "{damaged}");
    }
    assert!(!g.run.lines().iter().any(|l| l.starts_with("Btrfs subvolume delete")));
}

/// A direct `dpkg -i` (no apt above): pre- and post-invoke share one run keyed by that dpkg, so the
/// run ends with its real result instead of looking interrupted.
#[test]
fn a_direct_dpkg_run_is_closed_with_its_real_result() {
    let g = Rig::new("sm-dpkg-post", V2, ON);
    // hook -> sh -> dpkg -> bash (no apt).
    for (pid, comm, ppid, start) in [(HOOK, "nfua-snapshot", 400, 9000), (400, "sh", 350, 8999), (350, "dpkg", 100, 777), (100, "bash", 1, 50), (401, "sh", 350, 9099)] {
        g.r.write(&format!("/proc/{pid}/stat"), &stat(pid, comm, ppid, start));
        g.r.write(&format!("/proc/{pid}/environ"), "PATH=/usr/bin\0");
    }
    assert_eq!(g.snap().tx_key(), Some(TxKey { pid: 350, start: 777 }));
    assert_eq!(g.snap().dpkg_pre(), 0);
    let id = g.snapshots().pop().unwrap()["id"].as_str().unwrap().to_string();
    // dpkg runs its post-invoke through another shell: the same run.
    g.r.write(&format!("/proc/{HOOK}/stat"), &stat(HOOK, "nfua-snapshot", 401, 9100));
    assert_eq!(g.snap().dpkg_post(), 0);
    let m = g.snap().points().get(&id).unwrap();
    assert_eq!(m["apt"]["result"], "ok", "{m}");
    assert!(!g.r.path("/.snapshots/.nfua/tx/apt-350-777.json").exists());
    // Inside apt, dpkg's own post-invoke does nothing.
    let mut inside = g.snap();
    inside.env = vec![("DPKG_FRONTEND_LOCKED".into(), "true".into())];
    assert_eq!(inside.dpkg_post(), 0);
}
