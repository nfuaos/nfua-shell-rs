//! Comprehensive 1:1 parity test suite mirroring all `nfua-hwsetup/tests/*.py` suites
//! (detect, system, user, distro, grubname, boot, helper, routeheal, firstboot, package, safety).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use serde_json::Value;

use crate::automation::{EnvMap, MAX_DEPTH};
use crate::{boot_mode, detect, dispatch, distro_mode, firstboot, plan, regdom, route_heal, system_mode, user_mode};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "nfua-rust-lab-hwsetup-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn w(p: &Path, text: &str) {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, format!("{text}\n")).unwrap();
}

fn rel_link(target: &Path, link: &Path) {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    symlink(target, link).unwrap();
}

fn pci_dev(
    root: &Path,
    parents: &[&str],
    slot: &str,
    ids: (&str, &str, &str),
    control: Option<&str>,
    runtime: Option<&str>,
) -> PathBuf {
    let (vendor, device, cls) = ids;
    let mut d = root.join("sys/devices/pci0000:00");
    for p in parents {
        d.push(p);
    }
    d.push(slot);
    w(&d.join("vendor"), vendor);
    w(&d.join("device"), device);
    w(&d.join("class"), cls);
    if let Some(c) = control {
        w(&d.join("power/control"), c);
    }
    if let Some(r) = runtime {
        w(&d.join("power/runtime_status"), r);
    }
    let mut chain: Vec<&str> = parents.to_vec();
    chain.push(slot);
    for i in 0..chain.len() {
        let s = chain[i];
        let link = root.join("sys/bus/pci/devices").join(s);
        if fs::symlink_metadata(&link).is_err() {
            let mut target = root.join("sys/devices/pci0000:00");
            for seg in &chain[..=i] {
                target.push(seg);
            }
            rel_link(&target, &link);
        }
    }
    d
}

fn mk_bridge(root: &Path, slot: &str, control: &str, vendor: &str, device: &str) {
    pci_dev(root, &[], slot, (vendor, device, "0x060400"), Some(control), Some("active"));
}

#[allow(clippy::too_many_arguments)]
fn mk_card(
    root: &Path,
    index: u32,
    parents: &[&str],
    slot: &str,
    vendor: &str,
    device: &str,
    driver: &str,
    boot_vga: bool,
    render: u32,
    outputs: &[&str],
    in_use: &[&str],
    runtime: &str,
    dev_nodes: bool,
) -> PathBuf {
    let d = pci_dev(root, parents, slot, (vendor, device, "0x030000"), Some("auto"), Some(runtime));
    w(&d.join("uevent"), &format!("DRIVER={driver}\nPCI_SLOT_NAME={slot}"));
    w(&d.join("boot_vga"), if boot_vga { "1" } else { "0" });
    let drv = root.join("sys/bus/pci/drivers").join(driver);
    fs::create_dir_all(&drv).unwrap();
    rel_link(&drv, &d.join("driver"));
    fs::create_dir_all(d.join(format!("drm/renderD{render}"))).unwrap();
    fs::create_dir_all(d.join(format!("drm/card{index}"))).unwrap();
    w(&d.join("product_name"), "Stand-in GPU");
    w(&d.join("config"), "PCI config space: reading it wakes the device");
    let cd = root.join(format!("sys/class/drm/card{index}"));
    fs::create_dir_all(&cd).unwrap();
    rel_link(&d, &cd.join("device"));
    fs::create_dir_all(root.join(format!("sys/class/drm/renderD{render}"))).unwrap();
    if dev_nodes {
        w(&root.join(format!("dev/dri/renderD{render}")), "stand-in");
        w(&root.join(format!("dev/dri/card{index}")), "stand-in");
    }
    for o in outputs {
        let c = root.join(format!("sys/class/drm/card{index}-{o}"));
        let active = in_use.contains(o);
        w(&c.join("enabled"), if active { "enabled" } else { "disabled" });
        w(&c.join("status"), if active { "connected" } else { "disconnected" });
    }
    d
}

fn mk_nic(root: &Path, name: &str, kind: &str, operstate: &str, physical: bool) {
    let d = root.join("sys/class/net").join(name);
    w(
        &d.join("type"),
        if kind == "ethernet" || kind == "wireless" {
            "1"
        } else {
            "65534"
        },
    );
    w(&d.join("operstate"), operstate);
    if physical {
        fs::create_dir_all(d.join("device")).unwrap();
    }
    if kind == "wireless" {
        fs::create_dir_all(d.join("wireless")).unwrap();
    }
}

fn mk_machine(root: &Path, chassis: i32, batteries: &[&str]) {
    w(&root.join("sys/class/dmi/id/chassis_type"), &chassis.to_string());
    for b in batteries {
        w(&root.join(format!("sys/class/power_supply/{b}/type")), "Battery");
        w(&root.join(format!("sys/class/power_supply/{b}/scope")), "System");
    }
    w(&root.join("sys/class/power_supply/mouse_battery_0/type"), "Battery");
    w(&root.join("sys/class/power_supply/mouse_battery_0/scope"), "Device");
    w(&root.join("sys/class/power_supply/AC/type"), "Mains");
}

fn mk_common(root: &Path) {
    w(&root.join("proc/sys/net/ipv4/conf/all/arp_ignore"), "0");
    w(&root.join("proc/sys/net/ipv4/conf/all/arp_announce"), "0");
    fs::create_dir_all(root.join("etc/NetworkManager/dispatcher.d")).unwrap();
    fs::create_dir_all(root.join("etc/X11/xorg.conf.d")).unwrap();
    fs::create_dir_all(root.join("etc/udev/rules.d")).unwrap();
    fs::create_dir_all(root.join("etc/sysctl.d")).unwrap();
    mk_nic(root, "lo", "loopback", "unknown", false);
}

fn build_profile(base: &Path, profile: &str, dev_nodes: bool) -> PathBuf {
    let root = base.join(profile);
    fs::create_dir_all(&root).unwrap();
    mk_common(&root);
    match profile {
        "this-pc" => {
            mk_bridge(&root, "0000:00:03.1", "on", "0x1022", "0x1483");
            mk_card(&root, 1, &["0000:00:03.1"], "0000:2b:00.0", "0x10de", "0x2782", "nvidia", true, 128, &["DP-1", "DP-2", "DP-3", "HDMI-A-1"], &["HDMI-A-1"], "active", dev_nodes);
            mk_machine(&root, 3, &[]);
            mk_nic(&root, "enp42s0", "ethernet", "up", true);
            mk_nic(&root, "enp5s0", "ethernet", "down", true);
            mk_nic(&root, "tun0", "tunnel", "unknown", false);
        }
        "older-hybrid-laptop" | "bridge-auto" | "one-nic-laptop" => {
            let ctrl = if profile == "bridge-auto" { "auto" } else { "on" };
            mk_bridge(&root, "0000:00:01.0", ctrl, "0x8086", "0x0151");
            mk_card(&root, 0, &["0000:00:01.0"], "0000:01:00.0", "0x1002", "0x6660", "amdgpu", false, 128, &[], &[], "error", dev_nodes);
            mk_card(&root, 1, &[], "0000:00:02.0", "0x8086", "0x0166", "i915", true, 129, &["LVDS-1", "HDMI-A-1", "VGA-1", "DP-1"], &["LVDS-1"], "active", dev_nodes);
            mk_machine(&root, 10, &["BAT0"]);
            if profile != "one-nic-laptop" {
                mk_nic(&root, "eno1", "ethernet", "up", true);
            }
            mk_nic(&root, "wlo1", "wireless", "up", true);
        }
        "hybrid-nvidia-laptop" => {
            mk_card(&root, 0, &[], "0000:00:02.0", "0x8086", "0x46a6", "i915", true, 128, &["eDP-1", "HDMI-A-1"], &[], "active", dev_nodes);
            mk_bridge(&root, "0000:00:01.0", "on", "0x8086", "0x0151");
            mk_card(&root, 1, &["0000:00:01.0"], "0000:01:00.0", "0x10de", "0x25a0", "nvidia", false, 129, &[], &[], "active", dev_nodes);
            mk_machine(&root, 10, &["BAT0"]);
            mk_nic(&root, "wlp0s20f3", "wireless", "up", true);
        }
        "hybrid-output-wired" | "hybrid-output-in-use" | "hybrid-asleep-output" => {
            mk_card(&root, 0, &[], "0000:00:02.0", "0x8086", "0x46a6", "i915", true, 128, &["eDP-1", "HDMI-A-1"], &[], "active", dev_nodes);
            mk_bridge(&root, "0000:00:01.0", "on", "0x8086", "0x0151");
            let in_use: &[&str] = if profile == "hybrid-output-wired" { &[] } else { &["HDMI-A-2"] };
            let rt = if profile == "hybrid-asleep-output" { "suspended" } else { "active" };
            mk_card(&root, 1, &["0000:00:01.0"], "0000:01:00.0", "0x1002", "0x6660", "amdgpu", false, 129, &["HDMI-A-2"], in_use, rt, dev_nodes);
            mk_machine(&root, 10, &["BAT1"]);
            mk_nic(&root, "wlan0", "wireless", "up", true);
        }
        "apu-dgpu-laptop" => {
            mk_card(&root, 0, &["0000:00:08.1"], "0000:05:00.0", "0x1002", "0x1681", "amdgpu", true, 128, &["eDP-1"], &[], "active", dev_nodes);
            mk_bridge(&root, "0000:00:01.1", "on", "0x1022", "0x1633");
            mk_card(&root, 1, &["0000:00:01.1"], "0000:03:00.0", "0x1002", "0x73df", "amdgpu", false, 129, &[], &[], "active", dev_nodes);
            mk_machine(&root, 31, &["BAT0"]);
            mk_nic(&root, "eth0", "ethernet", "up", true);
        }
        "desktop-igpu-dgpu" => {
            mk_card(&root, 0, &[], "0000:00:02.0", "0x8086", "0x4680", "i915", true, 128, &["HDMI-A-1", "DP-1"], &[], "active", dev_nodes);
            mk_bridge(&root, "0000:00:01.0", "on", "0x8086", "0x0151");
            mk_card(&root, 1, &["0000:00:01.0"], "0000:01:00.0", "0x1002", "0x6660", "amdgpu", false, 129, &["DP-2"], &[], "active", dev_nodes);
            mk_machine(&root, 3, &[]);
            mk_nic(&root, "eth0", "ethernet", "up", true);
        }
        "panel-no-battery" => {
            mk_card(&root, 0, &[], "0000:00:02.0", "0x8086", "0x46a6", "i915", true, 128, &["eDP-1", "HDMI-A-1"], &[], "active", dev_nodes);
            mk_bridge(&root, "0000:00:01.0", "on", "0x8086", "0x0151");
            mk_card(&root, 1, &["0000:00:01.0"], "0000:01:00.0", "0x1002", "0x6660", "amdgpu", false, 129, &[], &[], "active", dev_nodes);
            mk_machine(&root, 3, &[]);
            mk_nic(&root, "eth0", "ethernet", "up", true);
        }
        "igpu-amd-asleep" | "igpu-nvidia-asleep" => {
            mk_bridge(&root, "0000:00:01.0", "on", "0x8086", "0x0151");
            if profile == "igpu-amd-asleep" {
                mk_card(&root, 0, &["0000:00:01.0"], "0000:01:00.0", "0x1002", "0x7480", "amdgpu", false, 128, &["HDMI-A-2"], &[], "suspended", dev_nodes);
            } else {
                mk_card(&root, 0, &["0000:00:01.0"], "0000:01:00.0", "0x10de", "0x28e0", "nvidia", false, 128, &[], &[], "suspended", dev_nodes);
            }
            mk_card(&root, 1, &[], "0000:00:02.0", "0x8086", "0xa7a0", "i915", true, 129, &["eDP-1", "HDMI-A-1"], &["eDP-1"], "active", dev_nodes);
            mk_machine(&root, 10, &["BAT0"]);
            mk_nic(&root, "wlp0s20f3", "wireless", "up", true);
        }
        "intel-only-laptop" => {
            mk_card(&root, 0, &[], "0000:00:02.0", "0x8086", "0x46a6", "i915", true, 128, &["eDP-1", "HDMI-A-1"], &[], "active", dev_nodes);
            mk_machine(&root, 10, &["BAT0"]);
            mk_nic(&root, "wlp0s20f3", "wireless", "up", true);
        }
        "amd-desktop" => {
            mk_bridge(&root, "0000:00:01.1", "on", "0x1022", "0x1633");
            mk_card(&root, 0, &["0000:00:01.1"], "0000:03:00.0", "0x1002", "0x73df", "amdgpu", true, 128, &["DP-1", "HDMI-A-1"], &["DP-1"], "active", dev_nodes);
            mk_machine(&root, 3, &[]);
            mk_nic(&root, "eth0", "ethernet", "up", true);
        }
        other => panic!("unknown profile {other}"),
    }
    root
}

