# Fast boot data files

`nfua-bootctl` (apps/nfua-bootctl-rs) and `nfua-splash` (apps/nfua-splash-rs) use these files.

- `target/`: written into an installed system by `nfua-bootctl install --root <target>` (embedded in
  the binary). These files never go into the Live image, because the Live image keeps its broad
  start-up image.
  - `etc/initramfs-tools/conf.d/90-nfua-lean.conf`: `MODULES=dep`, zstd level 19.
  - `etc/initramfs-tools/hooks/zz-nfua-lean`: adds the logo painter, the fallback record and the udev rule. On non-encrypted systems it removes the hardware database.
  - `etc/initramfs-tools/scripts/init-top/nfua-splash`: shows the 3x3 logo first.
  - `etc/initramfs-tools/scripts/panic/nfua-fallback`: if the system disk is not found, starts the full-driver image once (systemd-boot one-shot entry `nfua-*-full.efi`).
  - `etc/grub.d/01_nfua_sb_router`: in GRUB menus (every UEFI mode), Secure Boot makes the newest `-generic` kernel the default.
  - `etc/grub.d/11_nfua_full`: GRUB-lean and BIOS modes: an "all drivers" entry with the full-driver image (`/boot/nfua-initrd-full-<kver>`, `MODULES=most`), the default once after a start that did not finish.
  - `etc/nfua/boot/cmdline.d/50-nfua.conf`: the kernel command-line policy.
- `package/`: staged into the `nfua-bootctl` package as is. It holds the kernel and initramfs hooks,
  the systemd units, the udev rules and the dpkg triggers on grub, shim and systemd-boot.

Install paths: `/usr/libexec/nfua/nfua-bootctl` and `/usr/libexec/nfua/nfua-splash`. The package
depends on `systemd-boot-efi`, never on `systemd-boot` or `systemd-ukify`.
