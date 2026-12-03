//! The hardware commands against a fake machine. Every system tool they could start is a
//! stand-in that records its call, so a change that slips through the gate is noticed.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Machine(PathBuf);

impl Machine {
    fn new(tag: &str) -> Self {
        let t = std::env::temp_dir().join(format!("nfua-devices-hw-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&t);
        for d in ["bin", "rt", "root/proc", "root/sys/block"] {
            fs::create_dir_all(t.join(d)).unwrap();
        }
        for tool in ["udisksctl", "sync", "pactl", "nfua-settings"] {
            let p = t.join("bin").join(tool);
            fs::write(&p, format!("#!/bin/sh\necho \"{tool} $*\" >> {}/calls\n", t.display())).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let m = Self(t);
        m.disk("pci0/usb1/1-2/host6", "sde", "1");
        m.disk("pci0/ata1/host0", "sda", "0");
        m.disk("pci0/nvme/nvme0", "nvme0n1", "0");
        fs::write(
            m.0.join("root/proc/mounts"),
            "/dev/nvme0n1 / ext4 rw 0 0\n/dev/sde1 /run/media/user/STICK vfat rw 0 0\n",
        )
        .unwrap();
        m
    }

    fn disk(&self, bus: &str, name: &str, removable: &str) {
        let root = self.0.join("root");
        let real = root.join("sys/devices").join(bus).join(name);
        fs::create_dir_all(real.join("device")).unwrap();
        fs::create_dir_all(real.join(format!("{name}1"))).unwrap();
        fs::write(real.join(format!("{name}1/partition")), "1").unwrap();
        fs::write(real.join("removable"), removable).unwrap();
        fs::write(real.join("size"), "60063744").unwrap();
        fs::write(real.join("device/vendor"), "Stick Co").unwrap();
        fs::write(real.join("device/model"), "Ultra").unwrap();
        symlink(&real, root.join("sys/block").join(name)).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_nfua-devices-rs"))
            .args(args)
            .env_clear()
            .env("PATH", self.0.join("bin"))
            .env("HOME", &self.0)
            .env("XDG_RUNTIME_DIR", self.0.join("rt"))
            .env("NFUA_HARNESS", "1")
            .env("NFUA_REMOVABLE_ROOT", self.0.join("root"))
            .env("NFUA_DEVICES_NOTIFY_LOG", self.0.join("notes"))
            .output()
            .unwrap()
    }

    fn calls(&self) -> bool {
        Path::new(&self.0.join("calls")).exists()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_removable_lists_only_the_usb_stick() {
    let m = Machine::new("list");
    let out = m.run(&["--removable", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["dev"], "/dev/sde");
    assert_eq!(v[0]["title"], "Stick Co Ultra (32 GB)");
    assert_eq!(v[0]["partitions"][0]["mounts"][0], "/run/media/user/STICK");
}

#[test]
fn test_eject_plans_and_refuses_without_running_anything() {
    let m = Machine::new("eject");
    let plan = m.run(&["--eject", "/dev/sde", "--dry-run"]);
    assert!(plan.status.success());
    assert_eq!(
        String::from_utf8_lossy(&plan.stdout),
        "sync\n\
         udisksctl unmount --no-user-interaction -b /dev/sde1\n\
         udisksctl power-off --no-user-interaction -b /dev/sde\n"
    );

    let refused = m.run(&["--eject", "/dev/sde"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("nothing is changed"));

    for dev in ["/dev/sda", "/dev/nvme0n1", "/dev/sda1", "sde"] {
        let no = m.run(&["--eject", dev]);
        assert_eq!(no.status.code(), Some(1), "{dev}");
        assert!(String::from_utf8_lossy(&no.stderr).contains("not a removable USB drive"), "{dev}");
    }
    assert_eq!(m.run(&["--eject"]).status.code(), Some(2));
    assert!(!m.calls(), "no system tool may run");
    assert!(!m.0.join("notes").exists(), "no notification either");
}