fn env_for(base: &Path, sysroot: Option<&Path>, fake: Option<&Path>) -> EnvMap {
    let mut env = EnvMap::new();
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    env.insert("HOME".into(), home.to_string_lossy().into_owned());
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    env.insert(
        "NFUA_COMMON_INSTALL_FENCE".into(),
        base.to_string_lossy().into_owned(),
    );
    if let Some(s) = sysroot {
        env.insert("NFUA_SYSROOT".into(), s.to_string_lossy().into_owned());
    }
    if let Some(f) = fake {
        env.insert("NFUA_HWSETUP_ROOT".into(), f.to_string_lossy().into_owned());
    }
    env
}

fn run_cli(args: &[&str], env: &EnvMap, euid: Option<u32>) -> (i32, String, String) {
    let argv: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let rc = dispatch(
        &argv,
        env,
        euid,
        &mut |s| out.push(s.to_string()),
        &mut |s| err.push(s.to_string()),
    );
    (rc, out.join("\n"), err.join("\n"))
}

// ============================================================================= 1. DETECT
#[test]
fn test_detect_all_profiles_and_wake_free() {
    let td = TempDir::new("detect");
    let check_profile = |prof: &str| {
        let root = build_profile(td.path(), prof, true);
        let mut env = EnvMap::new();
        env.insert("NFUA_SYSROOT".into(), root.to_string_lossy().into_owned());
        let h = detect::hybrid(&env);
        let n = detect::nics(&env, false);
        let sp = plan::system_plan(&h, &n, None, &[], None, false);
        let up = plan::user_plan(&h);
        (root, h, n, sp, up)
    };

    let (_, h, n, sp, up) = check_profile("this-pc");
    assert_eq!(h.verdict, "none");
    assert!(h.reason.contains("one graphics processor") && h.reason.contains("nvidia"));
    assert_eq!(n.count, 2);
    assert_eq!(n.virtual_nics, vec!["tun0"]);
    assert!(!sp.iter().find(|p| p.id == "xconf").unwrap().install);
    assert!(!sp.iter().find(|p| p.id == "bridge").unwrap().install);
    assert!(sp.iter().find(|p| p.id == "route").unwrap().install);
    assert!(!up.install);

    let (_, h, _, sp, up) = check_profile("older-hybrid-laptop");
    assert_eq!(h.verdict, "hybrid");
    assert_eq!(h.igpu.as_ref().unwrap().card, "card1");
    assert_eq!(h.igpu.as_ref().unwrap().panel, vec!["LVDS-1"]);
    assert_eq!(h.dgpus[0].power.as_deref(), Some("error"));
    assert!(sp.iter().find(|p| p.id == "xconf").unwrap().install);
    assert!(sp.iter().find(|p| p.id == "bridge").unwrap().install);
    assert!(sp.iter().find(|p| p.id == "route").unwrap().install);
    assert!(up.install);
    assert_eq!(up.igpu.as_ref().unwrap().render, "/dev/dri/renderD129");
    assert_eq!(up.igpu.as_ref().unwrap().tag, "pci-0000_00_02_0");

    let (_, h, _, sp, up) = check_profile("hybrid-nvidia-laptop");
    assert!(detect::is_nvidia_hybrid(&h));
    assert!(!sp.iter().find(|p| p.id == "xconf").unwrap().install);
    assert!(sp.iter().find(|p| p.id == "xconf").unwrap().why.contains("nvidia"));
    assert!(sp.iter().find(|p| p.id == "bridge").unwrap().install);
    assert!(up.install);
    assert!(up.notes.iter().any(|n| n.contains("prime-run %command%")));
    assert!(!up.notes.iter().any(|n| n.contains("DRI_PRIME=")));

    let (_, _, _, sp, _) = check_profile("hybrid-output-wired");
    let xc = sp.iter().find(|p| p.id == "xconf").unwrap();
    assert!(xc.install && xc.warnings.iter().any(|w| w.contains("HDMI-A-2")));

    let (_, _, _, sp, _) = check_profile("hybrid-output-in-use");
    let xc = sp.iter().find(|p| p.id == "xconf").unwrap();
    assert!(!xc.install && xc.why.contains("HDMI-A-2"));

    let (asleep_root, h, _, sp, _) = check_profile("hybrid-asleep-output");
    assert!(sp.iter().find(|p| p.id == "xconf").unwrap().install);
    assert!(h.dgpus[0].outputs_in_use.is_empty());
    // Prove wake-free: chmod 000 on config & connector enabled of sleeping card must still work.
    let cfg = asleep_root.join("sys/devices/pci0000:00/0000:00:01.0/0000:01:00.0/config");
    let conn = asleep_root.join("sys/class/drm/card1-HDMI-A-2/enabled");
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&conn, fs::Permissions::from_mode(0o000)).unwrap();
    let mut env = EnvMap::new();
    env.insert("NFUA_SYSROOT".into(), asleep_root.to_string_lossy().into_owned());
    let h2 = detect::hybrid(&env);
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&conn, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(h2.verdict, "hybrid");
    assert!(h2.dgpus[0].outputs_in_use.is_empty());

    let (_, h, _, sp, _) = check_profile("apu-dgpu-laptop");
    assert_eq!(h.verdict, "hybrid");
    assert_eq!(h.igpu.as_ref().unwrap().slot.as_deref(), Some("0000:05:00.0"));
    assert!(sp.iter().find(|p| p.id == "xconf").unwrap().install);

    let (_, _, _, sp, _) = check_profile("bridge-auto");
    assert!(!sp.iter().find(|p| p.id == "bridge").unwrap().install);

    let (_, h, _, _, _) = check_profile("desktop-igpu-dgpu");
    assert_eq!(h.verdict, "none");
    assert!(h.reason.contains("panel"));

    let (_, h, _, _, _) = check_profile("panel-no-battery");
    assert_eq!(h.verdict, "none");
    assert!(h.reason.contains("not a laptop"));
    assert!(h.laptop.batteries.is_empty());
}

