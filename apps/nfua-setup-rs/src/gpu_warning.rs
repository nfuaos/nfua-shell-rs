//! The live session's graphics warning (`nfua-setup --check-nvidia-warning`): on the NVIDIA live
//! ISO, an NVIDIA display device that is not bound to the `nvidia` driver (Secure Boot blocking
//! the module, or a GPU the open kernel module does not support) gets a notice before installing.
//!
//! Pure decision logic over a sysfs tree, the live folder and the kernel command line, so the
//! tests point it at fake trees. The window itself is [`crate::ui::warning`].

use std::path::{Path, PathBuf};

/// PCI vendor id of NVIDIA.
pub const NVIDIA_VENDOR: &str = "0x10de";
/// PCI display classes that count: VGA compatible (0x0300) and 3D controller (0x0302).
pub const DISPLAY_CLASSES: [&str; 2] = ["0x0300", "0x0302"];
/// The kernel command line word that picks the open-source graphics drivers.
pub const FREEGPU_WORD: &str = "nfua.freegpu";
/// Written by the ISO build (hook 77-nvidia-lists), non-empty only on the NVIDIA ISO.
pub const NVIDIA_LIST: &str = "remove-nvidia.list";

/// Where the check looks; [`Sources::from_env`] honours the same overrides the install steps
/// use (`NFUA_INSTALL_SYS`, `NFUA_INSTALL_LIVE`, `NFUA_INSTALL_CMDLINE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sources {
    pub sys: PathBuf,
    pub live: PathBuf,
    pub cmdline: PathBuf,
}

impl Default for Sources {
    fn default() -> Self {
        Sources { sys: "/sys".into(), live: "/usr/share/nfua-live".into(), cmdline: "/proc/cmdline".into() }
    }
}

impl Sources {
    pub fn from_env() -> Self {
        let d = Sources::default();
        let var = |k: &str, dflt: PathBuf| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(dflt);
        Sources { sys: var("NFUA_INSTALL_SYS", d.sys), live: var("NFUA_INSTALL_LIVE", d.live), cmdline: var("NFUA_INSTALL_CMDLINE", d.cmdline) }
    }
}

/// An NVIDIA display device and the driver bound to it (`None` = no driver).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvidiaDevice {
    pub addr: String,
    pub driver: Option<String>,
}

/// The notice: a title and a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub title: String,
    pub body: String,
    pub devices: Vec<NvidiaDevice>,
}

/// Parse the NVIDIA removal package list (`remove-nvidia.list`) below `live`, returning `Some(pkgs)`
/// only when it exists and contains at least one valid package name (rejecting empty, whitespace-only,
/// and comment-only files). Shared by both the live warning and the installer's GPU driver step.
pub fn nvidia_removal_packages(live: &Path) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(live.join(NVIDIA_LIST)).ok()?;
    let pkgs = crate::postinstall::parse_package_list(&text);
    (!pkgs.is_empty()).then_some(pkgs)
}

/// True only on the NVIDIA live ISO (`remove-nvidia.list` contains at least one package name).
pub fn is_nvidia_iso(live: &Path) -> bool {
    nvidia_removal_packages(live).is_some()
}

/// True when `nfua.freegpu` is a word of the kernel command line text.
pub fn cmdline_has_freegpu(cmdline: &str) -> bool {
    cmdline.split_whitespace().any(|w| w == FREEGPU_WORD)
}

/// True when the user chose the open-source graphics drivers at boot.
pub fn is_freegpu(cmdline: &Path) -> bool {
    std::fs::read(cmdline).is_ok_and(|b| cmdline_has_freegpu(&String::from_utf8_lossy(&b)))
}

/// Does a PCI device with this vendor / class count as an NVIDIA display device?
pub fn is_nvidia_display(vendor: &str, class: &str) -> bool {
    let (v, c) = (vendor.trim().to_ascii_lowercase(), class.trim().to_ascii_lowercase());
    v == NVIDIA_VENDOR && DISPLAY_CLASSES.iter().any(|p| c.starts_with(p))
}

