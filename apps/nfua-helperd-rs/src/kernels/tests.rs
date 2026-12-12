use super::*;
use crate::testing::{ok, temp_root, MockRunner, TempRoot};
use std::sync::Mutex;

/// A fake system with kernel packages, their files and a scripted package manager.
struct Fx {
    r: TempRoot,
    rows: Arc<Mutex<Vec<String>>>,
    audit: Arc<Mutex<String>>,
    /// Extra lines the purge simulation prints.
    sim: Arc<Mutex<Vec<String>>>,
    booted: Vec<String>,
}

impl Fx {
    fn new(tag: &str) -> Self {
        let r = temp_root(tag);
        r.write("/proc/1/mountinfo", "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n");
        r.write("/etc/nfua-restore/restore.json", r#"{"enabled": true}"#);
        Fx { r, rows: Arc::default(), audit: Arc::default(), sim: Arc::default(), booted: Vec::new() }
    }

    fn pkg(&mut self, name: &str, version: &str, source: &str, abbrev: &str, kib: u64) -> &mut Self {
        self.rows.lock().unwrap().push(format!("{name}\t{version}\tamd64\t{source}\t{abbrev}\t{kib}"));
        self
    }

    fn files(&mut self, abi: &str, initrd: bool) -> &mut Self {
        self.r.write(&format!("/boot/vmlinuz-{abi}"), &"k".repeat(1000));
        if initrd {
            self.r.write(&format!("/boot/initrd.img-{abi}"), &"i".repeat(4000));
        }
        self.r.write(&format!("/boot/System.map-{abi}"), "m");
        self.r.write(&format!("/boot/config-{abi}"), "c");
        self.r.write(&format!("/usr/lib/modules/{abi}/modules.dep"), "");
        self
    }

    fn booted(&mut self, abi: &str) -> &mut Self {
        self.booted.push(abi.into());
        let rows: Vec<Value> = self.booted.iter().map(|a| json!({"abi": a, "first_seen": 1.0, "last_seen": 2.0})).collect();
        self.r.write(BOOTED, &json!({"kernels": rows}).to_string());
        self
    }

    fn running(&mut self, abi: &str) -> &mut Self {
        self.r.write("/proc/sys/kernel/osrelease", &format!("{abi}\n"));
        self
    }

    /// An NFUA kernel: image + headers (`7.3.8-nfua2`).
    fn nfua(&mut self, abi: &str, abbrev: &str) -> &mut Self {
        let v = format!("{abi}-1");
        self.pkg(&format!("linux-image-{abi}"), &v, "linux-nfua", abbrev, 221_564);
        self.pkg(&format!("linux-headers-{abi}"), &v, "linux-nfua", "ii ", 77_404);
        self.files(abi, true)
    }

    /// A Canonical-signed generic kernel with its usual companions (`7.0.0-48`).
    fn generic(&mut self, n: &str) -> &mut Self {
        let abi = format!("{n}-generic");
        let v = format!("{n}.{}", n.rsplit('-').next().unwrap());
        for (name, src, kib) in [
            (format!("linux-image-{abi}"), "linux-signed", 16_984),
            (format!("linux-modules-{abi}"), "linux", 163_970),
            (format!("linux-headers-{abi}"), "linux", 32_116),
            (format!("linux-headers-{n}"), "linux", 92_900),
            (format!("linux-tools-{abi}"), "linux", 531),
            (format!("linux-tools-{n}"), "linux", 4_742),
            (format!("linux-main-modules-zfs-{abi}"), "linux-main-signed", 2_390),
            (format!("linux-main-modules-v4l2loopback-{abi}"), "linux-main-signed", 51),
        ] {
            self.pkg(&name, &v, src, "ii ", kib);
        }
        self.files(&abi, true)
    }

    fn metas(&mut self) -> &mut Self {
        for m in ["linux-generic", "linux-image-generic", "linux-headers-generic", "linux-image-nfua", "linux-base", "linux-firmware", "linux-libc-dev", "linux-tools-common"] {
            self.pkg(m, "7.0.0-48.48", "linux-meta", "ii ", 13);
        }
        self
    }

    fn runner(&self) -> Arc<MockRunner> {
        let (rows, audit, sim) = (self.rows.clone(), self.audit.clone(), self.sim.clone());
        MockRunner::new(move |t, a| match (t, a.first().copied()) {
            (Tool::DpkgQuery, _) => ok(&(rows.lock().unwrap().join("\n") + "\n")),
            (Tool::Dpkg, Some("--audit")) => ok(&audit.lock().unwrap()),
            (Tool::AptGet, Some("-s")) => {
                let at = a.iter().position(|w| *w == "purge").unwrap();
                let mut out: Vec<String> = a[at + 1..].iter().map(|n| format!("Purg {n} [1]")).collect();
                out.extend(sim.lock().unwrap().iter().cloned());
                ok(&out.join("\n"))
            }
            _ => ok(""),
        })
    }

    fn kernels(&self) -> (Kernels, Arc<MockRunner>) {
        let run = self.runner();
        (Kernels { cfg: self.r.config(), runner: run.clone(), uname: None }, run)
    }

    fn plan(&self) -> KernelPlan {
        self.kernels().0.plan(Policy::default())
    }

    /// The host of the blueprint: nfua2 running, nfua1, 7.0.14-nfua2, generic 48/43/42, rc leftovers.
    fn host(tag: &str) -> Self {
        let mut f = Fx::new(tag);
        f.metas();
        f.nfua("7.3.8-nfua2", "ii ").nfua("7.3.8-nfua1", "ii ").nfua("7.0.14-nfua2", "ii ");
        f.generic("7.0.0-48").generic("7.0.0-43").generic("7.0.0-42");
        for (name, src) in [
            ("linux-image-7.0.0-30-generic", "linux-signed"),
            ("linux-modules-7.0.0-30-generic", "linux"),
            ("linux-main-modules-zfs-7.0.0-30-generic", "linux-main-signed"),
            ("linux-modules-nvidia-595-open-7.0.0-42-generic", "linux-restricted-signatures"),
            ("linux-modules-nvidia-595-open-7.0.0-43-generic", "linux-restricted-signatures"),
            ("linux-modules-nvidia-595-open-7.0.0-48-generic", "linux-restricted-signatures"),
            ("linux-modules-nvidia-615-open-7.0.0-43-generic", "linux-restricted-signatures"),
        ] {
            f.pkg(name, "1", src, "rc ", 100);
        }
        f.pkg("linux-image-unsigned-7.0.0-48-generic", "", "linux-image-unsigned-7.0.0-48-generic", "un ", 0);
        f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.3.8-nfua1").booted("7.0.0-48-generic");
        f
    }
}

fn keep_of(p: &KernelPlan) -> BTreeMap<String, Vec<String>> {
    p.value["kernels"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|k| k["keep"] == true)
        .map(|k| (k["abi"].as_str().unwrap().to_string(), k["why"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string()).collect()))
        .collect()
}

fn no_apt(run: &MockRunner) -> bool {
    !run.lines().iter().any(|l| l.starts_with("AptGet"))
}

#[test]
fn the_host_layout_prunes_exactly_the_expected_packages() {
    let f = Fx::host("k-host");
    let p = f.plan();
    assert!(!p.refused, "{}", p.value);
    let want: BTreeSet<String> = [
        "linux-image-7.0.14-nfua2", "linux-headers-7.0.14-nfua2",
        "linux-image-7.0.0-43-generic", "linux-modules-7.0.0-43-generic", "linux-headers-7.0.0-43-generic",
        "linux-headers-7.0.0-43", "linux-tools-7.0.0-43-generic", "linux-tools-7.0.0-43",
        "linux-main-modules-zfs-7.0.0-43-generic", "linux-main-modules-v4l2loopback-7.0.0-43-generic",
        "linux-image-7.0.0-42-generic", "linux-modules-7.0.0-42-generic", "linux-headers-7.0.0-42-generic",
        "linux-headers-7.0.0-42", "linux-tools-7.0.0-42-generic", "linux-tools-7.0.0-42",
        "linux-main-modules-zfs-7.0.0-42-generic", "linux-main-modules-v4l2loopback-7.0.0-42-generic",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let got: BTreeSet<String> = p.packages.iter().cloned().collect();
    assert_eq!(got, want);
    assert_eq!(p.packages.len(), 18);
    let keep = keep_of(&p);
    assert_eq!(keep.keys().cloned().collect::<Vec<_>>(), ["7.0.0-48-generic", "7.3.8-nfua1", "7.3.8-nfua2"]);
    assert!(keep["7.3.8-nfua2"].contains(&"running".to_string()) && keep["7.3.8-nfua2"].contains(&"newest-nfua".to_string()));
    assert!(keep["7.0.0-48-generic"].contains(&"secure-boot-fallback".to_string()));
    assert_eq!(keep["7.3.8-nfua1"], ["keep-policy"]);
    // The leftovers of removed kernels are listed apart.
    assert_eq!(p.residue.len(), 7);
    assert!(p.residue.contains(&"linux-modules-nvidia-595-open-7.0.0-48-generic".to_string()));
    // Sizes: dpkg Installed-Size and the files in /boot.
    assert!(p.value["bytes"].as_u64().unwrap() > 0 && p.value["boot_bytes"].as_u64().unwrap() > 0);
    assert_eq!(p.value["undo"], "restore-point");
    assert_eq!(p.value["plan_id"].as_str().unwrap().len(), 64);
    // Metapackages and firmware are never part of anything.
    for m in ["linux-generic", "linux-image-generic", "linux-headers-generic", "linux-image-nfua", "linux-firmware", "linux-libc-dev", "linux-tools-common"] {
        assert!(!p.packages.contains(&m.to_string()) && !p.residue.contains(&m.to_string()), "{m}");
    }
}

#[test]
fn inv1_the_running_kernel_is_never_a_candidate() {
    for running in ["7.3.8-nfua2", "7.0.14-nfua2", "7.0.0-48-generic", "7.0.0-42-generic", "7.4.0-test"] {
        let mut f = Fx::host("k-inv1");
        f.running(running);
        let p = f.plan();
        assert!(!p.packages.iter().any(|n| of_abi(n, running)), "{running}: {:?}", p.packages);
        if running != "7.4.0-test" {
            assert!(keep_of(&p).contains_key(running), "{running}");
        }
    }
}

#[test]
fn inv2_the_newest_nfua_kernel_stays_even_when_a_generic_one_runs_or_it_is_half_set_up() {
    let mut f = Fx::host("k-inv2");
    f.running("7.0.0-48-generic");
    let keep = keep_of(&f.plan());
    assert!(keep["7.3.8-nfua2"].contains(&"newest-nfua".to_string()));
    // An update that is still being set up: no initrd yet, half-configured.
    let mut f = Fx::new("k-inv2b");
    f.nfua("7.3.9-nfua1", "iF ").nfua("7.3.8-nfua2", "ii ").nfua("7.3.8-nfua1", "ii ").generic("7.0.0-48");
    let _ = fs::remove_file(f.r.path("/boot/initrd.img-7.3.9-nfua1"));
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.3.8-nfua1").booted("7.0.0-48-generic");
    let p = f.plan();
    let keep = keep_of(&p);
    assert_eq!(keep["7.3.9-nfua1"], ["newest-nfua", "partial-install"]);
    assert!(!p.packages.iter().any(|n| n.contains("7.3.9")));
}

#[test]
fn inv3_an_unsigned_generic_kernel_never_stands_in_for_the_signed_one() {
    let mut f = Fx::new("k-inv3");
    f.nfua("7.3.8-nfua2", "ii ").generic("7.0.0-40");
    f.pkg("linux-image-unsigned-7.0.0-48-generic", "7.0.0-48.48", "linux", "ii ", 16_000).files("7.0.0-48-generic", true);
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.0.0-40-generic");
    let keep = keep_of(&f.plan());
    assert!(keep["7.0.0-40-generic"].contains(&"secure-boot-fallback".to_string()));
    assert_eq!(keep["7.0.0-48-generic"], ["newest-generic"]);
}

#[test]
fn without_any_boot_history_the_previous_nfua_kernel_stays() {
    let mut f = Fx::host("k-nohist");
    let _ = fs::remove_file(f.r.path(BOOTED));
    f.booted.clear();
    let p = f.plan();
    let keep = keep_of(&p);
    assert!(keep.contains_key("7.3.8-nfua1"), "{keep:?}");
    assert_eq!(p.packages.len(), 18);
}

#[test]
fn inv4_a_fallback_that_never_started_is_kept_and_said() {
    let mut f = Fx::new("k-inv4");
    f.nfua("7.3.8-nfua2", "ii ").nfua("7.3.8-nfua1", "ii ");
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2");
    let p = f.plan();
    assert!(!p.refused, "{}", p.value);
    assert!(keep_of(&p).contains_key("7.3.8-nfua1"));
    assert_eq!(p.value["fallback_not_booted"], true);
    assert!(p.packages.is_empty());
}

#[test]
fn inv4_without_any_possible_fallback_nothing_is_pruned() {
    let mut f = Fx::new("k-inv4b");
    f.nfua("7.3.8-nfua2", "ii ").nfua("7.3.8-nfua1", "ii ").nfua("7.0.14-nfua2", "ii ");
    for abi in ["7.3.8-nfua1", "7.0.14-nfua2"] {
        let _ = fs::remove_file(f.r.path(&format!("/boot/initrd.img-{abi}")));
    }
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2");
    let (k, run) = f.kernels();
    let p = k.plan(Policy::default());
    assert!(p.refused);
    assert_eq!(p.value["refuse"]["code"], "no-fallback");
    assert!(p.packages.is_empty() && no_apt(&run));
}

#[test]
fn keep_total_never_goes_below_two() {
    assert_eq!(Policy::from_settings(&json!({"keep_total": 1})).keep_total, 2);
    assert_eq!(Policy::from_settings(&json!({"keep_nfua": 9, "keep_generic": 0})), Policy::default());
    assert_eq!(Policy::from_settings(&json!({"keep_nfua": 3})).keep_nfua, 3);
    // Only two kernels: both stay whatever the policy says.
    let mut f = Fx::new("k-two");
    f.nfua("7.3.8-nfua2", "ii ").generic("7.0.0-48");
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.0.0-48-generic");
    assert!(f.plan().packages.is_empty());
}

#[test]
fn inv5_the_list_is_exact_and_the_simulation_must_agree() {
    // A foreign package in the simulation: the whole plan is refused and named.
    let f = Fx::host("k-inv5");
    f.sim.lock().unwrap().push("Remv desktop-thing [1.0]".into());
    let (k, _) = f.kernels();
    let p = k.plan(Policy::default());
    assert_eq!(p.value["refuse"]["code"], "extra-removals");
    assert!(p.value["refuse"]["text"].as_str().unwrap().contains("desktop-thing"));
    assert!(p.packages.is_empty());
    // A companion of a candidate kernel (the NVIDIA modules): added, then the simulation is clean.
    let mut f = Fx::host("k-inv5b");
    f.pkg("linux-modules-nvidia-595-open-7.0.14-nfua2", "1", "nfua-nvidia", "ii ", 25_000);
    f.sim.lock().unwrap().push("Remv linux-modules-nvidia-595-open-7.0.14-nfua2 [1]".into());
    let p = f.plan();
    assert!(!p.refused, "{}", p.value);
    assert!(p.packages.contains(&"linux-modules-nvidia-595-open-7.0.14-nfua2".to_string()));
    // An install in the simulation: refused.
    let f = Fx::host("k-inv5c");
    f.sim.lock().unwrap().push("Inst linux-image-7.0.0-50-generic (7.0.0-50.50 Ubuntu:26.04/noble [amd64])".into());
    let p = f.plan();
    assert_eq!(p.value["refuse"]["code"], "simulation");
}

#[test]
fn nvidia_companions_follow_their_kernel() {
    let mut f = Fx::host("k-nv");
    f.pkg("linux-modules-nvidia-595-open-7.0.14-nfua2", "1", "nfua-nvidia", "ii ", 25_000);
    f.pkg("linux-modules-nvidia-595-open-7.3.8-nfua1", "1", "nfua-nvidia", "ii ", 25_000);
    let p = f.plan();
    assert!(p.packages.contains(&"linux-modules-nvidia-595-open-7.0.14-nfua2".to_string()), "already in the first list");
    assert!(!p.packages.contains(&"linux-modules-nvidia-595-open-7.3.8-nfua1".to_string()), "the kept kernel keeps its modules");
}

#[test]
fn an_unreadable_or_different_running_kernel_prunes_nothing() {
    let mut f = Fx::host("k-run");
    f.r.write("/proc/sys/kernel/osrelease", "");
    let (k, run) = f.kernels();
    let p = k.plan(Policy::default());
    assert_eq!(p.value["refuse"]["code"], "running-unknown");
    assert!(no_apt(&run));
    f.running("7.3.8-nfua2");
    let (mut k, run) = f.kernels();
    k.uname = Some("7.3.8-nfua1".into());
    assert_eq!(k.plan(Policy::default()).value["refuse"]["code"], "running-unknown");
    assert!(no_apt(&run));
}

#[test]
fn held_and_pinned_kernels_stay() {
    let mut f = Fx::host("k-pin");
    // apt-mark hold on the 42 image.
    f.rows.lock().unwrap().iter_mut().filter(|r| r.starts_with("linux-image-7.0.0-42-generic\t")).for_each(|r| *r = r.replace("\tii \t", "\thi \t"));
    f.r.write("/etc/default/grub", "GRUB_DEFAULT=\"Advanced options for NFUA OS>NFUA OS, with Linux 7.0.0-43-generic\"\n");
    f.r.write(PINS, r#"{"pins": ["7.0.14-nfua2"]}"#);
    let p = f.plan();
    let keep = keep_of(&p);
    assert!(keep["7.0.0-42-generic"].contains(&"held".to_string()));
    assert!(keep["7.0.0-43-generic"].contains(&"grub-default".to_string()));
    assert!(keep["7.0.14-nfua2"].contains(&"user-pin".to_string()));
    assert!(p.packages.is_empty());
    let _ = &mut f;
}

#[test]
fn common_headers_stay_with_a_kept_kernel_of_the_same_number() {
    let mut f = Fx::new("k-shared");
    f.nfua("7.3.8-nfua2", "ii ").generic("7.0.0-48");
    f.pkg("linux-image-7.0.0-48-lowlatency", "7.0.0-48.48", "linux-signed-lowlatency", "ii ", 16_000)
        .pkg("linux-modules-7.0.0-48-lowlatency", "7.0.0-48.48", "linux-lowlatency", "ii ", 160_000)
        .files("7.0.0-48-lowlatency", true);
    f.pkg("linux-image-7.0.0-47-lowlatency", "7.0.0-47.47", "linux-signed-lowlatency", "ii ", 16_000).files("7.0.0-47-lowlatency", true);
    f.pkg("linux-headers-7.0.0-47", "7.0.0-47.47", "linux", "ii ", 90_000);
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.0.0-48-generic");
    let p = f.plan();
    let keep = keep_of(&p);
    assert!(keep["7.0.0-48-lowlatency"].contains(&"newest-family".to_string()));
    assert!(!p.packages.contains(&"linux-headers-7.0.0-48".to_string()));
    assert!(p.packages.contains(&"linux-image-7.0.0-47-lowlatency".to_string()));
    assert!(p.packages.contains(&"linux-headers-7.0.0-47".to_string()), "no kept kernel has number 47");
}

#[test]
fn a_pending_restore_an_interrupted_install_or_a_busy_dpkg_refuse() {
    let f = Fx::host("k-block");
    f.r.write("/var/lib/nfua-restore/pending.json", r#"{"id": "20261209-211400"}"#);
    let (k, run) = f.kernels();
    assert_eq!(k.plan(Policy::default()).value["refuse"]["code"], "restore-pending");
    assert!(no_apt(&run));
    let f = Fx::host("k-audit");
    *f.audit.lock().unwrap() = "The following packages are only half configured:\n linux-image-7.3.9-nfua1\n".into();
    assert_eq!(f.plan().value["refuse"]["code"], "dpkg-audit");
    let f = Fx::host("k-lock");
    f.r.write("/var/lib/dpkg/lock-frontend", "");
    let lock = fs::OpenOptions::new().read(true).write(true).open(f.r.path("/var/lib/dpkg/lock-frontend")).unwrap();
    // SAFETY: an all-zero value is valid for this plain C struct.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    use std::os::fd::AsRawFd;
    // SAFETY: a valid descriptor and lock description for the call.
    assert_eq!(unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_OFD_SETLK, &mut fl) }, 0);
    assert_eq!(f.plan().value["refuse"]["code"], "busy");
}

#[test]
fn version_order_is_dpkg_order() {
    let mut f = Fx::new("k-order");
    f.nfua("7.3.8-nfua10", "ii ").nfua("7.3.8-nfua2", "ii ").nfua("7.3.8-nfua9", "ii ");
    f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.3.8-nfua9");
    let keep = keep_of(&f.plan());
    assert!(keep["7.3.8-nfua10"].contains(&"newest-nfua".to_string()), "{keep:?}");
}

#[test]
fn classification_is_strict_and_hostile_names_never_panic() {
    assert_eq!(classify("linux-image-7.3.8-nfua2", "linux-nfua"), Some(("7.3.8-nfua2".into(), Family::Nfua)));
    assert_eq!(classify("linux-image-7.3.8-nfua2", "evil"), Some(("7.3.8-nfua2".into(), Family::Other("nfua?".into()))));
    assert_eq!(classify("linux-image-7.0.0-48-generic", "linux-signed"), Some(("7.0.0-48-generic".into(), Family::GenericSigned)));
    assert_eq!(classify("linux-image-unsigned-7.0.0-48-generic", "linux"), Some(("7.0.0-48-generic".into(), Family::GenericUnsigned)));
    assert_eq!(classify("linux-image-7.0.0-48-lowlatency", "linux-signed-lowlatency").unwrap().1, Family::Other("lowlatency".into()));
    for meta in ["linux-image-generic", "linux-image-nfua", "linux-image-generic-hwe-26.04", "linux-image-amd64", "linux-headers-7.0.0-48-generic", "linux-image-7.0-48-generic", "linux-image-7.0.0-x-generic"] {
        assert!(classify(meta, "linux-meta").is_none(), "{meta}");
    }
    let mut seed = 1u64;
    let alphabet: Vec<char> = "linux-image-0123456789.nfua-generic:/ É\t..".chars().collect();
    for _ in 0..5000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let len = (seed >> 58) as usize + 12;
        let name: String = (0..len).map(|i| alphabet[((seed >> (i % 50)) as usize + i) % alphabet.len()]).collect();
        let row = format!("{name}\t1\tamd64\tlinux\tii \t1");
        let parsed = parse_dpkg(&row);
        for p in &parsed {
            assert!(!p.name.contains([':', ' ', '/', 'É']), "{:?}", p.name);
            let _ = classify(&p.name, &p.source);
        }
    }
    assert!(of_abi("linux-modules-nvidia-595-open-7.0.0-42-generic", "7.0.0-42-generic"));
    assert!(of_abi("linux-image-unsigned-7.0.0-42-generic", "7.0.0-42-generic"));
    assert!(!of_abi("linux-modules-nvidia-595-open-7.0.0-42-generic", "7.0.0-4-generic"));
    assert!(!of_abi("linux-headers-7.0.0-42", "7.0.0-42-generic"));
    assert!(!of_abi("linux-modules--7.0.0-42-generic", "7.0.0-42-generic"));
}

#[test]
fn snapshots_that_hold_a_kernel_are_counted() {
    let f = Fx::host("k-held");
    f.r.write("/.snapshots/20261201-100000/snapshot/boot/vmlinuz-7.0.0-42-generic", "k");
    f.r.write("/var/lib/nfua-restore/snapshots/20261101-100000/boot/vmlinuz-7.0.0-42-generic", "k");
    f.r.write("/var/lib/nfua-restore/snapshots/20261102-100000/root/boot/vmlinuz-7.0.0-43-generic", "k");
    assert_eq!(held_by_points(&f.r.config(), "7.0.0-42-generic"), 2);
    let p = f.plan();
    let row = p.value["kernels"].as_array().unwrap().iter().find(|k| k["abi"] == "7.0.0-42-generic").unwrap().clone();
    assert_eq!(row["held_by_points"], 2);
    assert_eq!(held_by_points(&temp_root("k-held-none").config(), "7.0.0-42-generic"), 0);
}

#[test]
fn protection_off_means_no_undo() {
    let f = Fx::host("k-undo");
    f.r.write("/etc/nfua-restore/restore.json", r#"{"enabled": false}"#);
    assert_eq!(f.plan().value["undo"], "none");
}

#[test]
fn the_plan_id_follows_the_plan() {
    let f = Fx::host("k-id");
    let a = f.plan();
    assert_eq!(a.value["plan_id"], f.plan().value["plan_id"], "same system, same id");
    // A restore put an older kernel set back: the id changes.
    let mut f2 = Fx::host("k-id2");
    f2.nfua("7.0.13-nfua1", "ii ");
    assert_ne!(a.value["plan_id"], f2.plan().value["plan_id"]);
}

#[test]
fn the_removal_guard_protects_kept_kernels() {
    let f = Fx::host("k-guard");
    let (k, _) = f.kernels();
    assert!(k.guard(&["hello".into()], None).is_ok());
    assert!(k.guard(&["linux-image-7.0.0-42-generic".into()], None).is_ok(), "a candidate may go");
    let e = k.guard(&["linux-image-7.0.0-48-generic".into()], None).unwrap_err();
    assert!(e.message.contains("protected kernel: 7.0.0-48-generic"), "{}", e.message);
    assert!(k.guard(&["linux-modules-7.0.0-48-generic:amd64".into()], None).is_err());
    assert!(k.guard(&["linux-image-7.0.0-48-generic".into()], Some("7.0.0-48-generic")).is_ok(), "typed Full Control override");
    let e = k.guard(&["linux-image-7.3.8-nfua2".into()], Some("7.3.8-nfua2")).unwrap_err();
    assert!(e.message.contains("running kernel"), "never the running one");
}

#[test]
fn boot_space_math() {
    let mut k = Fx::host("k-space");
    let f = k.kernels().0.facts().unwrap();
    assert_eq!(boot_need(&f.kernels, 1), 240 * MIB, "160 MiB floor x 1.5");
    let big = Kernel { boot_bytes: 400 * MIB, ..f.kernels[0].clone() };
    assert_eq!(boot_need(&[big], 2), 1200 * MIB);
    let _ = &mut k;
}

#[test]
fn booted_kernels_are_recorded_and_capped() {
    let r = temp_root("k-booted");
    let cfg = r.config();
    r.write("/proc/sys/kernel/osrelease", "7.3.8-nfua2\n");
    assert_eq!(record_booted(&cfg).unwrap(), "7.3.8-nfua2");
    record_booted(&cfg).unwrap();
    assert_eq!(booted(&cfg).len(), 1);
    let rows: Vec<Value> = (0..40).map(|i| json!({"abi": format!("7.0.{i}-nfua1"), "first_seen": 1.0, "last_seen": f64::from(i)})).collect();
    r.write(BOOTED, &json!({"kernels": rows}).to_string());
    record_booted(&cfg).unwrap();
    let b = booted(&cfg);
    assert_eq!(b.len(), 32);
    assert!(b.contains("7.3.8-nfua2"));
    r.write("/proc/sys/kernel/osrelease", "");
    assert!(record_booted(&cfg).is_err());
}

/// The real plan of this computer, read-only (dpkg-query, dpkg --audit, apt-get -s). Never removes
/// anything; run by hand with `--ignored --nocapture`.
#[test]
#[ignore = "reads the real system (read-only); run by hand"]
fn host_plan_read_only() {
    let k = Kernels::new(&Config::default(), Arc::new(crate::runner::SystemRunner));
    let p = k.plan(Policy::default());
    println!("{}", serde_json::to_string_pretty(&p.value).unwrap());
    println!("packages={} residue={}", p.packages.len(), p.residue.len());
}

/// A newer signed generic kernel that is only `rc` leftovers, or installed without its boot files,
/// never fills the signed-fallback quota: the last usable signed kernel stays.
#[test]
fn an_rc_or_broken_newer_signed_kernel_never_unlocks_the_last_usable_one() {
    for broken in ["rc", "no-files"] {
        let mut f = Fx::new(&format!("k-sb-{broken}"));
        f.nfua("7.3.8-nfua2", "ii ").nfua("7.3.8-nfua1", "ii ").generic("7.0.0-40");
        match broken {
            "rc" => {
                f.pkg("linux-image-7.0.0-48-generic", "7.0.0-48.48", "linux-signed", "rc ", 100);
                f.pkg("linux-modules-7.0.0-48-generic", "7.0.0-48.48", "linux", "rc ", 100);
            }
            _ => {
                f.pkg("linux-image-7.0.0-48-generic", "7.0.0-48.48", "linux-signed", "ii ", 16_984);
                f.pkg("linux-modules-7.0.0-48-generic", "7.0.0-48.48", "linux", "ii ", 163_970);
            }
        }
        f.running("7.3.8-nfua2").booted("7.3.8-nfua2").booted("7.3.8-nfua1").booted("7.0.0-40-generic");
        let p = f.plan();
        assert!(!p.refused, "{broken}: {}", p.value);
        let keep = keep_of(&p);
        assert!(keep["7.0.0-40-generic"].contains(&"secure-boot-fallback".to_string()), "{broken}: {keep:?}");
        assert!(!p.packages.iter().any(|n| n.contains("7.0.0-40")), "{broken}: {:?}", p.packages);
        // The final check holds on its own too: a list with the last usable one is refused.
        let facts = f.kernels().0.facts().unwrap();
        let list: BTreeSet<String> = ["linux-image-7.0.0-40-generic".to_string()].into();
        assert!(final_check(&facts, &BTreeMap::new(), &list).unwrap_err().contains("generic-signed"), "{broken}");
    }
}

/// The package manager hook's check (under apt's lock): what dpkg is really about to remove.
#[test]
fn the_dpkg_invariant_check_blocks_a_bad_purge() {
    let mut f = Fx::host("k-inv-hook");
    f.running("7.3.8-nfua2");
    let facts = f.kernels().0.facts().unwrap();
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    // The pruner's own list passes.
    assert!(invariant_check(&facts, &set(&["linux-image-7.0.0-42-generic", "linux-image-7.0.14-nfua2"]), None).is_ok());
    // The running kernel: never, not even with an override.
    let e = invariant_check(&facts, &set(&["linux-modules-7.3.8-nfua2"]), Some("7.3.8-nfua2")).unwrap_err();
    assert!(e.contains("running kernel"), "{e}");
    // All usable signed generic kernels at once.
    let all_signed = set(&["linux-image-7.0.0-48-generic", "linux-image-7.0.0-43-generic", "linux-modules-7.0.0-42-generic"]);
    assert!(invariant_check(&facts, &all_signed, None).unwrap_err().contains("last usable generic-signed"));
    // A typed Full Control override for one of them lets that one go.
    assert!(invariant_check(&facts, &all_signed, Some("7.0.0-48-generic")).is_ok());
    // All NFUA kernels except the running one are fine; the running one is caught first.
    let mut g = Fx::host("k-inv-hook2");
    g.running("7.0.0-48-generic");
    let facts = g.kernels().0.facts().unwrap();
    let all_nfua = set(&["linux-image-7.3.8-nfua2", "linux-image-7.3.8-nfua1", "linux-image-7.0.14-nfua2"]);
    assert!(invariant_check(&facts, &all_nfua, None).unwrap_err().contains("last usable nfua"));
}