// ============================================================================= 2. SYSTEM MODE
// QA 2026-12-04: files the earlier script version wrote differ only by their undo hint; they are
// current (no backup, no rewrite, no update-grub), recorded as installed, and removed by --undo.
#[test]
fn test_system_files_with_earlier_undo_hint_are_current() {
    let td = TempDir::new("sys-legacy");
    let root = build_profile(td.path(), "older-hybrid-laptop", true);
    let env = env_for(td.path(), Some(&root), Some(&root));
    let (_, _, parts) = system_mode::gather(&env, None);
    let mut legacy = Vec::new();
    for f in parts.iter().filter(|p| p.install).flat_map(|p| p.files.iter()) {
        if let Some(old) = plan::legacy_text(&f.data) {
            assert!(String::from_utf8_lossy(&old).contains(plan::LEGACY_UNDO));
            let dest = root.join(f.dest.trim_start_matches('/'));
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(&dest, &old).unwrap();
            legacy.push((f.dest.clone(), dest, old));
        }
    }
    assert!(legacy.len() >= 2, "profile must plan files carrying the undo hint");
    assert!(legacy.iter().any(|(d, _, _)| d == plan::XCONF));

    let (rc, out, _) = run_cli(&["--system", "--dry-run"], &env, Some(1000));
    assert_eq!(rc, 0, "{out}");
    for (d, _, _) in &legacy {
        assert!(out.contains(&format!("{d} is current")), "{d}: {out}");
        assert!(!out.contains(&format!("would write {d} ")), "{d}: {out}");
    }

    let (rc, out, _) = run_cli(&["--system"], &env, Some(1000));
    assert_eq!(rc, 0, "{out}");
    for (d, p, old) in &legacy {
        assert_eq!(&fs::read(p).unwrap(), old, "{d} must stay untouched");
    }
    let (_, st_out, _) = run_cli(&["--system", "--status"], &env, Some(1000));
    let st: Value = serde_json::from_str(&st_out).unwrap();
    for (d, _, _) in &legacy {
        assert_eq!(st["files"][d.as_str()], "installed", "{d}");
    }

    let (rc, out, _) = run_cli(&["--system", "--undo"], &env, Some(1000));
    assert_eq!(rc, 0, "{out}");
    for (d, p, _) in &legacy {
        assert!(!p.exists(), "{d} must be removed by --undo");
    }
}

#[test]
fn test_same_as_planned_only_accepts_the_undo_hint_difference() {
    let want = format!("# head\n# Remove: {}\nX=1\n", plan::UNDO).into_bytes();
    let old = format!("# head\n# Remove: {}\nX=1\n", plan::LEGACY_UNDO).into_bytes();
    assert!(plan::same_as_planned(&want, &want));
    assert!(plan::same_as_planned(&old, &want));
    assert!(!plan::same_as_planned(b"# head\n# Remove: python3 install.py --system --undo\nX=2\n", &want));
    assert!(plan::legacy_text(b"X=1\n").is_none());
    assert!(!plan::same_as_planned(b"X=0\n", b"X=1\n"));
}