/// NVIDIA display devices under `sys/bus/pci/devices`, sorted by address, with their driver.
pub fn nvidia_devices(sys: &Path) -> Vec<NvidiaDevice> {
    let dir = sys.join("bus/pci/devices");
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut out = Vec::new();
    for addr in names {
        let d = dir.join(&addr);
        let (Ok(vendor), Ok(class)) = (std::fs::read_to_string(d.join("vendor")), std::fs::read_to_string(d.join("class"))) else {
            continue;
        };
        if !is_nvidia_display(&vendor, &class) {
            continue;
        }
        let driver = std::fs::read_link(d.join("driver")).ok().and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()));
        out.push(NvidiaDevice { addr, driver });
    }
    out
}

/// The devices that need the notice: none unless this is the NVIDIA ISO without `nfua.freegpu`;
/// then every NVIDIA display device whose driver is not `nvidia`.
pub fn unbound_nvidia(src: &Sources) -> Vec<NvidiaDevice> {
    if !is_nvidia_iso(&src.live) || is_freegpu(&src.cmdline) {
        return Vec::new();
    }
    nvidia_devices(&src.sys).into_iter().filter(|d| d.driver.as_deref() != Some("nvidia")).collect()
}

pub const TITLE: &str = "NVIDIA graphics driver is not active in this live session";

/// The notice for `devs` (`None` when the list is empty).
pub fn warning_for(devs: Vec<NvidiaDevice>) -> Option<Warning> {
    if devs.is_empty() {
        return None;
    }
    let listed = devs.iter().map(|d| format!("{} ({})", d.addr, d.driver.as_deref().unwrap_or("no driver"))).collect::<Vec<_>>().join(", ");
    let body = format!(
        "Detected NVIDIA graphics device(s) not bound to the nvidia driver: {listed}.\n\n\
         - UEFI Secure Boot: if Secure Boot is blocking the kernel module, enroll the MOK key \
         when prompted or disable Secure Boot in firmware settings.\n\
         - GTX 10-series (Pascal) and older GPUs: the open kernel module driver (595-open) \
         supports Turing (GTX 1650 / RTX 20-series) and newer only; open Device Manager after \
         installing to switch to a compatible closed-module driver branch."
    );
    Some(Warning { title: TITLE.into(), body, devices: devs })
}

