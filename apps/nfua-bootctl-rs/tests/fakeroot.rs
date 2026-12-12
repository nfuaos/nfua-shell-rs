//! End-to-end runs of the `nfua-bootctl` binary against fake roots (temp directories with a
//! synthetic ESP, kernels, EFI stub and efivarfs). Nothing outside the temp directories is
//! touched; every run exports the agent-session marker so the real-root gate is always armed.

use nfua_bootctl::counter::Flavor;
use nfua_bootctl::{efivar, grub, pe, uki};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_nfua-bootctl");
const MIB: u64 = 1024 * 1024;
const REPO_DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fastboot");

struct Root {
    dir: PathBuf,
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Root {
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.join(rel.trim_start_matches('/'))
    }

    fn put(&self, rel: &str, data: &[u8]) {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    fn read(&self, rel: &str) -> Vec<u8> {
        fs::read(self.p(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn text(&self, rel: &str) -> String {
        String::from_utf8(self.read(rel)).unwrap()
    }

    fn exists(&self, rel: &str) -> bool {
        self.p(rel).exists()
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(BIN);
        c.arg("--root").arg(&self.dir).args(args).env("NFUA_AGENT_READONLY", "1");
        c.output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "nfua-bootctl {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn files(&self, rel: &str) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.p(rel))
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        v.sort();
        v
    }
}

fn wr16(d: &mut [u8], o: usize, v: u16) {
    d[o..o + 2].copy_from_slice(&v.to_le_bytes());
}

fn wr32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// Synthetic systemd-stub-like PE32+ EFI application (`.text .data .sbat .reloc`).
fn fake_stub() -> Vec<u8> {
    let headers = 0x1000usize;
    let mut d = vec![0u8; headers];
    d[..2].copy_from_slice(b"MZ");
    wr32(&mut d, 0x3c, 0x80);
    d[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    wr16(&mut d, coff, 0x8664);
    wr16(&mut d, coff + 2, 4);
    wr16(&mut d, coff + 16, 240);
    let opt = coff + 20;
    wr16(&mut d, opt, 0x20b);
    wr32(&mut d, opt + 8, 0x600);
    wr32(&mut d, opt + 32, 0x1000);
    wr32(&mut d, opt + 36, 0x200);
    wr32(&mut d, opt + 56, 0x5000);
    wr32(&mut d, opt + 60, headers as u32);
    wr16(&mut d, opt + 68, 10);
    wr32(&mut d, opt + 108, 16);
    let sect = opt + 240;
    let mut raw = headers;
    for (i, (n, va)) in [(&b".text"[..], 0x1000u32), (b".data", 0x2000), (b".sbat", 0x3000), (b".reloc", 0x4000)].iter().enumerate() {
        let o = sect + i * 40;
        d[o..o + n.len()].copy_from_slice(n);
        wr32(&mut d, o + 8, 0x100);
        wr32(&mut d, o + 12, *va);
        wr32(&mut d, o + 16, 0x200);
        wr32(&mut d, o + 20, raw as u32);
        wr32(&mut d, o + 36, 0x4000_0040);
        raw += 0x200;
    }
    d.resize(raw, 0xEE);
    d
}

/// An x86-64 PE32+ EFI application (the stub layout) followed by `tag` bytes.
/// systemd-boot stand-in: a PE image (the stub layout) with a marker in its overlay.
fn fake_sdboot() -> Vec<u8> {
    let mut v = fake_stub();
    v.extend_from_slice(b"systemd-boot");
    v
}

fn fake_kernel(tag: u8) -> Vec<u8> {
    let mut k = fake_stub();
    k.extend(std::iter::repeat_n(tag, 9000));
    k
}

/// A Canonical-style signed kernel: [`fake_kernel`] with a certificate table (Authenticode
/// overlay) in its security directory.
fn fake_signed_kernel(tag: u8) -> Vec<u8> {
    let mut k = fake_kernel(tag);
    let off = k.len() as u32;
    k.extend([0x30u8; 0x48]);
    wr32(&mut k, 0x84 + 20 + 112 + 4 * 8, off);
    wr32(&mut k, 0x84 + 20 + 112 + 4 * 8 + 4, 0x48);
    k
}

/// A start-up image: `newc` cpio magic, then `fill`.
fn fake_initrd(fill: u8, len: usize) -> Vec<u8> {
    let mut v = b"070701".to_vec();
    v.resize(len, fill);
    v
}

fn new_root(name: &str) -> Root {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("nfua-bootctl-e2e-{name}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let r = Root { dir: fs::canonicalize(&dir).unwrap() };
    let stub = std::env::var("NFUA_TEST_STUB").ok().and_then(|p| fs::read(p).ok()).unwrap_or_else(fake_stub);
    r.put("/usr/lib/systemd/boot/efi/linuxx64.efi.stub", &stub);
    r.put("/usr/lib/systemd/boot/efi/systemd-bootx64.efi", &fake_sdboot());
    r.put("/usr/lib/shim/shimx64.efi.signed.latest", b"MZ-shim-latest");
    r.put("/usr/lib/grub/x86_64-efi-signed/grubx64.efi.signed", b"MZ-grub-signed");
    r.put("/usr/lib/os-release", b"NAME=\"NFUA OS\"\nID=ubuntu\nPRETTY_NAME=\"NFUA OS Beta\"\nVERSION_ID=\"26.04\"\n");
    std::os::unix::fs::symlink("../usr/lib/os-release", r.p("/etc/os-release")).ok();
    r.put("/etc/initramfs-tools/initramfs.conf", b"MODULES=most\nCOMPRESS=zstd\n");
    r.put("/etc/default/grub", b"GRUB_DEFAULT=0\nGRUB_TIMEOUT=5\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n");
    r.put("/etc/default/amd64-microcode", b"# amd\n#AMD64UCODE_INITRAMFS=auto\n");
    r.put("/etc/default/intel-microcode", b"# intel\n#IUCODE_TOOL_INITRAMFS=auto\n#IUCODE_TOOL_SCANCPUS=yes\n");
    for (k, tag) in [("7.3.8-nfua2", 1u8), ("7.3.9-nfua1", 2), ("7.0.0-48-generic", 3)] {
        let kernel = if k.ends_with("-generic") { fake_signed_kernel(tag) } else { fake_kernel(tag) };
        r.put(&format!("/boot/vmlinuz-{k}"), &kernel);
        r.put(&format!("/boot/initrd.img-{k}"), &fake_initrd(tag + 100, 4000));
    }
    fs::create_dir_all(r.p("/boot/efi/EFI/ubuntu")).unwrap();
    r.put("/boot/efi/EFI/ubuntu/grub.cfg", b"search.fs_uuid 0f0e root\nconfigfile ($root)/@/boot/grub/grub.cfg\n");
    r.put("/boot/efi/EFI/ubuntu/shimx64.efi", b"MZ-shim-old");
    fs::create_dir_all(r.p("/sys/firmware/efi/efivars")).unwrap();
    r.put("/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c", &[6, 0, 0, 0, 0]);
    r.put("/sys/class/graphics/fb0/modes", b"U:3840x2160p-0\n");
    r.put("/proc/cmdline", b"BOOT_IMAGE=x root=UUID=0f0e ro quiet nfua.boot=lean\n");
    r.put("/proc/sys/kernel/osrelease", b"7.3.9-nfua1\n");
    r
}

fn install_sdboot(r: &Root) {
    r.ok(&[
        "install",
        "--firmware",
        "uefi",
        "--esp-free",
        &(480 * MIB).to_string(),
        "--root-uuid",
        "0f0e1d2c-aaaa-bbbb-cccc-000011112222",
        "--esp-uuid",
        "1A2B-3C4D",
    ]);
}

fn grub_ok(text: &str) {
    if let Some(r) = grub::script_check(text) {
        r.unwrap_or_else(|e| panic!("grub-script-check:\n{text}\n{e}"));
    }
}

#[test]
fn sdboot_install_kernels_ukis_router_and_fallback_record() {
    let r = new_root("sdboot");
    install_sdboot(&r);
    let toml = r.text("/etc/nfua/boot.toml");
    assert!(toml.contains("mode = \"sdboot\""));
    assert!(toml.contains("splash_mode = \"3840x2160\""), "GOP mode detected from fb0: {toml}");
    assert!(toml.contains("esp_uuid = \"1A2B-3C4D\""));
    // lean start-up image files with the right modes
    assert!(r.text("/etc/initramfs-tools/conf.d/90-nfua-lean.conf").contains("MODULES=dep"));
    use std::os::unix::fs::PermissionsExt;
    for f in ["/etc/initramfs-tools/hooks/zz-nfua-lean", "/etc/initramfs-tools/scripts/panic/nfua-fallback", "/etc/initramfs-tools/scripts/init-top/nfua-splash"] {
        assert_eq!(fs::metadata(r.p(f)).unwrap().permissions().mode() & 0o777, 0o755, "{f}");
    }
    assert!(r.text("/etc/default/amd64-microcode").contains("\nAMD64UCODE_INITRAMFS=auto\n"));
    assert!(r.text("/etc/default/intel-microcode").contains("\nIUCODE_TOOL_SCANCPUS=yes\n"));
    let cmdline = r.text("/etc/kernel/cmdline");
    assert!(cmdline.starts_with("root=UUID=0f0e1d2c-aaaa-bbbb-cccc-000011112222 rootflags=subvol=@ ro quiet loglevel=3"), "{cmdline}");
    assert!(!cmdline.contains("splash"), "no Plymouth splash without encryption");
    assert!(!cmdline.contains("panic="), "panic= would block /scripts/panic");
    let gcfg = r.text("/etc/default/grub.d/50-nfua.cfg");
    assert!(gcfg.contains("kexec_load_disabled=1") && !gcfg.contains("root=UUID"));
    // kernel policy: no lockdown (it refuses locally signed DKMS modules such as NVIDIA) and no
    // forced IOMMU translation, in every boot mode
    for w in [cmdline.as_str(), gcfg.as_str()] {
        assert!(!w.contains("lockdown="), "{w}");
        assert!(!w.contains("iommu"), "{w}");
    }
    assert_eq!(r.read("/boot/efi/EFI/systemd/systemd-bootx64.efi"), fake_sdboot());
    let loader = r.text("/boot/efi/loader/loader.conf");
    assert!(loader.contains("timeout 0\n") && loader.contains("default nfua-*\n") && loader.contains("console-mode keep\n"));
    // the signed loaders were refreshed, the grub-install config kept aside
    assert_eq!(r.read("/boot/efi/EFI/ubuntu/shimx64.efi"), b"MZ-shim-latest");
    assert_eq!(r.read("/boot/efi/EFI/ubuntu/grubx64.efi"), b"MZ-grub-signed");
    // nothing to start from the ESP yet: grub-install's config stays in place, untouched
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").starts_with("search.fs_uuid"));
    assert!(!r.exists("/boot/efi/EFI/ubuntu/grub.cfg.orig"));
    assert!(r.exists("/etc/grub.d/01_nfua_sb_router"), "the GRUB menu (the router's fallback) gets the Secure Boot switch too");
    assert!(!r.exists("/etc/grub.d/11_nfua_full"));
    // the panic fallback record is staged before any start-up image is built (the lean hook
    // copies it into the image), as a stable pattern that never names a pruned file
    assert_eq!(r.read("/var/lib/nfua-boot/oneshot-full.var"), efivar::encode_string(7, "nfua-*-full.efi"));

    // the full-driver start-up image exists for the newest kernel (mkinitramfs is not run on a
    // fake root)
    r.put("/var/lib/nfua-boot/initrd-full-7.3.9-nfua1", &fake_initrd(0xF0, 12_000));
    let out = r.ok(&["kernel-added", "--all"]);
    assert!(out.contains("not run on a fake root: mkinitramfs"), "{out}");
    assert!(r.exists("/var/lib/nfua-boot/initramfs-full/conf.d/90-nfua-lean.conf"));
    assert!(r.text("/var/lib/nfua-boot/initramfs-full/conf.d/90-nfua-lean.conf").contains("MODULES=most"));
    assert!(r.text("/var/lib/nfua-boot/initramfs-full/initramfs.conf").contains("MODULES=most"));
    let ukis = r.files("/boot/efi/EFI/Linux");
    assert_eq!(ukis, ["nfua-7.3.8-nfua2+3-0.efi", "nfua-7.3.9-nfua1+3-0.efi", "nfua-7.3.9-nfua1-full.efi"]);

    // UKI structure, byte for byte
    let img = r.read("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi");
    let info = pe::verify(&img).unwrap();
    let names: Vec<&str> = info.sections.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(&names[names.len() - 6..], [".osrel", ".cmdline", ".uname", ".splash", ".linux", ".initrd"]);
    assert_ne!(info.checksum, 0);
    let sec = |n: &str| info.section(n).unwrap().data(&img).to_vec();
    assert_eq!(sec(".linux"), fake_kernel(2));
    assert_eq!(sec(".initrd"), fake_initrd(102, 4000));
    assert_eq!(sec(".uname"), b"7.3.9-nfua1");
    let cl = String::from_utf8(sec(".cmdline")).unwrap();
    assert!(cl.starts_with("root=UUID=0f0e1d2c") && cl.ends_with(" nfua.boot=lean"), "{cl}");
    assert_eq!(sec(".splash"), nfua_bootlogo::render_bmp(&nfua_bootlogo::Logo::for_screen(3840, 2160)));
    let os = String::from_utf8(sec(".osrel")).unwrap();
    assert!(os.contains("IMAGE_ID=nfua\n") && os.contains("IMAGE_VERSION=7.3.9-nfua1\n"));
    let full = r.read("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1-full.efi");
    let fi = pe::verify(&full).unwrap();
    assert_eq!(fi.section(".initrd").unwrap().data(&full), fake_initrd(0xF0, 12_000));
    assert!(String::from_utf8_lossy(fi.section(".cmdline").unwrap().data(&full)).ends_with("nfua.boot=full"));
    assert!(String::from_utf8_lossy(fi.section(".osrel").unwrap().data(&full)).contains("IMAGE_ID=nfua-x-full"));

    // objdump (host binutils) reads the same layout
    if let Ok(o) = Command::new("objdump").arg("-h").arg(r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi")).output() {
        if o.status.success() {
            let t = String::from_utf8_lossy(&o.stdout);
            let order: Vec<usize> = [".osrel", ".cmdline", ".uname", ".splash", ".linux", ".initrd"].iter().map(|n| t.find(&format!(" {n} ")).unwrap_or_else(|| panic!("objdump misses {n}:\n{t}"))).collect();
            assert!(order.windows(2).all(|w| w[0] < w[1]), "objdump order:\n{t}");
        }
    }

    // Canonical kernel: byte-exact copy + Type #1 entry + Secure Boot route
    assert_eq!(r.read("/boot/efi/nfua/7.0.0-48-generic/linux"), fake_signed_kernel(3));
    assert_eq!(r.read("/boot/efi/nfua/7.0.0-48-generic/initrd"), fake_initrd(103, 4000));
    let ent = r.text("/boot/efi/loader/entries/nfua-generic-7.0.0-48-generic.conf");
    assert!(ent.contains("linux      /nfua/7.0.0-48-generic/linux\n") && ent.contains("sort-key   nfua-z-generic\n"));
    assert!(!ent.contains("nfua.boot="));
    let router = r.text("/boot/efi/EFI/ubuntu/grub.cfg");
    grub_ok(&router);
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg.orig").contains("configfile"), "grub-install's config kept aside");
    assert!(router.contains("configfile \"($esp)/EFI/ubuntu/grub.cfg.orig\""), "and reachable from the router");
    assert!(router.contains("search --no-floppy --fs-uuid --set=esp 1A2B-3C4D"));
    // menu: 0 sdboot, 1 generic, 2 orig, 3 fw
    assert!(router.contains("if [ \"$nfua_sb\" = \"y\" ]; then\n\tset default=1\n\tset fallback=\"2 3\"\nelse\n\tset default=0\n\tset fallback=\"1 2 3\"\nfi\n"), "{router}");
    assert!(router.contains("linux \"($esp)/nfua/7.0.0-48-generic/linux\" root=UUID=0f0e1d2c"));
    assert!(router.contains("if [ -f \"($esp)/EFI/systemd/systemd-bootx64.efi\" ]; then"));
    assert!(!router.contains("nfua-7.3"), "the router never boots the custom kernel directly");
    // `sb-router --check` prints exactly the file
    let printed = r.ok(&["sb-router", "--check"]);
    assert_eq!(printed.trim_end(), router.trim_end());

    // one-shot fallback record = efivarfs bytes of the stable full-image pattern
    assert_eq!(r.read("/var/lib/nfua-boot/oneshot-full.var"), efivar::encode_string(7, "nfua-*-full.efi"));

    // status
    let st: serde_json::Value = serde_json::from_str(&r.ok(&["status", "--json"])).unwrap();
    assert_eq!(st["mode"], "sdboot");
    assert_eq!(st["secure_boot"], false);
    assert_eq!(st["router_present"], true);
    assert_eq!(st["ukis"].as_array().unwrap().len(), 3);
    assert_eq!(st["started_as"], "lean");
    assert_eq!(uki::osrel_for("", "x", Flavor::Full).lines().count(), 3);
}

#[test]
fn boot_counting_bless_snapshots_and_gc() {
    let r = new_root("bless");
    install_sdboot(&r);
    r.ok(&["kernel-added", "--all"]);
    // the loader tried the new image once: +3-0 became +2-1
    fs::rename(r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi"), r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+2-1.efi")).unwrap();
    r.put(
        "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f",
        &efivar::encode_string(6, "\\EFI\\Linux\\nfua-7.3.9-nfua1+2-1.efi"),
    );
    let out = r.ok(&["bless"]);
    assert!(out.contains("marked good: nfua-7.3.9-nfua1.efi"), "{out}");
    assert!(r.exists("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1.efi"));
    assert!(!r.exists("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+2-1.efi"));
    // a traversal in the variable is refused
    r.put(
        "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f",
        &efivar::encode_string(6, "\\EFI\\..\\..\\etc\\x+1-0.efi"),
    );
    assert!(!r.run(&["bless"]).status.success());

    // a fresh start-up image resets the counter (it is untested again)
    r.ok(&["initrd-updated", "7.3.9-nfua1", "/boot/initrd.img-7.3.9-nfua1"]);
    assert!(r.exists("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi"));
    assert!(!r.exists("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1.efi"));

    // snapshots: refused without the kernel's modules in the snapshot
    let o = r.run(&["snapshot-entry", "add", "--id", "20261209T140200", "--kver", "7.3.9-nfua1", "--sb-kver", "7.0.0-48-generic", "--subvol", "@restore/20261209T140200", "--title", "Before apt upgrade"]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
    fs::create_dir_all(r.p("/var/lib/nfua-restore/snapshots/20261209T140200/usr/lib/modules/7.3.9-nfua1")).unwrap();
    fs::create_dir_all(r.p("/var/lib/nfua-restore/snapshots/20261209T140200/usr/lib/modules/7.0.0-48-generic")).unwrap();
    r.ok(&["snapshot-entry", "add", "--id", "20261209T140200", "--kver", "7.3.9-nfua1", "--sb-kver", "7.0.0-48-generic", "--subvol", "@restore/20261209T140200", "--title", "Before apt upgrade"]);
    // the entry is outside the `nfua-*` default pattern and boots the kernel's stable,
    // uncounted copy (never a +L-D file the firmware renames)
    assert!(!r.exists("/boot/efi/loader/entries/nfua-snap-20261209T140200.conf"));
    let e = r.text("/boot/efi/loader/entries/snap-nfua-20261209T140200.conf");
    assert!(r.text("/boot/efi/loader/loader.conf").contains("\ndefault nfua-*\n"));
    assert!(e.contains("linux      /nfua/7.3.9-nfua1/linux\n") && e.contains("initrd     /nfua/7.3.9-nfua1/initrd\n"), "{e}");
    assert!(!e.contains("+3-0") && !e.contains("uki "), "{e}");
    assert_eq!(r.read("/boot/efi/nfua/7.3.9-nfua1/linux"), fake_kernel(2));
    // the firmware trying the counted image does not touch the snapshot entry's files
    fs::rename(r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi"), r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+2-1.efi")).unwrap();
    assert!(r.exists("/boot/efi/nfua/7.3.9-nfua1/linux"));
    fs::rename(r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+2-1.efi"), r.p("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi")).unwrap();
    assert!(e.contains("rootflags=subvol=@restore/20261209T140200") && e.contains("nfua.snapshot=20261209T140200"));
    assert!(!e.contains("rootflags=subvol=@ "));
    let router = r.text("/boot/efi/EFI/ubuntu/grub.cfg");
    grub_ok(&router);
    assert!(router.contains("--id snap-20261209T140200"));
    assert!(r.ok(&["snapshot-entry", "list"]).contains("20261209T140200\t7.3.9-nfua1\t7.0.0-48-generic\tBefore apt upgrade"));

    // GC invariant: a kernel a snapshot boots stays on the ESP after apt removes it
    fs::remove_file(r.p("/boot/vmlinuz-7.3.9-nfua1")).unwrap();
    let out = r.ok(&["kernel-removed", "7.3.9-nfua1"]);
    assert!(out.contains("a restore snapshot still boots it"), "{out}");
    assert!(r.exists("/boot/efi/nfua/7.3.9-nfua1/linux") && r.exists("/boot/efi/loader/entries/snap-nfua-20261209T140200.conf"));
    // its lean image is gone (the snapshot boots the copy)
    assert!(!r.exists("/boot/efi/EFI/Linux/nfua-7.3.9-nfua1+3-0.efi"));
    // after the snapshot is gone, so is the kernel copy
    r.ok(&["snapshot-entry", "remove", "--id", "20261209T140200"]);
    assert!(!r.exists("/boot/efi/loader/entries/snap-nfua-20261209T140200.conf"));
    assert!(!r.exists("/boot/efi/nfua/7.3.9-nfua1"), "pruned once unreferenced");
    assert!(r.exists("/boot/efi/EFI/Linux/nfua-7.3.8-nfua2+3-0.efi"));

    // command line edit rebuilds the images
    r.ok(&["cmdline", "add", "60-mitigations", "mitigations=off"]);
    assert!(r.text("/etc/kernel/cmdline").contains("mitigations=off"));
    assert!(r.text("/etc/default/grub.d/50-nfua.cfg").contains("mitigations=off"));
    let img = r.read("/boot/efi/EFI/Linux/nfua-7.3.8-nfua2+3-0.efi");
    let info = pe::verify(&img).unwrap();
    assert!(String::from_utf8_lossy(info.section(".cmdline").unwrap().data(&img)).contains("mitigations=off"));
    assert_eq!(r.run(&["cmdline", "add", "60-x", "a;b"]).status.code(), Some(2));
    r.ok(&["cmdline", "remove", "60-mitigations", "mitigations=off"]);
    assert!(!r.text("/etc/kernel/cmdline").contains("mitigations"));
    r.ok(&["set-timeout", "3"]);
    assert!(r.text("/boot/efi/loader/loader.conf").contains("timeout 3\n"));
}

#[test]
fn switching_to_grub_lean_gives_the_esp_back_to_grub() {
    let r = new_root("demote");
    install_sdboot(&r);
    r.ok(&["kernel-added", "--all"]);
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").starts_with("# NFUA OS boot router"));
    r.ok(&["install", "--firmware", "uefi", "--mode", "grub-lean", "--esp-free", &(480 * MIB).to_string()]);
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").contains("configfile"), "grub-install's config is back");
    assert!(!r.exists("/boot/efi/EFI/ubuntu/grub.cfg.orig"));
    assert!(r.files("/boot/efi/EFI/Linux").is_empty());
    assert!(!r.exists("/boot/efi/nfua"));
    assert!(!r.exists("/boot/efi/loader/loader.conf"));
    assert!(!r.exists("/boot/efi/EFI/systemd/systemd-bootx64.efi"));
    assert!(r.exists("/etc/grub.d/01_nfua_sb_router"));
    // signed loaders untouched
    assert_eq!(r.read("/boot/efi/EFI/ubuntu/shimx64.efi"), b"MZ-shim-latest");
}

#[test]
fn small_or_shared_esp_uses_grub_lean_and_bios_gets_grub() {
    // 100 MiB Windows-sized ESP
    let r = new_root("small");
    r.ok(&["install", "--firmware", "uefi", "--esp-free", &(70 * MIB).to_string()]);
    assert!(r.text("/etc/nfua/boot.toml").contains("mode = \"grub-lean\""));
    assert!(r.exists("/etc/grub.d/01_nfua_sb_router"));
    assert!(!r.exists("/boot/efi/EFI/systemd/systemd-bootx64.efi"), "never a half-installed systemd-boot");
    assert!(!r.exists("/boot/efi/loader"));
    let g = r.text("/etc/default/grub");
    assert!(g.contains("GRUB_TIMEOUT=0\n") && g.contains("GRUB_TIMEOUT_STYLE=hidden\n") && g.contains("GRUB_GFXPAYLOAD_LINUX=keep\n"));
    assert!(r.ok(&["kernel-added", "7.3.8-nfua2"]).contains("update-grub adds"));
    assert!(!r.exists("/boot/efi/EFI/Linux"));
    // explicit systemd-boot on it is refused
    assert_eq!(r.run(&["install", "--firmware", "uefi", "--mode", "sdboot", "--esp-free", &(70 * MIB).to_string()]).status.code(), Some(2));

    // big ESP shared with another OS: GRUB-lean, menu stays visible
    let w = new_root("dual");
    fs::create_dir_all(w.p("/boot/efi/EFI/Microsoft/Boot")).unwrap();
    let out = w.ok(&["install", "--firmware", "uefi", "--esp-free", &(900 * MIB).to_string()]);
    assert!(out.contains("EFI/Microsoft"), "{out}");
    let t = w.text("/etc/nfua/boot.toml");
    assert!(t.contains("mode = \"grub-lean\"") && t.contains("dual_boot = true"));
    let g = w.text("/etc/default/grub");
    assert!(g.contains("GRUB_TIMEOUT=5\n") && !g.contains("GRUB_TIMEOUT_STYLE=hidden"));

    // legacy BIOS
    let b = new_root("bios");
    b.ok(&["install", "--firmware", "bios", "--root-uuid", "0f0e", "--root-fs", "ext4"]);
    assert!(b.text("/etc/nfua/boot.toml").contains("mode = \"bios\""));
    assert!(b.text("/etc/kernel/cmdline").starts_with("root=UUID=0f0e ro "), "ext4: no subvolume");
    let png = b.read("/boot/grub/nfua-3x3.png");
    assert_eq!(&png[1..4], b"PNG");
    assert!(b.text("/etc/default/grub").contains("GRUB_BACKGROUND=/boot/grub/nfua-3x3.png\n"));
    assert!(b.text("/etc/initramfs-tools/conf.d/90-nfua-lean.conf").contains("MODULES=dep"));
    // btrfs without subvolumes
    b.ok(&["install", "--firmware", "bios", "--root-uuid", "0f0e", "--root-fs", "btrfs", "--no-subvol"]);
    assert!(b.text("/etc/kernel/cmdline").starts_with("root=UUID=0f0e ro "));
    b.ok(&["install", "--firmware", "bios", "--root-uuid", "0f0e", "--root-fs", "btrfs"]);
    assert!(b.text("/etc/kernel/cmdline").starts_with("root=UUID=0f0e rootflags=subvol=@ ro "));
}

#[test]
fn luks_keeps_the_passphrase_keyboard_and_splash() {
    let r = new_root("luks");
    r.ok(&["install", "--firmware", "uefi", "--esp-free", &(480 * MIB).to_string(), "--luks", "--root-uuid", "abcd"]);
    assert!(r.text("/etc/nfua/boot.toml").contains("luks = true"));
    let m = r.text("/etc/initramfs-tools/modules");
    assert!(m.contains("usbhid\n") && m.contains("atkbd\n") && m.contains("i8042\n"));
    assert!(r.text("/etc/kernel/cmdline").split_whitespace().any(|w| w == "splash"));
    // re-running without encryption removes both again
    r.ok(&["install", "--firmware", "uefi", "--esp-free", &(480 * MIB).to_string(), "--root-uuid", "abcd"]);
    assert!(!r.text("/etc/initramfs-tools/modules").contains("usbhid"));
    assert!(!r.text("/etc/kernel/cmdline").split_whitespace().any(|w| w == "splash"));
}

#[test]
fn agent_gate_refuses_the_real_root() {
    for args in [&["sync"][..], &["install", "--firmware", "uefi"], &["bless"], &["kernel-added", "--all"], &["set-timeout", "1"]] {
        let o = Command::new(BIN).args(args).env("NFUA_AGENT_READONLY", "1").output().unwrap();
        assert_eq!(o.status.code(), Some(4), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(String::from_utf8_lossy(&o.stderr).contains("refusing"));
    }
    // a symlink to / is the real root too
    let r = new_root("gate");
    let link = r.p("slash");
    std::os::unix::fs::symlink("/", &link).unwrap();
    let o = Command::new(BIN).arg("--root").arg(&link).arg("sync").env("NFUA_AGENT_READONLY", "1").output().unwrap();
    assert_eq!(o.status.code(), Some(4));
    // image output into the real boot locations is refused too
    let o = Command::new(BIN).args(["splash", "render", "--mode", "64x64", "--format", "bmp", "-o", "/boot/nfua-test.bmp"]).env("NFUA_AGENT_READONLY", "1").output().unwrap();
    assert_eq!(o.status.code(), Some(4));
    assert!(!Path::new("/boot/nfua-test.bmp").exists());
    // ... also through a symlinked parent directory
    std::os::unix::fs::symlink("/boot", r.p("bootlink")).unwrap();
    let via = r.p("bootlink/nfua-test.bmp");
    let o = Command::new(BIN).args(["splash", "render", "--mode", "64x64", "--format", "bmp", "-o"]).arg(&via).env("NFUA_AGENT_READONLY", "1").output().unwrap();
    assert_eq!(o.status.code(), Some(4), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!Path::new("/boot/nfua-test.bmp").exists());
    // ... and a final-component symlink is replaced, never followed
    let victim = r.p("victim");
    fs::write(&victim, b"keep").unwrap();
    std::os::unix::fs::symlink(&victim, r.p("out.bmp")).unwrap();
    let o = Command::new(BIN).args(["splash", "render", "--mode", "64x64", "--format", "bmp", "-o"]).arg(r.p("out.bmp")).env("NFUA_AGENT_READONLY", "1").output().unwrap();
    assert!(o.status.success());
    assert_eq!(fs::read(&victim).unwrap(), b"keep");
    assert!(!fs::symlink_metadata(r.p("out.bmp")).unwrap().file_type().is_symlink());
    // reading is fine
    let o = Command::new(BIN).args(["status", "--json"]).env("NFUA_AGENT_READONLY", "1").output().unwrap();
    assert!(o.status.success());
}

#[test]
fn uki_build_and_splash_render_commands() {
    let r = new_root("cli");
    r.put("/in/stub", &fake_stub());
    r.put("/in/linux", &fake_kernel(9));
    r.put("/in/i1", b"070701first-");
    r.put("/in/i2", b"second");
    r.put("/in/osrel", b"ID=nfua\n");
    r.put("/in/cmd", b"quiet\n");
    let p = |x: &str| r.p(x).to_string_lossy().into_owned();
    let splash = p("/in/s.bmp");
    r.ok(&["splash", "render", "--mode", "1920x1080", "--format", "bmp", "-o", &splash]);
    let out = p("/out.efi");
    r.ok(&["uki", "build", "--stub", &p("/in/stub"), "--linux", &p("/in/linux"), "--initrd", &p("/in/i1"), "--initrd", &p("/in/i2"), "--cmdline", &format!("@{}", p("/in/cmd")), "--osrel", &p("/in/osrel"), "--uname", "1.2.3", "--splash", &splash, "-o", &out]);
    let img = fs::read(&out).unwrap();
    let i = pe::verify(&img).unwrap();
    assert_eq!(i.section(".initrd").unwrap().data(&img), b"070701first-second");
    assert_eq!(i.section(".cmdline").unwrap().data(&img), b"quiet");
    let listing = r.ok(&["uki", "inspect", &out]);
    assert!(listing.contains("(valid)") && listing.contains(".linux"));
    let raw = p("/f.raw");
    r.ok(&["splash", "render", "--mode", "3840x2160", "--format", "bgrx8888", "-o", &raw]);
    assert_eq!(fs::metadata(&raw).unwrap().len(), 3840 * 2160 * 4);
}

/// The `/scripts/panic` hook, run by dash against a scratch tree with stub tools.
#[test]
fn panic_fallback_switches_once_to_the_full_image() {
    let script = format!("{REPO_DATA}/target/etc/initramfs-tools/scripts/panic/nfua-fallback");
    let Ok(dash) = which("dash") else {
        eprintln!("dash not installed: skipped");
        return;
    };
    let run_env = |cmdline: &str, with_record: bool, root: Option<&str>, disk_present: bool| {
        let r = new_root("panic");
        if disk_present {
            r.put("/dev/disk/by-uuid/0f0e", b"");
        }
        let bin = r.p("/stubbin");
        fs::create_dir_all(&bin).unwrap();
        let marker = r.p("/rebooted");
        for (tool, body) in [("reboot", format!("echo \"$@\" > {}\n", marker.display())), ("chattr", "exit 0\n".into()), ("mount", "exit 1\n".into()), ("sync", "exit 0\n".into())] {
            let f = bin.join(tool);
            fs::write(&f, format!("#!/bin/sh\n{body}")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        }
        r.put("/proc/cmdline", cmdline.as_bytes());
        let rec = efivar::encode_string(7, "nfua-*-full.efi");
        if with_record {
            r.put("/etc/nfua-boot/oneshot-full.var", &rec);
        }
        let mut c = Command::new(&dash);
        c.arg(&script).env("NFUA_PANIC_ROOT", &r.dir).env("PATH", format!("{}:/usr/bin:/bin", bin.display())).env_remove("ROOT");
        if let Some(v) = root {
            c.env("ROOT", v);
        }
        let st = c.status().unwrap();
        assert!(st.success());
        let var = r.p("/sys/firmware/efi/efivars/LoaderEntryOneShot-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f");
        let written = fs::read(&var).ok();
        let rebooted = fs::read_to_string(&marker).ok();
        (written, rebooted, rec)
    };
    let run = |cmdline: &str, with_record: bool| run_env(cmdline, with_record, None, false);
    let (w, rb, rec) = run("root=UUID=x ro quiet nfua.boot=lean\n", true);
    assert_eq!(w.as_deref(), Some(&rec[..]), "lean image: one-shot entry set");
    assert_eq!(rb.as_deref(), Some("-f\n"), "and an immediate reboot");
    let (w, rb, _) = run("root=UUID=x ro quiet nfua.boot=full\n", true);
    assert!(w.is_none() && rb.is_none(), "the full image never loops");
    let (w, rb, _) = run("root=UUID=x ro quiet\n", true);
    assert!(w.is_none() && rb.is_none(), "GRUB / Canonical kernel path: untouched");
    let (w, rb, _) = run("root=UUID=x ro nfua.boot=lean\n", false);
    assert!(w.is_none() && rb.is_none(), "no record (no full image): normal panic shell");
    // exact whole words only
    for cl in ["ro nfuaXboot=lean\n", "ro nfua.boot=leanx\n", "ro xnfua.boot=lean\n", "ro nfua.boot=lean nfua.boot=full\n", "ro nfua.boot=full nfua.boot=lean\n", "ro 'nfua.boot=lean'*\n"] {
        let (w, rb, _) = run(cl, true);
        assert!(w.is_none() && rb.is_none(), "{cl:?} must not trigger the fallback");
    }
    let (w, _, rec) = run("ro\tquiet  nfua.boot=lean\n", true);
    assert_eq!(w.as_deref(), Some(&rec[..]), "tabs and repeated spaces are word separators");
    // the system disk is there (e.g. a failed fsck): more drivers do not help, no reboot
    let (w, rb, _) = run_env("root=UUID=0f0e ro nfua.boot=lean\n", true, Some("UUID=0f0e"), true);
    assert!(w.is_none() && rb.is_none(), "disk present: normal panic shell");
    let (w, rb, _) = run_env("root=UUID=0f0e ro nfua.boot=lean\n", true, Some("UUID=0f0e"), false);
    assert!(w.is_some() && rb.is_some(), "disk missing: fallback");
}

fn which(tool: &str) -> Result<PathBuf, ()> {
    ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).ok_or(())
}

/// Every shipped shell file parses under dash and POSIX sh.
#[test]
fn shipped_shell_files_parse() {
    let mut files = Vec::new();
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        for e in fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if fs::read(&p).map(|b| b.starts_with(b"#!/bin/sh")).unwrap_or(false) {
                out.push(p);
            }
        }
    }
    walk(Path::new(REPO_DATA), &mut files);
    assert!(files.len() >= 8, "found {files:?}");
    for sh in ["dash", "sh"] {
        let Ok(bin) = which(sh) else { continue };
        for f in &files {
            let o = Command::new(&bin).arg("-n").arg(f).output().unwrap();
            assert!(o.status.success(), "{sh} -n {}: {}", f.display(), String::from_utf8_lossy(&o.stderr));
        }
    }
}

/// Optional oracle: with `NFUA_TEST_STUB` (systemd's `linuxx64.efi.stub`), `NFUA_TEST_KERNEL`
/// (an EFI-stub kernel) and `NFUA_TEST_UKIFY_IMAGE` (the same inputs built by `ukify build` with
/// `--cmdline 'root=UUID=0f0e ro quiet' --uname 1.0 --os-release @<osrel>`, os-release
/// `ID=nfua\n`, initrd = `070701` + 64 KiB of 0xA5, no splash), the image must equal ukify's
/// byte for byte except the PE checksum (ukify leaves it 0) and `SizeOfCode` /
/// `SizeOfInitializedData` (recomputed here from the section flags; ukify adds raw lengths).
#[test]
fn identical_to_ukify_except_checksum_when_available() {
    let (Ok(stub), Ok(kernel), Ok(oracle)) = (std::env::var("NFUA_TEST_STUB"), std::env::var("NFUA_TEST_KERNEL"), std::env::var("NFUA_TEST_UKIFY_IMAGE")) else {
        eprintln!("ukify oracle not configured: skipped");
        return;
    };
    let ours = uki::build(&uki::UkiParts {
        stub: &fs::read(stub).unwrap(),
        linux: &fs::read(kernel).unwrap(),
        initrd: &[&b"070701"[..], &[0xA5; 65536]].concat(),
        cmdline: "root=UUID=0f0e ro quiet",
        osrel: b"ID=nfua\n",
        uname: Some("1.0"),
        splash: None,
        ucode: None,
    })
    .unwrap();
    let theirs = fs::read(oracle).unwrap();
    assert_eq!(ours.len(), theirs.len());
    let info = pe::parse(&ours).unwrap();
    let (csum, opt) = (info.checksum_off, info.opt_off);
    let allowed = |i: usize| (csum..csum + 4).contains(&i) || (opt + 4..opt + 12).contains(&i);
    let diff: Vec<usize> = (0..ours.len()).filter(|&i| ours[i] != theirs[i]).collect();
    assert!(diff.iter().all(|&i| allowed(i)), "differs at {:x?}", &diff[..diff.len().min(16)]);
    pe::verify(&ours).unwrap();
}

#[test]
fn kernel_policy_and_package_units() {
    let pol = fs::read_to_string(format!("{REPO_DATA}/target/etc/nfua/boot/cmdline.d/50-nfua.conf")).unwrap();
    let words: Vec<&str> = pol.lines().filter(|l| !l.trim_start().starts_with('#')).flat_map(str::split_whitespace).collect();
    assert!(!words.iter().any(|w| w.starts_with("lockdown=")), "lockdown refuses locally signed DKMS modules: {words:?}");
    assert!(!words.iter().any(|w| w.contains("iommu")), "IOMMU stays at the firmware/kernel default: {words:?}");
    assert!(words.contains(&"quiet"));
    // the package enables the start-up health units (boot counting needs the blesser)
    let post = fs::read_to_string(format!("{REPO_DATA}/package/DEBIAN/postinst")).unwrap();
    assert!(post.contains("UNITS=\"nfua-boot-bless.service nfua-boot-heal.service\""));
    assert!(post.contains("deb-systemd-helper enable \"$u\""));
    // the fbdev hotplug logo never paints over any running X server (:0, :1, ...)
    let splash = fs::read_to_string(format!("{REPO_DATA}/package/usr/lib/systemd/system/nfua-splash@.service")).unwrap();
    assert!(splash.lines().any(|l| l == "ConditionDirectoryNotEmpty=!/tmp/.X11-unix"), "{splash}");
    assert!(!splash.contains("X11-unix/X0"));
    for u in ["nfua-boot-bless.service", "nfua-boot-heal.service"] {
        let t = fs::read_to_string(format!("{REPO_DATA}/package/usr/lib/systemd/system/{u}")).unwrap();
        assert!(t.contains("\n[Install]\nWantedBy=multi-user.target"), "{u}");
    }
    // systemd-boot counting blesses only a start the snapshot boot guard saw reach the desktop
    let bless = fs::read_to_string(format!("{REPO_DATA}/package/usr/lib/systemd/system/nfua-boot-bless.service")).unwrap();
    assert!(bless.lines().any(|l| l == "Requires=boot-complete.target nfua-snapshot-good.service"), "{bless}");
    assert!(bless.lines().any(|l| l.starts_with("After=") && l.split_whitespace().any(|w| w.ends_with("nfua-snapshot-good.service"))));
    assert!(bless.lines().any(|l| l == "DefaultDependencies=no"), "multi-user.target must not order itself after it");
}

/// Every image is checked before it is written: a broken stub, a wrong-architecture kernel or a
/// start-up image the kernel cannot unpack leave the EFI partition as it was.
#[test]
fn bad_inputs_never_reach_the_esp() {
    let r = new_root("badpe");
    install_sdboot(&r);
    // SizeOfHeaders not file-aligned: the finished image would fail the structural check
    let mut stub = fake_stub();
    wr32(&mut stub, 0x84 + 20 + 60, 0xff0);
    r.put("/usr/lib/systemd/boot/efi/linuxx64.efi.stub", &stub);
    let o = r.run(&["kernel-added", "7.3.8-nfua2"]);
    assert!(!o.status.success());
    assert!(r.files("/boot/efi/EFI/Linux").is_empty(), "nothing published");
    r.put("/usr/lib/systemd/boot/efi/linuxx64.efi.stub", &fake_stub());
    // arm64 kernel
    let mut arm = fake_kernel(1);
    wr16(&mut arm, 0x84, 0xaa64);
    r.put("/boot/vmlinuz-7.3.8-nfua2", &arm);
    let o = r.run(&["kernel-added", "7.3.8-nfua2"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("machine 0xaa64"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(r.files("/boot/efi/EFI/Linux").is_empty());
    // a start-up image that is not one
    r.put("/boot/vmlinuz-7.3.8-nfua2", &fake_kernel(1));
    r.put("/boot/initrd.img-7.3.8-nfua2", b"\0\0\0\0garbage");
    assert!(!r.run(&["initrd-updated", "7.3.8-nfua2", "/boot/initrd.img-7.3.8-nfua2"]).status.success());
    assert!(r.files("/boot/efi/EFI/Linux").is_empty());
    // and with good inputs the same root works
    r.put("/boot/initrd.img-7.3.8-nfua2", &fake_initrd(101, 4000));
    r.ok(&["kernel-added", "7.3.8-nfua2"]);
    assert_eq!(r.files("/boot/efi/EFI/Linux"), ["nfua-7.3.8-nfua2+3-0.efi"]);
}

/// The fake root confines every write and delete: symlinks inside it that point at the host
/// (absolute or through `..`) are resolved inside the root, so nothing outside is written or
/// deleted.
#[test]
fn fake_root_symlinks_never_escape() {
    let outside = std::env::temp_dir().join(format!("nfua-bootctl-outside-{}", std::process::id()));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(outside.join("initramfs-full/conf.d")).unwrap();
    fs::write(outside.join("initramfs-full/conf.d/keep"), b"host file").unwrap();
    let snapshot = |d: &Path| {
        let mut v: Vec<String> = Vec::new();
        fn walk(d: &Path, v: &mut Vec<String>) {
            for e in fs::read_dir(d).unwrap().flatten() {
                v.push(e.path().display().to_string());
                if e.file_type().unwrap().is_dir() {
                    walk(&e.path(), v);
                }
            }
        }
        walk(d, &mut v);
        v.sort();
        v
    };
    let before = snapshot(&outside);

    // 1. the state directory (full-image work tree, lock) is a symlink to a host directory
    let r = new_root("escape1");
    fs::create_dir_all(r.p("/var/lib")).unwrap();
    std::os::unix::fs::symlink(&outside, r.p("/var/lib/nfua-boot")).unwrap();
    let _ = r.run(&["install", "--firmware", "uefi", "--esp-free", &(480 * MIB).to_string()]);
    let _ = r.run(&["kernel-added", "--all"]);
    assert_eq!(snapshot(&outside), before, "nothing written or deleted outside the root");

    // 2. the ESP's EFI/Linux and nfua folders lead out of the root (absolute, and through `..`)
    let r = new_root("escape2");
    install_sdboot(&r);
    let up = format!("{}{}", "../".repeat(40), outside.display());
    std::os::unix::fs::symlink(&up, r.p("/boot/efi/EFI/Linux")).unwrap();
    std::os::unix::fs::symlink(&outside, r.p("/boot/efi/nfua")).unwrap();
    let _ = r.run(&["kernel-added", "--all"]);
    let _ = r.run(&["kernel-removed", "7.0.0-48-generic"]);
    let _ = r.run(&["sync"]);
    assert_eq!(snapshot(&outside), before, "nothing written or deleted outside the root");
    assert_eq!(fs::read(outside.join("initramfs-full/conf.d/keep")).unwrap(), b"host file");
    fs::remove_dir_all(&outside).unwrap();
}

/// Pruning never removes the running kernel's files, and does nothing at all when /boot looks
/// wrong (empty, e.g. a separate /boot that is not mounted, or without the running kernel).
#[test]
fn pruning_protects_the_running_kernel_and_refuses_a_bad_boot_folder() {
    let r = new_root("retention");
    install_sdboot(&r);
    r.put("/var/lib/nfua-boot/initrd-full-7.3.9-nfua1", &fake_initrd(0xF0, 12_000));
    r.ok(&["kernel-added", "--all"]);
    let all = r.files("/boot/efi/EFI/Linux");
    assert_eq!(all, ["nfua-7.3.8-nfua2+3-0.efi", "nfua-7.3.9-nfua1+3-0.efi", "nfua-7.3.9-nfua1-full.efi"]);
    assert!(r.exists("/boot/efi/nfua/7.0.0-48-generic/linux"));

    // /boot empty (not mounted): nothing is removed
    let moved = r.p("/boot-away");
    fs::create_dir_all(&moved).unwrap();
    for f in r.files("/boot") {
        if f.starts_with("vmlinuz-") || f.starts_with("initrd.img-") {
            fs::rename(r.p(&format!("/boot/{f}")), moved.join(&f)).unwrap();
        }
    }
    let out = r.ok(&["sync"]);
    assert!(out.contains("no kernels in /boot"), "{out}");
    assert_eq!(r.files("/boot/efi/EFI/Linux"), all);
    assert!(r.exists("/boot/efi/nfua/7.0.0-48-generic/linux"));
    let out = r.ok(&["kernel-removed", "7.3.8-nfua2"]);
    assert!(out.contains("no kernels in /boot"), "{out}");
    assert_eq!(r.files("/boot/efi/EFI/Linux"), all);
    for f in fs::read_dir(&moved).unwrap().flatten() {
        fs::rename(f.path(), r.p(&format!("/boot/{}", f.file_name().to_string_lossy()))).unwrap();
    }

    // the running kernel is not in /boot: nothing is removed
    let out = r.ok(&["--running-kernel", "6.9.0-nfua9", "sync"]);
    assert!(out.contains("running kernel 6.9.0-nfua9 is not in /boot"), "{out}");
    assert_eq!(r.files("/boot/efi/EFI/Linux"), all);

    // two newer kernels arrive: the running (oldest) kernel's image stays
    for (k, tag) in [("7.4.0-nfua1", 4u8), ("7.4.1-nfua1", 5)] {
        r.put(&format!("/boot/vmlinuz-{k}"), &fake_kernel(tag));
        r.put(&format!("/boot/initrd.img-{k}"), &fake_initrd(tag + 100, 4000));
        r.ok(&["--running-kernel", "7.3.8-nfua2", "kernel-added", k]);
    }
    let now = r.files("/boot/efi/EFI/Linux");
    assert!(now.contains(&"nfua-7.3.8-nfua2+3-0.efi".to_string()), "running kernel kept: {now:?}");
    assert!(!now.contains(&"nfua-7.3.9-nfua1+3-0.efi".to_string()), "third newest pruned: {now:?}");
    assert!(now.contains(&"nfua-7.4.1-nfua1+3-0.efi".to_string()) && now.contains(&"nfua-7.4.0-nfua1+3-0.efi".to_string()));
    // the old full-driver image stays: no newer kernel has one yet (mkinitramfs does not run here)
    assert!(now.contains(&"nfua-7.3.9-nfua1-full.efi".to_string()), "{now:?}");
    // a newer full image replaces it
    r.put("/var/lib/nfua-boot/initrd-full-7.4.1-nfua1", &fake_initrd(0xF1, 12_000));
    r.ok(&["--running-kernel", "7.3.8-nfua2", "kernel-added", "7.4.1-nfua1"]);
    let now = r.files("/boot/efi/EFI/Linux");
    assert!(now.contains(&"nfua-7.4.1-nfua1-full.efi".to_string()) && !now.contains(&"nfua-7.3.9-nfua1-full.efi".to_string()), "{now:?}");
    // without a running kernel to protect, the oldest goes on the next sync
    r.ok(&["sync"]);
    assert!(!r.files("/boot/efi/EFI/Linux").contains(&"nfua-7.3.8-nfua2+3-0.efi".to_string()));
    // a removed kernel's files go through the same rules
    fs::remove_file(r.p("/boot/vmlinuz-7.4.0-nfua1")).unwrap();
    r.ok(&["kernel-removed", "7.4.0-nfua1"]);
    assert!(!r.files("/boot/efi/EFI/Linux").iter().any(|f| f.contains("7.4.0")));
    // and the blessed (known-good) lean image survives two newer untested ones
    r.put("/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f", &efivar::encode_string(6, "\\EFI\\Linux\\nfua-7.4.1-nfua1+3-0.efi"));
    r.ok(&["bless"]);
    for (k, tag) in [("7.5.0-nfua1", 6u8), ("7.5.1-nfua1", 7)] {
        r.put(&format!("/boot/vmlinuz-{k}"), &fake_kernel(tag));
        r.put(&format!("/boot/initrd.img-{k}"), &fake_initrd(tag + 100, 4000));
        r.ok(&["kernel-added", k]);
    }
    let now = r.files("/boot/efi/EFI/Linux");
    assert!(now.contains(&"nfua-7.4.1-nfua1.efi".to_string()), "known-good lean image kept: {now:?}");
}

/// bless only touches NFUA's own counted lean images, is idempotent, and heal rebuilds a lean
/// image only once per kernel.
#[test]
fn bless_ownership_and_heal_once() {
    let r = new_root("heal");
    install_sdboot(&r);
    r.ok(&["kernel-added", "--all"]);
    let var = "/sys/firmware/efi/efivars/LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
    // another loader's counted entry: left alone
    r.put("/boot/efi/loader/entries/other+2-1.conf", b"title other\n");
    r.put(var, &efivar::encode_string(6, "\\loader\\entries\\other+2-1.conf"));
    let out = r.ok(&["bless"]);
    assert!(out.contains("not an NFUA start-up image"), "{out}");
    assert!(r.exists("/boot/efi/loader/entries/other+2-1.conf"));
    // a counted NFUA image outside EFI/Linux: left alone
    r.put(var, &efivar::encode_string(6, "\\EFI\\other\\nfua-7.3.9-nfua1+2-1.efi"));
    assert!(r.ok(&["bless"]).contains("not an NFUA start-up image"));
    // ours: renamed once, then "already good"
    r.put(var, &efivar::encode_string(6, "\\EFI\\Linux\\nfua-7.3.9-nfua1+3-0.efi"));
    assert!(r.ok(&["bless"]).contains("marked good: nfua-7.3.9-nfua1.efi"));
    assert!(r.ok(&["bless"]).contains("already marked good"));
    // heal after a fallback start: rebuild once per kernel
    r.put("/proc/cmdline", b"root=UUID=x ro quiet nfua.boot=full\n");
    let out = r.ok(&["heal"]);
    assert!(out.contains("not run on a fake root: update-initramfs -u -k 7.3.9-nfua1"), "{out}");
    assert_eq!(r.text("/var/lib/nfua-boot/healed"), "7.3.9-nfua1\n");
    let out = r.ok(&["heal"]);
    assert!(out.contains("not rebuilt again") && !out.contains("update-initramfs"), "{out}");
    // a good lean start clears it
    r.ok(&["initrd-updated", "7.3.9-nfua1", "/boot/initrd.img-7.3.9-nfua1"]);
    r.ok(&["bless"]);
    assert!(!r.exists("/var/lib/nfua-boot/healed"));
    // a normal start does nothing
    r.put("/proc/cmdline", b"root=UUID=x ro quiet nfua.boot=lean\n");
    assert!(r.ok(&["heal"]).contains("nothing to rebuild"));
}

/// Encrypted system: no unauthenticated start-up image of the Canonical kernel goes to the ESP;
/// under Secure Boot the router hands over to GRUB's own menu from /boot.
#[test]
fn luks_secure_boot_never_puts_a_start_up_image_on_the_esp() {
    let r = new_root("luks-sb");
    r.ok(&["install", "--firmware", "uefi", "--esp-free", &(480 * MIB).to_string(), "--luks", "--root-uuid", "abcd", "--esp-uuid", "1A2B-3C4D"]);
    let out = r.ok(&["kernel-added", "--all"]);
    assert!(out.contains("encrypted system"), "{out}");
    assert!(!r.exists("/boot/efi/nfua/7.0.0-48-generic"), "no Canonical kernel + start-up image on the ESP");
    assert!(r.files("/boot/efi/loader/entries").iter().all(|f| !f.starts_with("nfua-generic-")));
    let router = r.text("/boot/efi/EFI/ubuntu/grub.cfg");
    grub_ok(&router);
    assert!(!router.contains("/nfua/"), "{router}");
    // menu: 0 sdboot, 1 orig, 2 fw; Secure Boot goes to grub-install's menu (/boot)
    assert!(router.contains("if [ \"$nfua_sb\" = \"y\" ]; then\n\tset default=1\n\tset fallback=\"2\"\n"), "{router}");
    assert!(r.exists("/etc/grub.d/01_nfua_sb_router"));
    // an existing copy from before is removed by the retention rules
    r.put("/boot/efi/nfua/7.0.0-48-generic/linux", &fake_signed_kernel(3));
    r.put("/boot/efi/nfua/7.0.0-48-generic/initrd", &fake_initrd(103, 4000));
    r.ok(&["sync"]);
    assert!(!r.exists("/boot/efi/nfua/7.0.0-48-generic"));
    // a snapshot of an encrypted system: only its NFUA kernel copy (systemd-boot, Secure Boot off)
    fs::create_dir_all(r.p("/var/lib/nfua-restore/snapshots/s1/usr/lib/modules/7.3.9-nfua1")).unwrap();
    fs::create_dir_all(r.p("/var/lib/nfua-restore/snapshots/s1/usr/lib/modules/7.0.0-48-generic")).unwrap();
    r.ok(&["snapshot-entry", "add", "--id", "s1", "--kver", "7.3.9-nfua1", "--sb-kver", "7.0.0-48-generic", "--subvol", "@restore/s1"]);
    assert!(r.exists("/boot/efi/nfua/7.3.9-nfua1/linux"));
    assert!(!r.exists("/boot/efi/nfua/7.0.0-48-generic"));
}

/// Unusable artifacts never activate the router, and the ESP is never left without a GRUB
/// handoff when leaving systemd-boot mode.
#[test]
fn router_needs_usable_artifacts_and_a_grub_handoff() {
    let r = new_root("router-gate");
    // systemd-boot binary that is not a PE image, and no signed kernel
    r.put("/usr/lib/systemd/boot/efi/systemd-bootx64.efi", b"MZ-not-really");
    r.put("/boot/vmlinuz-7.0.0-48-generic", &fake_kernel(3));
    install_sdboot(&r);
    r.ok(&["kernel-added", "7.0.0-48-generic"]);
    let out = r.ok(&["sync"]);
    assert!(out.contains("not active yet"), "{out}");
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").starts_with("search.fs_uuid"), "grub-install's config untouched");
    // a usable systemd-boot + image activates it
    r.put("/usr/lib/systemd/boot/efi/systemd-bootx64.efi", &fake_sdboot());
    r.ok(&["kernel-added", "7.3.9-nfua1"]);
    let router = r.text("/boot/efi/EFI/ubuntu/grub.cfg");
    assert!(router.starts_with("# NFUA OS boot router"));
    assert!(!router.contains("--id generic"), "an unsigned Canonical kernel is never a Secure Boot route");
    // the images disappear (e.g. removed by hand): grub-install's config comes back
    for f in r.files("/boot/efi/EFI/Linux") {
        fs::remove_file(r.p(&format!("/boot/efi/EFI/Linux/{f}"))).unwrap();
    }
    fs::remove_dir_all(r.p("/boot/efi/nfua")).ok();
    let _ = r.run(&["sync"]);
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").starts_with("search.fs_uuid"));
    assert!(!r.exists("/boot/efi/EFI/ubuntu/grub.cfg.orig"));
    // leaving systemd-boot mode with the router active but grub.cfg.orig gone is refused
    r.ok(&["kernel-added", "7.3.9-nfua1"]);
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").starts_with("# NFUA OS boot router"));
    fs::remove_file(r.p("/boot/efi/EFI/ubuntu/grub.cfg.orig")).unwrap();
    let o = r.run(&["install", "--firmware", "uefi", "--mode", "grub-lean", "--esp-free", &(480 * MIB).to_string()]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("run grub-install first"));
    assert!(r.text("/etc/nfua/boot.toml").contains("mode = \"sdboot\""), "the mode is unchanged");
    assert!(r.text("/boot/efi/EFI/ubuntu/grub.cfg").starts_with("# NFUA OS boot router"), "the router stays");
}

#[test]
fn set_default_takes_exactly_one_value() {
    let r = new_root("default");
    install_sdboot(&r);
    for bad in ["x\"\nGRUB_INIT_TUNE=\"1", "a b", "$(reboot)", "a;b", ""] {
        assert_eq!(r.run(&["set-default", bad]).status.code(), Some(2), "{bad:?}");
    }
    r.ok(&["set-default", "nfua-7.3.9*"]);
    assert!(r.text("/boot/efi/loader/loader.conf").contains("\ndefault nfua-7.3.9*\n"));
    let g = new_root("default-grub");
    g.ok(&["install", "--firmware", "uefi", "--mode", "grub-lean", "--esp-free", &(70 * MIB).to_string()]);
    assert_eq!(g.run(&["set-default", "x\"\nGRUB_INIT_TUNE=\"1"]).status.code(), Some(2));
    assert_eq!(g.run(&["set-default", "nfua-*"]).status.code(), Some(2), "no patterns for GRUB");
    g.ok(&["set-default", "gnulinux-advanced-0f0e>gnulinux-7.3.8-nfua2-advanced-0f0e"]);
    let d = g.text("/etc/default/grub");
    assert!(d.lines().any(|l| l == "GRUB_DEFAULT=\"gnulinux-advanced-0f0e>gnulinux-7.3.8-nfua2-advanced-0f0e\""), "{d}");
    assert!(!d.contains("GRUB_INIT_TUNE"));
}

/// GRUB-lean and BIOS keep a broad (MODULES=most) start-up image and an "all drivers" entry.
#[test]
fn grub_modes_keep_an_all_drivers_entry() {
    let r = new_root("grub-full");
    r.ok(&["install", "--firmware", "bios", "--root-uuid", "0f0e", "--root-fs", "ext4"]);
    assert!(r.exists("/etc/grub.d/11_nfua_full") && !r.exists("/etc/grub.d/01_nfua_sb_router"));
    let out = r.ok(&["kernel-added", "--all"]);
    assert!(out.contains("not run on a fake root: mkinitramfs -d /var/lib/nfua-boot/initramfs-full -o /boot/nfua-initrd-full-7.3.9-nfua1 7.3.9-nfua1"), "{out}");
    assert!(r.text("/var/lib/nfua-boot/initramfs-full/conf.d/90-nfua-lean.conf").contains("MODULES=most"));
    // (built by mkinitramfs on a real system) older ones go once the newest kernel has one
    r.put("/boot/nfua-initrd-full-7.3.8-nfua2", &fake_initrd(1, 100));
    r.put("/boot/nfua-initrd-full-7.3.9-nfua1", &fake_initrd(2, 100));
    let out = r.ok(&["kernel-added", "7.3.8-nfua2"]);
    assert!(out.contains("removed /boot/nfua-initrd-full-7.3.8-nfua2"), "{out}");
    assert!(r.exists("/boot/nfua-initrd-full-7.3.9-nfua1"));
    // the kernel is removed: so is its full image
    fs::remove_file(r.p("/boot/vmlinuz-7.3.9-nfua1")).unwrap();
    r.ok(&["kernel-removed", "7.3.9-nfua1"]);
    assert!(!r.exists("/boot/nfua-initrd-full-7.3.9-nfua1"));
    let l = new_root("grub-lean-full");
    l.ok(&["install", "--firmware", "uefi", "--esp-free", &(70 * MIB).to_string()]);
    assert!(l.exists("/etc/grub.d/11_nfua_full") && l.exists("/etc/grub.d/01_nfua_sb_router"));
}

/// Stub `grub-mkconfig_lib` for running the shipped grub.d scripts against a scratch tree.
const MKCONFIG_LIB_STUB: &str = r#"
version_sort() { sort -r -V; }
grub_get_device_id() { echo "0f0e"; }
grub_quote() { sed "s/'/'\\\\''/g"; }
make_system_path_relative_to_its_root() { case "$1" in /) echo /@ ;; *) echo "/@$1" ;; esac; }
prepare_grub_to_access_device() { echo "search --no-floppy --fs-uuid --set=root 0f0e"; }
grub_add_tab() { sed -e "s/^/\t/"; }
"#;

fn run_grub_d(script: &str, files: &[&str], env: &[(&str, &str)]) -> String {
    let Ok(dash) = which("dash") else {
        return String::new();
    };
    let r = new_root("grubd");
    r.put("/usr/share/grub/grub-mkconfig_lib", MKCONFIG_LIB_STUB.as_bytes());
    for f in r.files("/boot") {
        let _ = fs::remove_file(r.p(&format!("/boot/{f}")));
    }
    for f in files {
        r.put(f, b"x");
    }
    let mut c = Command::new(dash);
    c.arg(format!("{REPO_DATA}/target/etc/grub.d/{script}")).env("NFUA_GRUB_ROOT", &r.dir).env("GRUB_DEVICE", "/dev/sda2");
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "{script}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

#[test]
fn shipped_grub_d_scripts() {
    if which("dash").is_err() {
        eprintln!("dash not installed: skipped");
        return;
    }
    // Secure Boot switch: the newest -generic, quoted, submenu ids as 10_linux makes them
    let t = run_grub_d("01_nfua_sb_router", &["/boot/vmlinuz-7.0.0-45-generic", "/boot/vmlinuz-7.0.0-48-generic", "/boot/vmlinuz-7.3.8-nfua2"], &[]);
    assert_eq!(t, "if [ \"$lockdown\" = \"y\" ]; then set default='gnulinux-advanced-0f0e>gnulinux-7.0.0-48-generic-advanced-0f0e'; fi\nif [ \"$shim_lock\" = \"y\" ]; then set default='gnulinux-advanced-0f0e>gnulinux-7.0.0-48-generic-advanced-0f0e'; fi\n");
    grub_ok(&t);
    for off in ["y", "yes", "true"] {
        let t = run_grub_d("01_nfua_sb_router", &["/boot/vmlinuz-7.0.0-48-generic"], &[("GRUB_DISABLE_SUBMENU", off)]);
        assert!(t.contains("set default='gnulinux-7.0.0-48-generic-advanced-0f0e'"), "{off}: {t}");
    }
    let t = run_grub_d("01_nfua_sb_router", &["/boot/vmlinuz-7.0.0-48-generic"], &[("GRUB_DISABLE_SUBMENU", "false")]);
    assert!(t.contains(">gnulinux-7.0.0-48-generic-advanced-0f0e'"));
    // a file name GRUB must never see is skipped
    let t = run_grub_d("01_nfua_sb_router", &["/boot/vmlinuz-7.0.0-48'x;reboot-generic"], &[]);
    assert_eq!(t, "", "{t}");
    assert_eq!(run_grub_d("01_nfua_sb_router", &["/boot/vmlinuz-7.3.8-nfua2"], &[]), "");

    // all-drivers entry
    let env = [("GRUB_DEVICE_UUID", "0f0e"), ("GRUB_FS", "btrfs"), ("GRUB_DEVICE_BOOT", "/dev/sda2"), ("GRUB_CMDLINE_LINUX", ""), ("GRUB_CMDLINE_LINUX_DEFAULT", "quiet loglevel=3")];
    let t = run_grub_d("11_nfua_full", &["/boot/vmlinuz-7.3.9-nfua1", "/boot/nfua-initrd-full-7.3.9-nfua1", "/boot/nfua-initrd-full-7.3.8-nfua2"], &env);
    grub_ok(&t);
    assert!(t.starts_with("menuentry 'NFUA OS (all drivers, 7.3.9-nfua1)' --class nfua --class os --id nfua-full {\n\trecordfail\n\tsearch"), "{t}");
    assert!(t.contains("\t\t\tlinux \"/@/boot/vmlinuz-7.3.9-nfua1\" root=UUID=0f0e ro rootflags=subvol=@  quiet loglevel=3 nfua.boot=full\n"), "{t}");
    assert!(t.contains("initrd \"/@/boot/nfua-initrd-full-7.3.9-nfua1\""));
    assert!(!t.contains("7.3.8-nfua2"), "the full image without its kernel is skipped");
    assert!(t.contains("if [ \"${recordfail}\" = 1 ]; then\n\tif [ \"${lockdown}\" != y ]; then"), "NFUA kernel: not under Secure Boot");
    let t = run_grub_d("11_nfua_full", &["/boot/vmlinuz-7.0.0-48-generic", "/boot/nfua-initrd-full-7.0.0-48-generic"], &env);
    grub_ok(&t);
    assert!(t.contains("if [ \"${recordfail}\" = 1 ]; then set default=nfua-full; fi"));
    assert_eq!(run_grub_d("11_nfua_full", &["/boot/vmlinuz-7.3.9-nfua1"], &env), "");
}

/// `--initrd full`: the broad start-up image (the installer's fallback), and back to lean.
#[test]
fn broad_start_up_image_on_request() {
    let r = new_root("broad");
    r.ok(&["install", "--firmware", "uefi", "--mode", "grub-lean", "--esp-free", &(70 * MIB).to_string(), "--initrd", "full"]);
    let conf = r.text("/etc/initramfs-tools/conf.d/90-nfua-lean.conf");
    assert!(conf.contains("MODULES=most") && !conf.contains("MODULES=dep"), "{conf}");
    assert!(r.text("/etc/nfua/boot.toml").contains("initrd = \"full\""), "the lean hook skips its lean-only steps");
    assert_eq!(r.run(&["install", "--firmware", "uefi", "--initrd", "tiny"]).status.code(), Some(2));
    r.ok(&["install", "--firmware", "uefi", "--mode", "grub-lean", "--esp-free", &(70 * MIB).to_string()]);
    assert!(r.text("/etc/initramfs-tools/conf.d/90-nfua-lean.conf").contains("MODULES=dep"));
    assert!(r.text("/etc/nfua/boot.toml").contains("initrd = \"lean\""));
}