#[test]
fn test_system_install_backup_status_undo_skip_and_refusals() {
    let td = TempDir::new("sys");
    let root = build_profile(td.path(), "older-hybrid-laptop", true);
    let env = env_for(td.path(), Some(&root), Some(&root));
    let xconf_p = root.join(plan::XCONF.trim_start_matches('/'));
    let old_x = "# older hand-made file\nSection \"ServerFlags\"\nEndSection\n";
    fs::write(&xconf_p, old_x).unwrap();

    // Dry run writes nothing.
    let (rc, out, _) = run_cli(&["--system", "--dry-run"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(out.contains(&format!("would write {}", plan::XCONF)));
    assert_eq!(fs::read_to_string(&xconf_p).unwrap(), old_x);
    assert!(!system_mode::record_path(&env).exists());

    // Real install into fake root.
    let (rc, out, _) = run_cli(&["--system"], &env, Some(1000));
    assert_eq!(rc, 0, "{out}");
    assert!(fs::read_to_string(&xconf_p).unwrap().contains("AutoAddGPU"));
    assert_eq!(
        fs::read_to_string(root.join("sys/devices/pci0000:00/0000:00:01.0/power/control")).unwrap(),
        "auto\n"
    );

    // Status shows installed.
    let (rc, st_out, _) = run_cli(&["--system", "--status"], &env, Some(1000));
    assert_eq!(rc, 0);
    let st: Value = serde_json::from_str(&st_out).unwrap();
    assert_eq!(st["files"][plan::XCONF], "installed");
    assert_eq!(st["files"][plan::BRIDGE_RULE], "installed");
    assert_eq!(st["files"][plan::SYSCTL], "installed");
    assert_eq!(st["files"][plan::HELPER], "installed");

    // Second run is idempotent.
    let (rc, out2, _) = run_cli(&["--system"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(out2.contains("is current"));

    // Undo restores original xconf and removes managed files + record.
    let (rc, out3, _) = run_cli(&["--system", "--undo"], &env, Some(1000));
    assert_eq!(rc, 0, "{out3}");
    assert_eq!(fs::read_to_string(&xconf_p).unwrap(), old_x);
    assert!(!root.join(plan::BRIDGE_RULE.trim_start_matches('/')).exists());
    assert!(!root.join(plan::SYSCTL.trim_start_matches('/')).exists());
    assert_eq!(
        fs::read_to_string(root.join("sys/devices/pci0000:00/0000:00:01.0/power/control")).unwrap(),
        "on\n"
    );
    assert!(!system_mode::record_path(&env).exists());

    // Skip opt-out flow.
    let (rc, out_sk, _) = run_cli(&["--system", "--skip", "route,xconf"], &env, Some(1000));
    assert_eq!(rc, 0, "{out_sk}");
    assert!(!root.join(plan::SYSCTL.trim_start_matches('/')).exists());
    assert_eq!(system_mode::skipped(&env), vec!["route", "xconf"]);
    let (rc, _, err) = run_cli(&["--system", "--skip", "bogus"], &env, Some(1000));
    assert_eq!(rc, 2);
    assert!(err.contains("bogus"));

    // Refusals: agent markers, harness, euid 0, fake="/", prompt_problem.
    let mut real_env = env.clone();
    real_env.remove("NFUA_HWSETUP_ROOT");
    for marker in ["CLAUDE_X", "ANTIGRAVITY_AGENT", "AGY_ACCOUNT"] {
        let mut e = real_env.clone();
        e.insert(marker.into(), "1".into());
        let (rc, out, _) = run_cli(&["--system"], &e, Some(1000));
        assert_eq!(rc, 2, "{marker}: {out}");
        assert!(out.contains("automation session"));
    }
    assert!(system_mode::refusal("", false, &EnvMap::new(), Some(0))
        .unwrap()
        .contains("not with sudo"));
    assert!(system_mode::refusal("/", false, &EnvMap::new(), Some(1000))
        .unwrap()
        .contains("not /"));
    assert!(system_mode::prompt_problem_with(&EnvMap::new(), || false, || false)
        .unwrap()
        .contains("no terminal"));
    assert!(system_mode::prompt_problem_with(&EnvMap::new(), || true, || false).is_none());
    let mut ask = EnvMap::new();
    ask.insert("SUDO_ASKPASS".into(), "/usr/bin/ask".into());
    assert!(system_mode::prompt_problem_with(&ask, || false, || false).is_none());
}

#[test]
fn test_system_grubname_and_destdir_staging() {
    let td = TempDir::new("grub");
    let root = build_profile(td.path(), "this-pc", true);
    w(
        &root.join("etc/default/grub"),
        "GRUB_DEFAULT=0\nGRUB_DISTRIBUTOR='Kubuntu'\nGRUB_CMDLINE_LINUX_DEFAULT='quiet mitigations=off'",
    );
    let env = env_for(td.path(), Some(&root), Some(&root));
    let (rc, out, _) = run_cli(&["--system", "--skip", "route"], &env, Some(1000));
    assert_eq!(rc, 0, "{out}");
    let dropin = fs::read_to_string(root.join("etc/default/grub.d/60-nfua-distributor.cfg")).unwrap();
    assert!(dropin.ends_with("\nGRUB_DISTRIBUTOR=\"NFUA OS\"\n"));
    let colors = root.join("etc/grub.d/06_nfua_menu_colors");
    let sh_out = Command::new("sh").arg(&colors).output().unwrap();
    assert!(sh_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&sh_out.stdout),
        "set menu_color_normal=white/black\nset menu_color_highlight=black/light-gray\n"
    );
    let cmds = fs::read_to_string(root.join(system_mode::COMMAND_LOG.trim_start_matches('/'))).unwrap();
    assert_eq!(cmds.lines().filter(|l| *l == "update-grub").count(), 1);

    // Later drop-in overrides -> skipped.
    w(&root.join("etc/default/grub.d/90-own.cfg"), "GRUB_DISTRIBUTOR=\"Custom\"");
    let (rc, out2, _) = run_cli(&["--system", "--dry-run", "--skip", "route"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(out2.contains("90-own.cfg sets the name itself"));

    // Package staging (--system --destdir DIR).
    let stage = td.path().join("stage");
    let (rc, out_st, _) = run_cli(
        &["--system", "--destdir", &stage.to_string_lossy()],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out_st}");
    assert!(stage.join("usr/libexec/nfua/nfua-hwsetup-helper").is_file());
    assert!(stage.join("usr/libexec/nfua/nfua-gpu-firstboot").is_file());
    assert!(stage.join("usr/bin/prime-run").is_file());
    assert!(stage.join("usr/lib/systemd/system/nfua-gpu-firstboot.service").is_file());
    assert!(stage.join("etc/xdg/xdg-nfua/autostart/nfua-hwsetup-user.desktop").is_file());
    // Refuses /
    let (rc, _, _) = run_cli(&["--system", "--destdir", "/"], &env, Some(0));
    assert_eq!(rc, 2);
}

// ============================================================================= 3. USER MODE
#[test]
fn test_user_flags_merge_hybrid_refresh_auto_and_undo() {
    let f = plan::VAAPI_FEATURES.join(",");
    let own = "# mine\n--enable-features=Foo\n--ozone-platform-hint=auto\n\
               --enable-features=Bar,AcceleratedVideoEncoder\n\
               --disable-features=AcceleratedVideoDecodeLinuxZeroCopyGL\n";
    let t1 = user_mode::flags_text(Some(own), Some("/dev/dri/renderD129"), plan::VAAPI_FEATURES);
    assert_eq!(t1.matches("--enable-features=").count(), 1);
    assert!(t1.contains("--enable-features=Foo,Bar,AcceleratedVideoDecodeLinuxGL,AcceleratedVideoEncoder\n"));
    assert!(t1.trim_end().ends_with("--render-node-override=/dev/dri/renderD129"));
    assert_eq!(
        user_mode::flags_text(Some(&t1), Some("/dev/dri/renderD129"), plan::VAAPI_FEATURES),
        t1
    );
    let t2 = user_mode::flags_text(Some(&t1), None, &[]);
    assert!(t2.contains("--enable-features=Foo,Bar\n"));
    assert!(!t2.contains("AcceleratedVideoDecodeLinuxGL"));
    assert!(!t2.contains("render-node"));

    // End-to-end user install + refresh + undo + browser spec.
    let td = TempDir::new("user");
    let root = build_profile(td.path(), "igpu-amd-asleep", true);
    let mut env = env_for(td.path(), Some(&root), None);
    let (rc, out, _) = run_cli(
        &["--user", "--browser", "org.example.Browser=example-flags.conf"],
        &env,
        Some(1000),
    );
    assert_eq!(rc, 0, "{out}");
    let home = PathBuf::from(&env["HOME"]);
    let chr = fs::read_to_string(home.join(".config/chromium-flags.conf")).unwrap();
    let appf = fs::read_to_string(home.join(".var/app/org.example.Browser/config/example-flags.conf")).unwrap();
    let envf = fs::read_to_string(home.join(".config/environment.d/60-nfua-hwsetup-igpu.conf")).unwrap();
    assert!(chr.contains(&format!("--enable-features={f}\n")));
    assert!(chr.contains("--render-node-override=/dev/dri/renderD129\n"));
    assert!(appf.contains("--render-node-override=/dev/dri/renderD129\n"));
    assert!(envf.contains("DRI_PRIME=pci-0000_00_02_0\n"));

    // Switch Mesa -> NVIDIA hybrid: --refresh removes stale DRI_PRIME env file!
    let nv_root = build_profile(td.path(), "igpu-nvidia-asleep", true);
    env.insert("NFUA_SYSROOT".into(), nv_root.to_string_lossy().into_owned());
    let (rc, out_r, _) = run_cli(&["--user", "--refresh"], &env, Some(1000));
    assert_eq!(rc, 0, "{out_r}");
    assert!(!home.join(".config/environment.d/60-nfua-hwsetup-igpu.conf").exists());

    // Undo sets opt-out; --auto respects opt-out; explicit --user re-enables.
    let (rc, _, _) = run_cli(&["--user", "--undo"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(!home.join(".config/chromium-flags.conf").exists());
    let (rc, _, _) = run_cli(&["--user", "--auto"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(!home.join(".config/chromium-flags.conf").exists());
    let (rc, _, _) = run_cli(&["--user"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(home.join(".config/chromium-flags.conf").exists());

    // Bad --browser refused.
    assert!(user_mode::parse_browser("../evil=x-flags.conf", &env).is_err());
    assert!(user_mode::parse_browser("org.example.Browser=electron-flags.conf", &env).is_err());
}

// ============================================================================= 4. DISTRO MODE
fn write_regdb(path: &Path, codes: &[&str]) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let mut data = Vec::new();
    data.extend_from_slice(&0x52474442u32.to_be_bytes());
    data.extend_from_slice(&20u32.to_be_bytes());
    for (i, c) in codes.iter().enumerate() {
        data.extend_from_slice(c.as_bytes());
        data.extend_from_slice(&((100 + i) as u16).to_be_bytes());
    }
    data.extend_from_slice(&[0u8; 68]);
    fs::write(path, data).unwrap();
}

fn write_zoneinfo(root: &Path) {
    let z = root.join("usr/share/zoneinfo");
    w(
        &z.join("zone.tab"),
        "# stand-in\nUA\t+5026+03031\tEurope/Kyiv\tUkraine\nGB\t+513030-0000731\tEurope/London\nDE\t+5230+01322\tEurope/Berlin\nAQ\t-7750+16636\tAntarctica/McMurdo",
    );
    w(&z.join("zone1970.tab"), "UA\t+5026+03031\tEurope/Kyiv\nPT,ES\t+3843-00908\tEurope/Lisbon");
    w(&z.join("iso3166.tab"), "UA\tUkraine\nGB\tUK\nDE\tGermany\nUS\tUS\nPT\tPortugal");
    w(&z.join("tzdata.zi"), "L Europe/Kyiv Europe/Kiev\nL Europe/London GB");
}

#[test]
fn test_distro_formula_full_hard_rule_regdom_and_refusals() {
    let gib: u64 = 1 << 30;
    assert_eq!(distro_mode::min_free_kib(gib), 65536);
    assert_eq!(distro_mode::min_free_kib(4 * gib), 65536);
    assert_eq!(distro_mode::min_free_kib(16 * gib), 167772);
    assert_eq!(distro_mode::min_free_kib(64 * gib), 671089);
    assert_eq!(distro_mode::min_free_kib(128 * gib), 1048576);

    let td = TempDir::new("distro");
    let target = td.path().join("target");
    fs::create_dir_all(target.join("etc/sysctl.d")).unwrap();
    w(&target.join("etc/default/grub"), "GRUB_DEFAULT=0\nGRUB_DISTRIBUTOR=Ubuntu");
    w(&target.join("etc/default/locale"), "LANG=en_US.UTF-8");
    w(&target.join("etc/timezone"), "Europe/Kiev");
    w(&target.join("usr/lib/systemd/system-generators/zram-generator"), "bin");
    w(&target.join("boot/config-7.0.0"), "CONFIG_ZRAM_BACKEND_ZSTD=y");
    w(&target.join("usr/lib/systemd/system/nvidia-persistenced.service"), "[Unit]\n[Service]\nExecStart=/bin/true");
    w(&target.join("usr/bin/gpu-manager"), "#!/bin/sh\nexit 0");
    write_zoneinfo(&target);
    write_regdb(&target.join("usr/lib/firmware/regulatory.db"), &["00", "UA", "GB", "DE", "US", "PT"]);

    let running = td.path().join("running");
    w(&running.join("proc/meminfo"), "MemTotal:       16777216 kB");
    let mut env = env_for(td.path(), Some(&running), None);
    env.insert("NFUA_HARNESS".into(), "1".into());

    // --dry-run --json
    let (rc, js_out, _) = run_cli(
        &["--distro", "--target", &target.to_string_lossy(), "--dry-run", "--json"],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{js_out}");
    let js: Value = serde_json::from_str(&js_out).unwrap();
    assert_eq!(js["values"]["country"], "UA");
    let ids: Vec<&str> = js["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "memory",
            "mm-tmpfiles",
            "zram",
            "io-scheduler",
            "hid-pm",
            "coredump",
            "nvidia",
            "gpu-firstboot",
            "regdomain",
            "distributor"
        ]
    );

    // Full apply + idempotence + undo.
    let (rc, out, _) = run_cli(&["--distro", "--target", &target.to_string_lossy()], &env, Some(0));
    assert_eq!(rc, 0, "{out}");
    let mem_txt = fs::read_to_string(target.join("etc/sysctl.d/60-nfua-memory.conf")).unwrap();
    assert!(mem_txt.contains("vm.min_free_kbytes = 167772"));
    assert!(mem_txt.contains("vm.swappiness = 150"));
    assert!(mem_txt.contains("vm.page-cluster = 0"));
    assert!(mem_txt.contains("net.core.default_qdisc = fq"));
    assert!(mem_txt.contains("net.ipv4.tcp_congestion_control = bbr"));
    let mm_txt = fs::read_to_string(target.join("etc/tmpfiles.d/60-nfua-mm.conf")).unwrap();
    assert!(mm_txt.contains("w! /sys/kernel/mm/transparent_hugepage/enabled - - - - madvise"));
    assert!(mm_txt.contains("w! /sys/kernel/mm/lru_gen/min_ttl_ms - - - - 1000"));
    let zram_txt = fs::read_to_string(target.join("etc/systemd/zram-generator.conf")).unwrap();
    assert!(zram_txt.contains("zram-size = min(ram, 8192)"));
    assert!(zram_txt.contains("compression-algorithm = zstd"));
    let io_txt = fs::read_to_string(target.join("etc/udev/rules.d/60-nfua-io-scheduler.rules")).unwrap();
    assert!(io_txt.contains("mq-deadline") && io_txt.contains("bfq") && io_txt.contains("none"));
    let hid_txt = fs::read_to_string(target.join("etc/udev/rules.d/90-nfua-hid-no-autosuspend.rules")).unwrap();
    assert!(hid_txt.contains(r#"ATTR{bInterfaceClass}=="03""#));
    assert!(fs::read_to_string(target.join("etc/systemd/coredump.conf.d/60-nfua-coredump.conf")).unwrap().contains("MaxUse=150M"));
    assert!(fs::read_to_string(target.join("etc/modprobe.d/nfua-regdom.conf")).unwrap().contains("ieee80211_regdom=UA"));
    let grub_cfg = fs::read_to_string(target.join("etc/default/grub.d/60-nfua-distributor.cfg")).unwrap();
    assert!(!grub_cfg.contains("mitigations=off"));
    assert!(fs::symlink_metadata(target.join("etc/systemd/system/display-manager.service.wants/nfua-gpu-firstboot.service")).unwrap().file_type().is_symlink());

    // Undo removes cleanly.
    let (rc, out_u, _) = run_cli(&["--distro", "--target", &target.to_string_lossy(), "--undo"], &env, Some(0));
    assert_eq!(rc, 0, "{out_u}");
    assert!(!target.join("etc/sysctl.d/60-nfua-memory.conf").exists());
    assert!(!target.join("etc/tmpfiles.d/60-nfua-mm.conf").exists());
    assert!(!target.join("etc/udev/rules.d/60-nfua-io-scheduler.rules").exists());
    assert!(!target.join("etc/udev/rules.d/90-nfua-hid-no-autosuspend.rules").exists());
    assert!(!target.join("etc/modprobe.d/nfua-regdom.conf").exists());

    // Refuses / even on dry-run.
    let (rc, ref_out, _) = run_cli(&["--distro", "--target", "/", "--dry-run", "--json"], &env, Some(0));
    assert_eq!(rc, 2);
    let rjs: Value = serde_json::from_str(&ref_out).unwrap();
    assert!(rjs["refused"].as_str().unwrap().contains("running system's own root"));

    // euid 0 refuses --plan / --system / --user.
    let (rc, _, err) = run_cli(&["--plan"], &env, Some(0));
    assert_eq!(rc, 2);
    assert!(err.contains("only --distro and --boot run"));
}

// ============================================================================= 5. BOOT MODE
fn mk_nvidia_suspend_units(root: &Path) {
    for (unit, wants) in [
        ("nvidia-suspend.service", "systemd-suspend.service.wants"),
        ("nvidia-hibernate.service", "systemd-hibernate.service.wants"),
        ("nvidia-resume.service", "systemd-suspend.service.wants"),
    ] {
        let u = root.join("usr/lib/systemd/system").join(unit);
        w(&u, "[Unit]\nDescription=NVIDIA sleep hook");
        let link = root.join("etc/systemd/system").join(wants).join(unit);
        rel_link(Path::new(&format!("/usr/lib/systemd/system/{unit}")), &link);
    }
}

#[test]
fn test_boot_apply_undo_hardware_switch_and_gates() {
    let td = TempDir::new("boot");
    let root = build_profile(td.path(), "hybrid-nvidia-laptop", true);
    w(&root.join("sys/bus/pci/devices/0000:01:00.0/power/control"), "on");
    mk_nvidia_suspend_units(&root);
    let env = env_for(td.path(), Some(&root), None);

    let (rc, out, _) = run_cli(&["--boot", "--root", &root.to_string_lossy()], &env, Some(0));
    assert_eq!(rc, 0, "{out}");
    assert!(root.join(plan::NVIDIA_SLEEP_MODPROBE.trim_start_matches('/')).is_file());
    assert!(root.join(plan::DGPU_PM_RULE.trim_start_matches('/')).is_file());
    assert!(!root.join(plan::XCONF.trim_start_matches('/')).exists());
    assert!(!root.join("etc/skel/.config/environment.d/60-nfua-hwsetup-igpu.conf").exists());

    // In-place switch nvidia -> nouveau removes nvidia-sleep and adds DRI_PRIME,
    // but never writes AutoAddGPU off during unattended --boot.
    let dev1 = root.join("sys/devices/pci0000:00/0000:00:01.0/0000:01:00.0");
    fs::remove_file(dev1.join("driver")).unwrap();
    let nv_drv = root.join("sys/bus/pci/drivers/nouveau");
    fs::create_dir_all(&nv_drv).unwrap();
    rel_link(&nv_drv, &dev1.join("driver"));
    let (rc, out2, _) = run_cli(&["--boot", "--root", &root.to_string_lossy()], &env, Some(0));
    assert_eq!(rc, 0, "{out2}");
    assert!(!root.join(plan::NVIDIA_SLEEP_MODPROBE.trim_start_matches('/')).exists());
    assert!(!root.join(plan::XCONF.trim_start_matches('/')).exists());
    assert!(root.join("etc/skel/.config/environment.d/60-nfua-hwsetup-igpu.conf").is_file());

    // Undo cleans up everything.
    let (rc, _, _) = run_cli(&["--boot", "--root", &root.to_string_lossy(), "--undo"], &env, Some(0));
    assert_eq!(rc, 0);
    assert!(!root.join(boot_mode::BOOT_RECORD.trim_start_matches('/')).exists());

    // Real "/" gates.
    assert!(boot_mode::write_problem("/", &EnvMap::new(), Some(1000))
        .unwrap()
        .contains("must run as root"));
    let mut agent_env = EnvMap::new();
    agent_env.insert("CLAUDE_X".into(), "1".into());
    assert!(boot_mode::write_problem("/", &agent_env, Some(0))
        .unwrap()
        .contains("--dry-run"));
}

// ============================================================================= 6. HELPER (REGDOM)
struct MockAuthority {
    verdict: Mutex<regdom::AuthVerdict>,
    asked: Mutex<Vec<String>>,
    gate: Mutex<Option<Arc<Barrier>>>,
}

impl regdom::Authority for MockAuthority {
    fn check(&self, _sender: &str, action: &str, _interactive: bool) -> regdom::AuthVerdict {
        self.asked.lock().unwrap().push(action.to_string());
        let gate = self.gate.lock().unwrap().clone();
        if let Some(b) = gate {
            b.wait();
            b.wait();
        }
        self.verdict.lock().unwrap().clone()
    }
}

#[test]
fn test_helper_regdom_validation_polkit_automation_and_busy_limit() {
    assert_eq!(regdom::territory(Some("uk_UA.UTF-8")), Some("UA".into()));
    assert_eq!(regdom::territory(Some("sr_RS@latin")), Some("RS".into()));
    assert_eq!(regdom::territory(Some("uk_UA.\ninstall cfg80211 /bin/false")), None);
    assert_eq!(regdom::territory(Some("C.UTF-8")), None);
    assert_eq!(regdom::territory(Some("en_150")), None);

    let txt = regdom::modprobe_text("UA", "locale LANG=uk_UA.\ninstall cfg80211 /bin/false\r\n").unwrap();
    let active: Vec<&str> = txt.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    assert_eq!(active, vec!["options cfg80211 ieee80211_regdom=UA"]);
    assert!(!txt.contains('\r'));
    assert!(regdom::modprobe_text("U\nA", "x").is_err());

    let td = TempDir::new("helper");
    let root = td.path().join("root");
    write_zoneinfo(&root);
    write_regdb(&root.join("lib/firmware/regulatory.db"), &["00", "DE", "UA"]);
    w(&root.join("etc/timezone"), "Europe/Kyiv");
    w(&root.join("etc/default/locale"), "LANG=en_US.UTF-8");

    let iw_log = td.path().join("iw-calls");
    let iw_bin = td.path().join("iw");
    w(&iw_bin, &format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0", iw_log.display()));
    fs::set_permissions(&iw_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let proc_dir = td.path().join("proc");
    let mk_p = |pid: i32, ppid: i32, envb: &[u8]| {
        let p = proc_dir.join(pid.to_string());
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("stat"), format!("{pid} (app) S {ppid} 0 0")).unwrap();
        fs::write(p.join("environ"), envb).unwrap();
    };
    mk_p(100, 1, b"HOME=/tmp\0");
    mk_p(200, 1, b"CLAUDE_TEST=1\0");

    let auth = Arc::new(MockAuthority {
        verdict: Mutex::new(regdom::AuthVerdict::Yes),
        asked: Mutex::new(Vec::new()),
        gate: Mutex::new(None),
    });
    let mut core = regdom::HelperCore::new(
        regdom::HelperCtx::new(&root.to_string_lossy(), Some(iw_bin.to_string_lossy().into_owned())),
        auth.clone(),
        1,
    );
    core.proc_dir = proc_dir.clone();
    let core = Arc::new(core);

    let info: Value = serde_json::from_str(&core.get_info().unwrap()).unwrap();
    assert_eq!(info["derived"]["country"], "UA");
    assert_eq!(info["countries"], serde_json::json!(["DE", "UA"]));
    assert!(auth.asked.lock().unwrap().is_empty());

    // Automation caller refused BEFORE polkit.
    let err = core.set_regdomain(":1.1", 200, 1000, "UA").unwrap_err();
    assert_eq!(err.dbus_error_name(), "io.github.nfuaos.HwSetup1.Error.AutomationSession");
    assert!(auth.asked.lock().unwrap().is_empty());

    // Invalid country refused BEFORE polkit.
    let err = core.set_regdomain(":1.1", 100, 1000, "AQ").unwrap_err();
    assert_eq!(err.dbus_error_name(), "io.github.nfuaos.HwSetup1.Error.Invalid");
    assert!(auth.asked.lock().unwrap().is_empty());

    // Valid call succeeds.
    let res: Value = serde_json::from_str(&core.set_regdomain(":1.1", 100, 1000, "ua").unwrap()).unwrap();
    assert_eq!(res["applied"], "UA");
    assert_eq!(res["applied_now"], true);
    assert_eq!(fs::read_to_string(&iw_log).unwrap().trim(), "reg set UA");

    // Polkit Dismissed / No.
    *auth.verdict.lock().unwrap() = regdom::AuthVerdict::Dismissed("dismissed".into());
    assert_eq!(
        core.set_regdomain(":1.1", 100, 1000, "DE").unwrap_err().dbus_error_name(),
        "io.github.nfuaos.HwSetup1.Error.Dismissed"
    );
    *auth.verdict.lock().unwrap() = regdom::AuthVerdict::Yes;

    // Reset to world rules "00".
    let res0: Value = serde_json::from_str(&core.set_regdomain(":1.1", 100, 1000, "00").unwrap()).unwrap();
    assert_eq!(res0["applied"], "00");
    assert!(!root.join("etc/modprobe.d/nfua-regdom.conf").exists());

    // Concurrency limit MAX_REQUESTS = 4 -> 5th gets Busy immediately.
    let barrier = Arc::new(Barrier::new(regdom::MAX_REQUESTS + 1));
    *auth.gate.lock().unwrap() = Some(barrier.clone());
    let mut handles = Vec::new();
    for _ in 0..regdom::MAX_REQUESTS {
        let c = core.clone();
        handles.push(std::thread::spawn(move || c.set_regdomain(":1.2", 100, 1000, "DE")));
    }
    barrier.wait(); // All 4 slots are inside authority.check().
    let busy_err = core.get_info().unwrap_err();
    assert_eq!(busy_err.dbus_error_name(), "io.github.nfuaos.HwSetup1.Error.Busy");
    barrier.wait(); // Release all 4 slots.
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    *auth.gate.lock().unwrap() = None;
    assert!(core.get_info().is_ok());
}

// ============================================================================= 7. ROUTE HEAL
#[test]
fn test_route_heal_restores_lost_cable_route_and_fails_closed() {
    let td = TempDir::new("routeheal");
    let net = td.path().join("sys/class/net");
    mk_nic(td.path(), "eno1", "ethernet", "up", true);
    mk_nic(td.path(), "wlo1", "wireless", "up", true);
    mk_nic(td.path(), "tun0", "tunnel", "unknown", false);

    let addrs = serde_json::json!([
        {"ifname": "eno1", "operstate": "UP", "addr_info": [
            {"family": "inet", "local": "198.51.100.50", "prefixlen": 24, "scope": "global"},
            {"family": "inet", "local": "198.51.100.51", "prefixlen": 24, "scope": "global", "secondary": true}
        ]},
        {"ifname": "wlo1", "operstate": "UP", "addr_info": [
            {"family": "inet", "local": "198.51.100.60", "prefixlen": 24, "scope": "global"}
        ]},
        {"ifname": "tun0", "operstate": "UNKNOWN", "addr_info": [
            {"family": "inet", "local": "100.64.0.5", "prefixlen": 10, "scope": "global"}
        ]}
    ]);
    let routes = serde_json::json!([
        {"dst": "default", "gateway": "198.51.100.1", "dev": "eno1", "metric": 100},
        {"dst": "default", "gateway": "198.51.100.1", "dev": "wlo1", "metric": 600},
        {"dst": "198.51.100.0/24", "dev": "wlo1", "metric": 600}
    ]);

    let mut runner = |argv: &[String]| -> Result<String, String> {
        if argv.len() >= 5 && argv[1..5] == ["-j", "-4", "addr", "show"] {
            return Ok(addrs.to_string());
        }
        if argv.len() >= 4 && argv[1..4] == ["-j", "-4", "route"] {
            return Ok(routes.to_string());
        }
        Ok(String::new())
    };
    let mut logs = Vec::new();
    let done = route_heal::heal(&mut runner, "ip", &net, |m| logs.push(m.to_string()));
    assert_eq!(done.len(), 1);
    assert_eq!(
        done[0],
        vec!["ip", "-4", "route", "add", "198.51.100.0/24", "dev", "eno1", "proto", "kernel", "scope", "link", "src", "198.51.100.50", "metric", "100"]
    );

    // Failed ip -j route must add nothing (fail closed).
    let mut failing = |argv: &[String]| -> Result<String, String> {
        if argv.contains(&"route".to_string()) {
            return Err("RTNETLINK error".into());
        }
        Ok(addrs.to_string())
    };
    let done2 = route_heal::heal(&mut failing, "ip", &net, |_| {});
    assert!(done2.is_empty());
}

// ============================================================================= 8. FIRSTBOOT
#[test]
fn test_firstboot_fingerprint_conditions_and_aud20_reconcile() {
    let td = TempDir::new("firstboot");
    let r = td.path().join("fb");
    mk_common(&r);
    mk_card(&r, 0, &[], "0000:00:02.0", "0x8086", "0x46a6", "i915", true, 128, &["eDP-1"], &["eDP-1"], "active", true);
    mk_bridge(&r, "0000:00:01.0", "on", "0x8086", "0x0151");
    mk_card(&r, 1, &["0000:00:01.0"], "0000:01:00.0", "0x10de", "0x25a0", "nouveau", false, 129, &["HDMI-A-2"], &[], "active", true);

    let gm_log = r.join("gm-calls");
    let gm = r.join("usr/bin/gpu-manager");
    w(&gm, &format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0", gm_log.display()));
    fs::set_permissions(&gm, fs::Permissions::from_mode(0o755)).unwrap();

    let marked = "# nfua-hwsetup, hybrid GPU sleep.\nSection \"ServerFlags\"\n    Option \"AutoAddGPU\" \"off\"\nEndSection";
    let xconf = r.join("etc/X11/xorg.conf.d/31-nfua-hybrid-gpu-sleep.conf");
    let bk = r.join("var/backups/nfua-hwsetup/xconf-before-nvidia.conf");
    w(&xconf, marked);

    let env = EnvMap::new();
    let mut out = Vec::new();
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |s| out.push(s.to_string())), 0);
    assert_eq!(fs::read_to_string(&gm_log).unwrap().lines().count(), 1);
    assert!(xconf.is_file());
    assert!(!bk.exists());

    // Second boot unchanged: gpu-manager NOT run again.
    out.clear();
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |s| out.push(s.to_string())), 0);
    assert_eq!(fs::read_to_string(&gm_log).unwrap().lines().count(), 1);
    assert!(out.iter().any(|l| l.contains("unchanged")));

    // Switch dGPU driver nouveau -> nvidia: marked xconf moved to 0700 backup dir.
    let dev1 = r.join("sys/devices/pci0000:00/0000:00:01.0/0000:01:00.0");
    fs::remove_file(dev1.join("driver")).unwrap();
    let nv_drv = r.join("sys/bus/pci/drivers/nvidia");
    fs::create_dir_all(&nv_drv).unwrap();
    rel_link(&nv_drv, &dev1.join("driver"));
    out.clear();
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |s| out.push(s.to_string())), 0);
    assert!(!xconf.exists());
    assert!(bk.is_file());
    assert_eq!(fs::metadata(bk.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);

    // Switch back nvidia -> nouveau: marked xconf restored.
    fs::remove_file(dev1.join("driver")).unwrap();
    let nouv_drv = r.join("sys/bus/pci/drivers/nouveau");
    rel_link(&nouv_drv, &dev1.join("driver"));
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |_| {}), 0);
    assert!(xconf.is_file());
    assert!(!bk.exists());

    // Stock gpu-manager.service with !nogpumanager in cmdline: switched off, nothing runs.
    let r2 = td.path().join("fb-cmdline");
    pci_dev(&r2, &[], "0000:2b:00.0", ("0x10de", "0x2782", "0x030000"), Some("on"), Some("active"));
    w(&r2.join("usr/lib/systemd/system/gpu-manager.service"), "[Unit]\nConditionKernelCommandLine=!nogpumanager\nConditionPathExists=/etc/missing");
    fs::create_dir_all(r2.join("etc/systemd/system/display-manager.service.wants")).unwrap();
    symlink("/usr/lib/systemd/system/gpu-manager.service", r2.join("etc/systemd/system/display-manager.service.wants/gpu-manager.service")).unwrap();
    w(&r2.join("proc/cmdline"), "root=UUID=0 ro nogpumanager quiet");
    let gm2_log = r2.join("gm-calls");
    let gm2 = r2.join("usr/bin/gpu-manager");
    w(&gm2, &format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0", gm2_log.display()));
    fs::set_permissions(&gm2, fs::Permissions::from_mode(0o755)).unwrap();
    let mut out2 = Vec::new();
    assert_eq!(firstboot::main_firstboot(Some(&r2.to_string_lossy()), &env, &mut |s| out2.push(s.to_string())), 0);
    assert!(!gm2_log.exists());
    assert!(out2.iter().any(|l| l.contains("switched off on the kernel command line (nogpumanager)")));

    // Verify helper checks: MAX_DEPTH constant and check_code.
    assert_eq!(MAX_DEPTH, 128);
    let mut valid = BTreeSet::new();
    valid.insert("DE".to_string());
    assert_eq!(regdom::check_code("de", &valid).unwrap(), "DE");
    assert_eq!(regdom::check_code("00", &BTreeSet::new()).unwrap(), "00");
    // Verify --version output matches Python reference.
    let (rc, ver, _) = run_cli(&["--version"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert_eq!(ver, "0.3.1");
}

#[test]
fn test_plan_json_and_usage_errors() {
    let td = TempDir::new("cli");
    let root = build_profile(td.path(), "older-hybrid-laptop", true);
    let env = env_for(td.path(), Some(&root), Some(&root));
    let (rc, out, _) = run_cli(&["--plan", "--json"], &env, Some(1000));
    assert_eq!(rc, 0);
    let js: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(js["graphics"]["verdict"], "hybrid");
    let sys_ids: Vec<&str> = js["system"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(sys_ids, vec!["xconf", "bridge", "route", "regdomain", "distributor"]);

    for bad in [
        &[][..],
        &["--system", "--undo", "--status"][..],
        &["--system", "--json"][..],
        &["--plan", "--undo"][..],
        &["--system", "--user"][..],
        &["--user", "--refresh", "--dry-run"][..],
        &["--distro", "--target", "/tmp", "--ram-bytes", "0"][..],
    ] {
        let (rc, _, err) = run_cli(bad, &env, Some(1000));
        assert_eq!(rc, 2, "expected exit 2 for {bad:?}");
        assert!(!err.is_empty());
    }
    let _ = BTreeMap::<String, String>::new();
}

// ============================================================================= 12. CHAOS / MALFORMED INPUT
#[test]
fn test_desktop_group_header_never_panics_on_lone_brackets() {
    assert_eq!(user_mode::group_header("[Desktop Entry]"), Some("Desktop Entry"));
    assert_eq!(user_mode::group_header("[]"), Some(""));
    // A lone `[` used to slice `s[1..0]` and panic while merging the user's autostart overrides.
    assert_eq!(user_mode::group_header("["), None);
    assert_eq!(user_mode::group_header("]"), None);
    assert_eq!(user_mode::group_header("[x"), None);
    assert_eq!(user_mode::group_header(""), None);
}

#[test]
fn test_xconf_plan_refuses_hybrid_verdict_without_igpu() {
    let td = TempDir::new("noigpu");
    let mut env = EnvMap::new();
    env.insert("NFUA_SYSROOT".into(), td.path().to_string_lossy().into_owned());
    let mut h = detect::hybrid(&env);
    h.verdict = "hybrid".to_string();
    h.igpu = None;
    h.reason = "inconsistent report".to_string();
    let p = plan::xconf_plan(&h);
    assert!(!p.install);
    assert!(p.files.is_empty());
    assert_eq!(p.why, "inconsistent report");
}

#[test]
fn test_corrupt_records_and_empty_args_do_not_panic() {
    let td = TempDir::new("chaos");
    let env = env_for(td.path(), Some(td.path()), None);
    let home = PathBuf::from(&env["HOME"]);
    for (rel, junk) in [
        (".config/nfua-hwsetup/install-state.json", "{\"files\": [1, 2"),
        (".local/share/nfua-hwsetup/system-record.json", "\u{0}\u{1}not json"),
    ] {
        let p = home.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, junk).unwrap();
    }
    let (rc, out, _) = run_cli(&["--user", "--status"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(serde_json::from_str::<Value>(&out).is_ok());
    let (rc, out, _) = run_cli(&["--system", "--status"], &env, Some(1000));
    assert_eq!(rc, 0);
    assert!(serde_json::from_str::<Value>(&out).is_ok());
    let (rc, _, err) = run_cli(&[], &env, Some(1000));
    assert_eq!(rc, 2);
    assert!(err.starts_with("usage:"));
}

#[test]
fn test_prime_run_supports_mesa_and_firstboot_reconciles_mesa_hybrid() {
    let prime = std::str::from_utf8(plan::PRIME_RUN_BYTES).unwrap();
    assert!(prime.contains("DRI_PRIME=1"), "prime-run must support Intel+AMD Mesa offload");
    assert!(prime.contains("__NV_PRIME_RENDER_OFFLOAD=1"), "prime-run must keep NVIDIA offload");

    // Mesa hybrid laptop (i915 + amdgpu) with same PCI fingerprint across boots:
    // plugging a monitor into amdgpu moves AutoAddGPU-off out, unplugging restores it!
    let td = TempDir::new("mesa-reconcile");
    let r = td.path().join("fb-mesa");
    mk_common(&r);
    mk_card(&r, 0, &[], "0000:00:02.0", "0x8086", "0x46a6", "i915", true, 128, &["eDP-1"], &["eDP-1"], "active", true);
    mk_bridge(&r, "0000:00:01.0", "on", "0x8086", "0x0151");
    mk_card(&r, 1, &["0000:00:01.0"], "0000:01:00.0", "0x1002", "0x6660", "amdgpu", false, 129, &["HDMI-A-1"], &[], "suspended", true);

    let marked = "# nfua-hwsetup, hybrid GPU sleep.\nSection \"ServerFlags\"\n    Option \"AutoAddGPU\" \"off\"\nEndSection";
    let xconf = r.join("etc/X11/xorg.conf.d/31-nfua-hybrid-gpu-sleep.conf");
    let bk = r.join("var/backups/nfua-hwsetup/xconf-before-nvidia.conf");
    w(&xconf, marked);
    let env = EnvMap::new();

    // First boot: no active dGPU output -> xconf stays in place, fingerprint recorded.
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |_| {}), 0);
    assert!(xconf.is_file());
    assert!(!bk.exists());

    // Plug external monitor onto amdgpu -> dGPU wakes active + HDMI-A-1 connected, SAME PCI fingerprint!
    let dev1 = r.join("sys/devices/pci0000:00/0000:00:01.0/0000:01:00.0");
    w(&dev1.join("power/runtime_status"), "active");
    w(&r.join("sys/class/drm/card1-HDMI-A-1/status"), "connected");
    w(&r.join("sys/class/drm/card1-HDMI-A-1/enabled"), "enabled");
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |_| {}), 0);
    assert!(!xconf.exists(), "must reconcile xconf on Mesa hybrid even when PCI fingerprint unchanged");
    assert!(bk.is_file());

    // Unplug monitor -> dGPU goes back to suspended with no outputs -> xconf restored with same fingerprint!
    w(&r.join("sys/class/drm/card1-HDMI-A-1/status"), "disconnected");
    w(&r.join("sys/class/drm/card1-HDMI-A-1/enabled"), "disabled");
    w(&dev1.join("power/runtime_status"), "suspended");
    assert_eq!(firstboot::main_firstboot(Some(&r.to_string_lossy()), &env, &mut |_| {}), 0);
    assert!(xconf.is_file(), "must restore xconf when Mesa dGPU output disconnects");
    assert!(!bk.exists());
}

// ============================================================================= 13. PILLAR 3B: RAM TIERS, MM TMPFILES, UDEV, MESA HYBRID BOOT & HARDENING
#[test]
fn test_distro_ram_tiers_sysctls_zram_and_disk_swap() {
    let gib = distro_mode::GIB;
    let mib = distro_mode::MIB;

    struct TierCase {
        ram_gib: u64,
        min_free: u64,
        wmark: u64,
        swap_zram: u64,
        swap_disk: u64,
        dirty: u64,
        dirty_bg: u64,
        vfs: u64,
        max_map: u64,
        thp: &'static str,
        zram_size: &'static str,
    }

    let cases = [
        TierCase {
            ram_gib: 4,
            min_free: 65536,
            wmark: 125,
            swap_zram: 150,
            swap_disk: 100,
            dirty: 128 * mib,
            dirty_bg: 32 * mib,
            vfs: 100,
            max_map: 1_048_576,
            thp: "madvise",
            zram_size: "min(ram, 8192)",
        },
        TierCase {
            ram_gib: 8,
            min_free: 83886,
            wmark: 125,
            swap_zram: 150,
            swap_disk: 100,
            dirty: 128 * mib,
            dirty_bg: 32 * mib,
            vfs: 100,
            max_map: 1_048_576,
            thp: "madvise",
            zram_size: "min(ram, 8192)",
        },
        TierCase {
            ram_gib: 16,
            min_free: 167772,
            wmark: 150,
            swap_zram: 150,
            swap_disk: 100,
            dirty: 256 * mib,
            dirty_bg: 64 * mib,
            vfs: 75,
            max_map: 2_147_483_642,
            thp: "madvise",
            zram_size: "min(ram, 8192)",
        },
        TierCase {
            ram_gib: 32,
            min_free: 335544,
            wmark: 200,
            swap_zram: 120,
            swap_disk: 100,
            dirty: 512 * mib,
            dirty_bg: 128 * mib,
            vfs: 50,
            max_map: 2_147_483_642,
            thp: "always",
            zram_size: "min(ram, 24576)",
        },
        TierCase {
            ram_gib: 64,
            min_free: 671089,
            wmark: 200,
            swap_zram: 100,
            swap_disk: 60,
            dirty: gib,
            dirty_bg: 256 * mib,
            vfs: 50,
            max_map: 2_147_483_642,
            thp: "always",
            zram_size: "min(ram, 32768)",
        },
        TierCase {
            ram_gib: 128,
            min_free: 1048576,
            wmark: 200,
            swap_zram: 100,
            swap_disk: 60,
            dirty: gib,
            dirty_bg: 256 * mib,
            vfs: 50,
            max_map: 2_147_483_642,
            thp: "always",
            zram_size: "min(ram, 32768)",
        },
    ];

    for c in &cases {
        let td = TempDir::new(&format!("tier-{}g", c.ram_gib));
        let target = td.path().join("target");
        fs::create_dir_all(target.join("etc/sysctl.d")).unwrap();
        w(&target.join("usr/lib/systemd/system-generators/zram-generator"), "bin");
        w(&target.join("boot/config-7.0.0"), "CONFIG_ZRAM_BACKEND_ZSTD=y");
        w(&target.join("etc/default/grub"), "GRUB_DEFAULT=0\n");

        let mut env = env_for(td.path(), None, None);
        env.insert("NFUA_HARNESS".into(), "1".into());
        let ram_bytes = (c.ram_gib * gib).to_string();

        // Pure zram pass.
        let (rc, out, _) = run_cli(
            &[
                "--distro",
                "--target",
                &target.to_string_lossy(),
                "--ram-bytes",
                &ram_bytes,
            ],
            &env,
            Some(0),
        );
        assert_eq!(rc, 0, "{} GiB: {out}", c.ram_gib);

        let mem = fs::read_to_string(target.join("etc/sysctl.d/60-nfua-memory.conf")).unwrap();
        let expected_lines = [
            format!("vm.min_free_kbytes = {}", c.min_free),
            format!("vm.watermark_scale_factor = {}", c.wmark),
            "vm.watermark_boost_factor = 0".to_string(),
            format!("vm.swappiness = {}", c.swap_zram),
            "vm.page-cluster = 0".to_string(),
            format!("vm.dirty_bytes = {}", c.dirty),
            format!("vm.dirty_background_bytes = {}", c.dirty_bg),
            format!("vm.vfs_cache_pressure = {}", c.vfs),
            "vm.compaction_proactiveness = 0".to_string(),
            format!("vm.max_map_count = {}", c.max_map),
            "kernel.split_lock_mitigate = 0".to_string(),
            "kernel.nmi_watchdog = 0".to_string(),
            "net.core.default_qdisc = fq".to_string(),
            "net.ipv4.tcp_congestion_control = bbr".to_string(),
        ];
        for line in &expected_lines {
            assert!(
                mem.lines().any(|l| l == line),
                "{} GiB missing `{line}` in:\n{mem}",
                c.ram_gib
            );
        }

        let zram = fs::read_to_string(target.join("etc/systemd/zram-generator.conf")).unwrap();
        assert!(
            zram.lines().any(|l| l == format!("zram-size = {}", c.zram_size)),
            "{} GiB wrong zram-size:\n{zram}",
            c.ram_gib
        );
        assert!(!zram.lines().any(|l| l == "zram-size = ram"));

        let mm = fs::read_to_string(target.join("etc/tmpfiles.d/60-nfua-mm.conf")).unwrap();
        for expected in [
            "w! /sys/kernel/mm/transparent_hugepage/defrag - - - - defer+madvise",
            &format!("w! /sys/kernel/mm/transparent_hugepage/enabled - - - - {}", c.thp),
            "w! /sys/kernel/mm/transparent_hugepage/hugepages-64kB/enabled - - - - always",
            "w! /sys/kernel/mm/transparent_hugepage/hugepages-16kB/enabled - - - - inherit",
            "w! /sys/kernel/mm/transparent_hugepage/khugepaged/max_ptes_none - - - - 0",
            "w! /sys/kernel/mm/lru_gen/min_ttl_ms - - - - 1000",
        ] {
            assert!(
                mm.lines().any(|l| l == expected),
                "{} GiB missing `{expected}` in:\n{mm}",
                c.ram_gib
            );
        }

        // GRUB defaults never inject mitigations=off.
        let grub_dropin =
            fs::read_to_string(target.join("etc/default/grub.d/60-nfua-distributor.cfg")).unwrap();
        assert!(!grub_dropin.contains("mitigations=off"));

        // Disk swap present -> swappiness switches to disk-swap tier.
        w(&target.join("etc/fstab"), "/swapfile none swap sw 0 0");
        let (rc, out2, _) = run_cli(
            &[
                "--distro",
                "--target",
                &target.to_string_lossy(),
                "--ram-bytes",
                &ram_bytes,
            ],
            &env,
            Some(0),
        );
        assert_eq!(rc, 0, "{} GiB disk swap: {out2}", c.ram_gib);
        let mem_disk = fs::read_to_string(target.join("etc/sysctl.d/60-nfua-memory.conf")).unwrap();
        assert!(
            mem_disk.lines().any(|l| l == format!("vm.swappiness = {}", c.swap_disk)),
            "{} GiB disk swap expected vm.swappiness = {}:\n{mem_disk}",
            c.ram_gib,
            c.swap_disk
        );
    }

    // Realistic firmware-reserved MemTotal values (e.g. 62.7 GiB on 64 GB host, 31.2 GiB on 32 GB laptop).
    let t64_real = distro_mode::ram_tuning(62 * gib + 700 * mib);
    assert_eq!(t64_real.swappiness_zram, 100);
    assert_eq!(t64_real.swappiness_disk, 60);
    assert_eq!(t64_real.zram_size, "min(ram, 32768)");
    assert_eq!(t64_real.thp_enabled, "always");

    let t32_real = distro_mode::ram_tuning(31 * gib + 200 * mib);
    assert_eq!(t32_real.swappiness_zram, 120);
    assert_eq!(t32_real.swappiness_disk, 100);
    assert_eq!(t32_real.zram_size, "min(ram, 24576)");
    assert_eq!(t32_real.thp_enabled, "always");
    assert_eq!(t32_real.watermark_scale_factor, 200);
}

#[test]
fn test_distro_udev_rules_and_override_respect() {
    let td = TempDir::new("distro-udev");
    let target = td.path().join("target");
    fs::create_dir_all(target.join("etc")).unwrap();
    let mut env = env_for(td.path(), None, None);
    env.insert("NFUA_HARNESS".into(), "1".into());

    let (rc, out, _) = run_cli(
        &[
            "--distro",
            "--target",
            &target.to_string_lossy(),
            "--ram-bytes",
            &(16 * distro_mode::GIB).to_string(),
        ],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out}");

    let io_rules =
        fs::read_to_string(target.join("etc/udev/rules.d/60-nfua-io-scheduler.rules")).unwrap();
    assert!(io_rules.contains(r#"KERNEL=="nvme[0-9]*n[0-9]*""#));
    assert!(io_rules.contains(r#"ATTR{queue/scheduler}="none""#));
    assert!(io_rules.contains(r#"ATTR{queue/rotational}=="0", TEST=="queue/scheduler", ATTR{queue/scheduler}="mq-deadline""#));
    assert!(io_rules.contains(r#"ATTR{queue/rotational}=="1", TEST=="queue/scheduler", ATTR{queue/scheduler}="bfq""#));

    let hid_rules =
        fs::read_to_string(target.join("etc/udev/rules.d/90-nfua-hid-no-autosuspend.rules")).unwrap();
    let active_hid: Vec<&str> = hid_rules
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .collect();
    assert_eq!(active_hid.len(), 1);
    assert!(active_hid[0].contains(r#"SUBSYSTEM=="usb""#));
    assert!(active_hid[0].contains(r#"ATTR{bInterfaceClass}=="03""#));
    assert!(active_hid[0].contains(r#"ATTR{../power/control}="on""#));

    // Target's own udev and tmpfiles overrides are left alone.
    let target2 = td.path().join("target2");
    fs::create_dir_all(target2.join("etc/udev/rules.d")).unwrap();
    w(
        &target2.join("etc/udev/rules.d/50-custom-sched.rules"),
        r#"ACTION=="add", KERNEL=="sd*", ATTR{queue/scheduler}="none""#,
    );
    w(
        &target2.join("etc/tmpfiles.d/50-custom-thp.conf"),
        "w! /sys/kernel/mm/transparent_hugepage/enabled - - - - never",
    );
    let (rc, out2, _) = run_cli(
        &[
            "--distro",
            "--target",
            &target2.to_string_lossy(),
            "--ram-bytes",
            &(32 * distro_mode::GIB).to_string(),
        ],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out2}");
    assert!(!target2.join("etc/udev/rules.d/60-nfua-io-scheduler.rules").exists());
    let mm2 = fs::read_to_string(target2.join("etc/tmpfiles.d/60-nfua-mm.conf")).unwrap();
    assert!(!mm2.contains("/sys/kernel/mm/transparent_hugepage/enabled"));
    assert!(mm2.contains("/sys/kernel/mm/lru_gen/min_ttl_ms"));
}

#[test]
fn test_mesa_hybrid_boot_never_writes_autoaddgpu_off() {
    let td = TempDir::new("mesa-boot");
    for prof in ["hybrid-output-wired", "older-hybrid-laptop", "apu-dgpu-laptop"] {
        let root = build_profile(td.path(), prof, true);
        let env = env_for(td.path(), Some(&root), None);
        let (rc, js_out, _) = run_cli(
            &["--boot", "--root", &root.to_string_lossy(), "--dry-run", "--json"],
            &env,
            Some(0),
        );
        assert_eq!(rc, 0, "{prof}: {js_out}");
        let js: Value = serde_json::from_str(&js_out).unwrap();
        let xconf_part = js["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "xconf")
            .unwrap();
        assert_eq!(xconf_part["install"], false, "{prof}: --boot must not install xconf");
        assert!(xconf_part["files"].as_array().unwrap().is_empty());

        // Real --boot apply into fake root writes bridge/skel rules, NEVER AutoAddGPU off.
        let (rc, out, _) = run_cli(&["--boot", "--root", &root.to_string_lossy()], &env, Some(0));
        assert_eq!(rc, 0, "{prof}: {out}");
        assert!(
            !root.join(plan::XCONF.trim_start_matches('/')).exists(),
            "{prof}: --boot must not write {}",
            plan::XCONF
        );
        assert!(root.join(plan::BRIDGE_RULE.trim_start_matches('/')).is_file());
        assert!(root
            .join("etc/skel/.config/environment.d/60-nfua-hwsetup-igpu.conf")
            .is_file());
    }
}

#[test]
fn test_nvidia_sleep_requires_suspend_units_and_atomic_root_write() {
    let td = TempDir::new("nv-suspend-gate");

    // 1. Units missing -> nvidia-sleep skipped.
    let root_missing = build_profile(td.path(), "hybrid-nvidia-laptop", true);
    let env = env_for(td.path(), Some(&root_missing), None);
    let (rc, out, _) = run_cli(
        &["--boot", "--root", &root_missing.to_string_lossy()],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out}");
    assert!(!root_missing
        .join(plan::NVIDIA_SLEEP_MODPROBE.trim_start_matches('/'))
        .exists());
    assert!(out.contains("nvidia-suspend.service"));

    // 2. Units exist on disk but NOT enabled (.wants missing) -> skipped.
    for unit in plan::NVIDIA_SUSPEND_UNITS {
        w(
            &root_missing.join("usr/lib/systemd/system").join(unit),
            "[Unit]\nDescription=NVIDIA sleep hook",
        );
    }
    let (rc, out_dis, _) = run_cli(
        &["--boot", "--root", &root_missing.to_string_lossy()],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out_dis}");
    assert!(!root_missing
        .join(plan::NVIDIA_SLEEP_MODPROBE.trim_start_matches('/'))
        .exists());

    // 3. Units enabled, then one masked -> skipped; unmasked -> installed.
    mk_nvidia_suspend_units(&root_missing);
    rel_link(
        Path::new("/dev/null"),
        &root_missing.join("etc/systemd/system/nvidia-resume.service"),
    );
    let (rc, out_mask, _) = run_cli(
        &["--boot", "--root", &root_missing.to_string_lossy()],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out_mask}");
    assert!(!root_missing
        .join(plan::NVIDIA_SLEEP_MODPROBE.trim_start_matches('/'))
        .exists());
    assert!(out_mask.contains("nvidia-resume.service"));

    fs::remove_file(root_missing.join("etc/systemd/system/nvidia-resume.service")).unwrap();
    let (rc, out_ok, _) = run_cli(
        &["--boot", "--root", &root_missing.to_string_lossy()],
        &env,
        Some(0),
    );
    assert_eq!(rc, 0, "{out_ok}");
    assert!(root_missing
        .join(plan::NVIDIA_SLEEP_MODPROBE.trim_start_matches('/'))
        .is_file());

    // 4. Atomic write via system_mode::Root::write leaves no leftover temp files.
    let fake = td.path().join("atomic-root");
    fs::create_dir_all(&fake).unwrap();
    let env_atomic = env_for(td.path(), Some(&fake), Some(&fake));
    let r = system_mode::Root::new(fake.to_string_lossy().into_owned(), false, &env_atomic);
    let ok = r
        .write("/etc/sysctl.d/99-test.conf", b"vm.swappiness = 100\n", 0o644, &mut |_| {})
        .unwrap();
    assert!(ok);
    let dest = fake.join("etc/sysctl.d/99-test.conf");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "vm.swappiness = 100\n");
    assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o644);
    let entries: Vec<String> = fs::read_dir(fake.join("etc/sysctl.d"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["99-test.conf"]);
}