/// The whole check: the notice to show, if any.
pub fn check(src: &Sources) -> Option<Warning> {
    warning_for(unbound_nvidia(src))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs;

    struct Fake {
        _t: TempDir,
        src: Sources,
        dev: PathBuf,
    }

    /// A fake tree: one NVIDIA VGA device without driver, an NVIDIA or standard live folder.
    fn fake(nvidia_iso: bool, cmdline: &str) -> Fake {
        let t = TempDir::new("gpuwarn");
        let sys = t.path().join("sys");
        let dev = sys.join("bus/pci/devices/0000:01:00.0");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("vendor"), "0x10de\n").unwrap();
        fs::write(dev.join("class"), "0x030000\n").unwrap();
        fs::write(dev.join("device"), "0x1b80\n").unwrap();
        // the NVIDIA HDMI audio function and an Intel iGPU never count
        let audio = sys.join("bus/pci/devices/0000:01:00.1");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("vendor"), "0x10de\n").unwrap();
        fs::write(audio.join("class"), "0x040300\n").unwrap();
        let igpu = sys.join("bus/pci/devices/0000:00:02.0");
        fs::create_dir_all(&igpu).unwrap();
        fs::write(igpu.join("vendor"), "0x8086\n").unwrap();
        fs::write(igpu.join("class"), "0x030000\n").unwrap();
        let live = t.path().join("live");
        fs::create_dir_all(&live).unwrap();
        if nvidia_iso {
            fs::write(live.join(NVIDIA_LIST), "nvidia-driver-595-open\n").unwrap();
        } else {
            fs::write(live.join(NVIDIA_LIST), "").unwrap();
        }
        let cmd = t.path().join("cmdline");
        fs::write(&cmd, cmdline).unwrap();
        Fake { src: Sources { sys, live, cmdline: cmd }, dev, _t: t }
    }

    const NORMAL: &str = "BOOT_IMAGE=/casper/vmlinuz boot=casper quiet splash ---\n";
    const FREE: &str = "BOOT_IMAGE=/casper/vmlinuz boot=casper nfua.freegpu quiet splash ---\n";

    #[test]
    fn standard_iso_never_warns() {
        let f = fake(false, NORMAL);
        assert!(unbound_nvidia(&f.src).is_empty());
        assert_eq!(check(&f.src), None);
        // whitespace-only or comment-only list must NOT count as NVIDIA ISO
        fs::write(f.src.live.join(NVIDIA_LIST), "   \n# comment only\n\t\n").unwrap();
        assert!(!is_nvidia_iso(&f.src.live));
        assert_eq!(check(&f.src), None);
        // no list at all: the same
        fs::remove_file(f.src.live.join(NVIDIA_LIST)).unwrap();
        assert_eq!(check(&f.src), None);
    }

    #[test]
    fn freegpu_never_warns() {
        let f = fake(true, FREE);
        assert_eq!(check(&f.src), None);
        assert!(cmdline_has_freegpu("a nfua.freegpu b"));
        assert!(!cmdline_has_freegpu("a nfua.freegpu=0 b"));
        assert!(!cmdline_has_freegpu("xnfua.freegpu"));
    }

    #[test]
    fn unbound_gpu_on_nvidia_iso_warns() {
        let f = fake(true, NORMAL);
        assert_eq!(unbound_nvidia(&f.src), vec![NvidiaDevice { addr: "0000:01:00.0".into(), driver: None }]);
        let w = check(&f.src).expect("warning");
        assert_eq!(w.title, TITLE);
        assert!(w.title.contains("NVIDIA"));
        assert!(w.body.contains("0000:01:00.0 (no driver)"));
        for k in ["Secure Boot", "MOK", "GTX 10-series", "595-open", "Device Manager"] {
            assert!(w.body.contains(k), "{k}");
        }
    }

    #[test]
    fn nouveau_bound_warns_and_nvidia_bound_does_not() {
        let f = fake(true, NORMAL);
        let drivers = f.src.sys.join("bus/pci/drivers");
        fs::create_dir_all(drivers.join("nouveau")).unwrap();
        fs::create_dir_all(drivers.join("nvidia")).unwrap();
        std::os::unix::fs::symlink(drivers.join("nouveau"), f.dev.join("driver")).unwrap();
        let w = check(&f.src).expect("warning");
        assert!(w.body.contains("0000:01:00.0 (nouveau)"), "{}", w.body);
        fs::remove_file(f.dev.join("driver")).unwrap();
        std::os::unix::fs::symlink("/sys/bus/pci/drivers/nvidia", f.dev.join("driver")).unwrap();
        assert_eq!(check(&f.src), None);
    }

    #[test]
    fn classes_and_vendors() {
        assert!(is_nvidia_display("0x10de\n", "0x030000\n"));
        assert!(is_nvidia_display("0x10DE", "0x030200"));
        assert!(!is_nvidia_display("0x10de", "0x040300"));
        assert!(!is_nvidia_display("0x1002", "0x030000"));
        assert!(nvidia_devices(Path::new("/nonexistent-nfua")).is_empty());
    }

    #[test]
    fn several_devices_are_listed_in_order() {
        let w = warning_for(vec![
            NvidiaDevice { addr: "0000:01:00.0".into(), driver: None },
            NvidiaDevice { addr: "0000:02:00.0".into(), driver: Some("nouveau".into()) },
        ])
        .unwrap();
        assert!(w.body.contains("0000:01:00.0 (no driver), 0000:02:00.0 (nouveau)."));
        assert_eq!(warning_for(Vec::new()), None);
    }
}
