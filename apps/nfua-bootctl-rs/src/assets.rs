//! Files `nfua-bootctl install` writes into an installed system (from `data/fastboot/target`).

/// `(path inside the root, contents, mode)`.
pub type Asset = (&'static str, &'static str, u32);

pub const LEAN_CONF: Asset = (
    "/etc/initramfs-tools/conf.d/90-nfua-lean.conf",
    include_str!("../../../data/fastboot/target/etc/initramfs-tools/conf.d/90-nfua-lean.conf"),
    0o644,
);
pub const LEAN_HOOK: Asset = (
    "/etc/initramfs-tools/hooks/zz-nfua-lean",
    include_str!("../../../data/fastboot/target/etc/initramfs-tools/hooks/zz-nfua-lean"),
    0o755,
);
pub const SPLASH_INIT_TOP: Asset = (
    "/etc/initramfs-tools/scripts/init-top/nfua-splash",
    include_str!("../../../data/fastboot/target/etc/initramfs-tools/scripts/init-top/nfua-splash"),
    0o755,
);
pub const PANIC_FALLBACK: Asset = (
    "/etc/initramfs-tools/scripts/panic/nfua-fallback",
    include_str!("../../../data/fastboot/target/etc/initramfs-tools/scripts/panic/nfua-fallback"),
    0o755,
);
pub const GRUB_SB_ROUTER: Asset = (
    "/etc/grub.d/01_nfua_sb_router",
    include_str!("../../../data/fastboot/target/etc/grub.d/01_nfua_sb_router"),
    0o755,
);
pub const GRUB_FULL_ENTRY: Asset = (
    "/etc/grub.d/11_nfua_full",
    include_str!("../../../data/fastboot/target/etc/grub.d/11_nfua_full"),
    0o755,
);
pub const CMDLINE_POLICY: Asset = (
    "/etc/nfua/boot/cmdline.d/50-nfua.conf",
    include_str!("../../../data/fastboot/target/etc/nfua/boot/cmdline.d/50-nfua.conf"),
    0o644,
);

/// Start-up image files every mode gets.
pub const INITRAMFS: [Asset; 4] = [LEAN_CONF, LEAN_HOOK, SPLASH_INIT_TOP, PANIC_FALLBACK];

/// Keyboard drivers an encrypted system needs in the start-up image for the passphrase.
pub const LUKS_KEYBOARD_MODULES: [&str; 8] = ["usbhid", "hid_generic", "xhci_pci", "xhci_hcd", "atkbd", "i8042", "hid_apple", "hid_logitech_dj"];
pub const LUKS_MODULES_BEGIN: &str = "# BEGIN nfua-bootctl: passphrase keyboard";
pub const LUKS_MODULES_END: &str = "# END nfua-bootctl";

/// `90-nfua-lean.conf` of a system set up with the broad start-up image (`--initrd full`).
pub const BROAD_CONF: &str = "# NFUA OS broad start-up image (written by nfua-bootctl install --initrd full).\n# All storage and input drivers, as before the lean image was set up.\nMODULES=most\nCOMPRESS=zstd\n";

/// Full-driver start-up image config (`MODULES=most`), used for the fallback UKI.
pub const FULL_CONF: &str = "# NFUA OS full-driver start-up image (nfua-bootctl fallback).\nMODULES=most\nCOMPRESS=zstd\nCOMPRESSLEVEL=19\nNFUA_INITRD_FULL=1\n";
