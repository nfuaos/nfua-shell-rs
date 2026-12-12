//! The `nfua-bootctl` commands, working on a root directory: `/` for the real system, or a
//! fake root (tests, installer target). Every path is resolved inside the root; external tools
//! (`mkinitramfs`, `update-initramfs`, `update-grub`) only run on the real root.
//!
//! Safety gate: on the real root, commands that change boot files refuse to run from an
//! automated agent session (they still work on `--root <fake root>`).

use crate::assets;
use crate::config::{self, BootConfig, Mode, SbKernel};
use crate::counter::{self, Counted, Flavor};
use crate::efivar;
use crate::fsx;
use crate::grub;
use crate::sdboot::{self, Payload, Snapshot, Type1};
use crate::uki;
use crate::{is_generic, valid_kver};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const STATE_DIR: &str = "/var/lib/nfua-boot";
pub const ONESHOT_VAR: &str = "/var/lib/nfua-boot/oneshot-full.var";
pub const FULL_CONFDIR: &str = "/var/lib/nfua-boot/initramfs-full";
pub const STUB: &str = "/usr/lib/systemd/boot/efi/linuxx64.efi.stub";
pub const SDBOOT_EFI: &str = "/usr/lib/systemd/boot/efi/systemd-bootx64.efi";
/// Signed loaders re-copied to the ESP after grub / shim upgrades (`(ESP name, candidates)`).
pub const SIGNED_LOADERS: [(&str, &[&str]); 3] = [
    ("EFI/ubuntu/shimx64.efi", &["/usr/lib/shim/shimx64.efi.signed", "/usr/lib/shim/shimx64.efi.signed.latest"]),
    ("EFI/ubuntu/grubx64.efi", &["/usr/lib/grub/x86_64-efi-signed/grubx64.efi.signed"]),
    ("EFI/ubuntu/mmx64.efi", &["/usr/lib/shim/mmx64.efi.signed", "/usr/lib/shim/mmx64.efi"]),
];

#[derive(Debug)]
pub enum OpError {
    /// Refused by the agent-session gate.
    Refused(String),
    /// Bad arguments or configuration.
    Usage(String),
    Failed(String),
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::Refused(s) | OpError::Usage(s) | OpError::Failed(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for OpError {}

impl From<io::Error> for OpError {
    fn from(e: io::Error) -> Self {
        OpError::Failed(e.to_string())
    }
}

fn fail<T>(s: impl Into<String>) -> Result<T, OpError> {
    Err(OpError::Failed(s.into()))
}

fn usage<T>(s: impl Into<String>) -> Result<T, OpError> {
    Err(OpError::Usage(s.into()))
}

/// Execution context: the root, whether it is the real system, and the messages for the user.
pub struct Ctx {
    pub root: PathBuf,
    pub real: bool,
    pub log: Vec<String>,
    /// Every file operation goes through this descriptor of the root (see [`fsx`]).
    fs: fsx::Root,
    /// Running kernel release (`uname -r` on the real root; `--running-kernel` overrides).
    pub running: Option<String>,
    lock: Option<fs::File>,
}

/// The real root: `/` itself, or the same directory reached another way (a symlink or a bind
/// mount of `/`).
pub fn is_real_root(canon: &Path) -> bool {
    canon == Path::new("/") || matches!((fsx::dev_ino(canon), fsx::dev_ino(Path::new("/"))), (Ok(a), Ok(b)) if a == b)
}

fn uname_release() -> Option<String> {
    // SAFETY: zeroed out-struct for uname.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return None;
    }
    // SAFETY: uname NUL-terminates `release`.
    let r = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) };
    r.to_str().ok().map(str::to_string)
}

impl Ctx {
    /// Open a root. `mutating` commands on the real root are refused when `agent` is true.
    pub fn open(root: Option<&Path>, mutating: bool, agent: bool) -> Result<Ctx, OpError> {
        let given = root.unwrap_or(Path::new("/"));
        let canon = fs::canonicalize(given).map_err(|e| OpError::Usage(format!("root {}: {e}", given.display())))?;
        if !canon.is_dir() {
            return usage(format!("root {} is not a directory", canon.display()));
        }
        let real = is_real_root(&canon);
        if real && mutating && agent {
            return Err(OpError::Refused(
                "refusing to change this computer's boot files from an automated session; use --root <fake root> for tests".into(),
            ));
        }
        let fs = fsx::Root::open(&canon).map_err(|e| OpError::Usage(format!("root {}: {e}", canon.display())))?;
        let running = if real { uname_release() } else { None };
        Ok(Ctx { root: canon, real, log: Vec::new(), fs, running, lock: None })
    }

    /// Serialize boot-file changes: one `nfua-bootctl` at a time works on a root
    /// (`/var/lib/nfua-boot/lock`, waits up to 10 minutes).
    pub fn lock(&mut self) -> Result<(), OpError> {
        if self.lock.is_some() {
            return Ok(());
        }
        let dir = self.fs.dir(&self.p(STATE_DIR), true).map_err(|e| OpError::Failed(format!("{STATE_DIR}: {e}")))?;
        let fd = fsx::openat(std::os::fd::AsFd::as_fd(&dir), std::ffi::OsStr::new("lock"), libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW, 0o600)
            .map_err(|e| OpError::Failed(format!("{STATE_DIR}/lock: {e}")))?;
        let f = fs::File::from(fd);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            // SAFETY: flock on our open file.
            if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return fail(format!("{STATE_DIR}/lock: {e}"));
            }
            if std::time::Instant::now() > deadline {
                return fail("another nfua-bootctl has been changing the boot files for 10 minutes; try again later");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        self.lock = Some(f);
        Ok(())
    }

    pub fn note(&mut self, s: impl Into<String>) {
        self.log.push(s.into());
    }

    /// Absolute in-root path → host path (lexical; `..` components are dropped). Every access
    /// to the result goes through the confined [`fsx::Root`].
    pub fn p(&self, abs: &str) -> PathBuf {
        let mut out = self.root.clone();
        for c in Path::new(abs).components() {
            if let Component::Normal(n) = c {
                out.push(n);
            }
        }
        out
    }

    pub fn read(&self, abs: &str) -> io::Result<Vec<u8>> {
        self.fs.read(&self.p(abs))
    }

    pub fn read_text(&self, abs: &str) -> Option<String> {
        self.read(abs).ok().and_then(|b| String::from_utf8(b).ok())
    }

    pub fn read_host(&self, host: &Path) -> io::Result<Vec<u8>> {
        self.fs.read(host)
    }

    pub fn read_host_text(&self, host: &Path) -> Option<String> {
        self.read_host(host).ok().and_then(|b| String::from_utf8(b).ok())
    }

    pub fn kind(&self, host: &Path) -> Option<fsx::Kind> {
        self.fs.kind(host)
    }

    pub fn is_dir(&self, host: &Path) -> bool {
        self.kind(host) == Some(fsx::Kind::Dir)
    }

    pub fn is_file(&self, host: &Path) -> bool {
        self.kind(host) == Some(fsx::Kind::File)
    }

    pub fn exists(&self, host: &Path) -> bool {
        self.kind(host).is_some()
    }

    /// Names in a directory with their kinds (empty when it does not exist).
    pub fn list(&self, host: &Path) -> Vec<(String, fsx::Kind)> {
        self.fs.read_dir(host).unwrap_or_default()
    }

    /// Atomic write (exclusive temp file + rename) of a host path inside the root.
    pub fn write_host(&mut self, host: &Path, data: &[u8], mode: u32) -> Result<(), OpError> {
        self.fs.write(host, data, mode).map_err(|e| OpError::Failed(format!("{}: {e}", host.display())))
    }

    pub fn write(&mut self, abs: &str, data: &[u8], mode: u32) -> Result<(), OpError> {
        let host = self.p(abs);
        self.write_host(&host, data, mode)
    }

    /// Write only when the content differs. Returns whether it wrote.
    pub fn write_if_changed(&mut self, host: &Path, data: &[u8], mode: u32) -> Result<bool, OpError> {
        if self.fs.read(host).ok().as_deref() == Some(data) {
            return Ok(false);
        }
        self.write_host(host, data, mode)?;
        Ok(true)
    }

    pub fn remove_host(&mut self, host: &Path) -> Result<bool, OpError> {
        self.fs.remove(host).map_err(|e| OpError::Failed(format!("{}: {e}", host.display())))
    }

    /// Remove a directory tree inside the root (never following symlinks).
    pub fn remove_tree(&mut self, host: &Path) -> Result<bool, OpError> {
        self.fs.remove_tree(host).map_err(|e| OpError::Failed(format!("{}: {e}", host.display())))
    }

    pub fn rename_noreplace(&mut self, from: &Path, to: &Path) -> Result<(), OpError> {
        self.fs.rename_noreplace(from, to).map_err(|e| OpError::Failed(format!("{} -> {}: {e}", from.display(), to.display())))
    }

    /// Flush the EFI partition (FAT has no journal: renames and writes must reach the disk).
    pub fn sync_esp(&mut self, esp: &Path) {
        if let Err(e) = self.fs.syncfs(esp) {
            self.note(format!("warning: could not flush the EFI partition: {e}"));
        }
    }

    /// Run an external tool on the real root; on a fake root only record it.
    pub fn run(&mut self, prog: &str, args: &[&str]) -> Result<(), OpError> {
        let line = format!("{prog} {}", args.join(" "));
        if !self.real {
            self.note(format!("not run on a fake root: {line}"));
            return Ok(());
        }
        let st = std::process::Command::new(prog).args(args).status().map_err(|e| OpError::Failed(format!("{prog}: {e}")))?;
        if !st.success() {
            return fail(format!("{line} failed ({st})"));
        }
        self.note(format!("ran: {line}"));
        Ok(())
    }

    pub fn config(&self) -> Result<BootConfig, OpError> {
        match self.read_text(config::BOOT_TOML) {
            Some(t) => BootConfig::parse(&t).map_err(OpError::Usage),
            None => usage(format!("{} is missing: run nfua-bootctl install first", config::BOOT_TOML)),
        }
    }

    pub fn esp(&self, cfg: &BootConfig) -> PathBuf {
        self.p(&cfg.esp)
    }

    /// On the real root, the ESP must be its own mounted file system: writing UKIs into an
    /// empty mount-point directory on the system partition would be silently useless.
    pub fn esp_mounted(&self, cfg: &BootConfig) -> Result<PathBuf, OpError> {
        let esp = self.esp(cfg);
        if !self.is_dir(&esp) {
            return fail(format!("EFI partition {} is not mounted", cfg.esp));
        }
        if self.real {
            let parent = esp.parent().unwrap_or(&self.root).to_path_buf();
            let (a, b) = (self.fs.dev_ino(&esp), self.fs.dev_ino(&parent));
            if let (Ok((da, _)), Ok((db, _))) = (a, b) {
                if da == db {
                    return fail(format!("EFI partition {} is not mounted (mount it first: sudo mount {})", cfg.esp, cfg.esp));
                }
            }
        }
        Ok(esp)
    }

    /// Kernel releases installed in `/boot` (`vmlinuz-<kver>`), newest first.
    pub fn installed_kernels(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .list(&self.p("/boot"))
            .into_iter()
            .filter_map(|(n, _)| n.strip_prefix("vmlinuz-").map(str::to_string))
            .filter(|k| valid_kver(k))
            .collect();
        v.sort_by(|a, b| counter::vercmp(b, a));
        v
    }

    pub fn cmdline_words(&self) -> Result<Vec<String>, OpError> {
        let dir = self.p(config::CMDLINE_DIR);
        let mut files = Vec::new();
        for (n, _) in self.list(&dir) {
            if n.strip_suffix(".conf").is_some_and(config::valid_fragment) {
                let t = self.read_host(&dir.join(&n)).map_err(|e| OpError::Usage(format!("{n}: {e}")))?;
                files.push((n, String::from_utf8_lossy(&t).into_owned()));
            }
        }
        config::compose_files(files).map_err(OpError::Usage)
    }

    pub fn snapshots(&self) -> Vec<Snapshot> {
        let dir = self.p(sdboot::SNAPSHOT_DIR);
        let mut v: Vec<Snapshot> = self
            .list(&dir)
            .into_iter()
            .filter(|(n, _)| n.ends_with(".conf"))
            .filter_map(|(n, _)| self.read_host_text(&dir.join(n)))
            .filter_map(|t| Snapshot::parse(&t).ok())
            .collect();
        v.sort_by(|a, b| b.id.cmp(&a.id));
        v
    }
}

/// Copy a directory tree inside the root (regular files and directories; symlinks skipped).
fn copy_tree(ctx: &mut Ctx, from: &Path, to: &Path, depth: u32) -> Result<(), OpError> {
    if depth > 32 {
        return fail(format!("{}: directory tree too deep", from.display()));
    }
    for (name, kind) in ctx.list(from) {
        let (src, dst) = (from.join(&name), to.join(&name));
        match kind {
            fsx::Kind::Dir => copy_tree(ctx, &src, &dst, depth + 1)?,
            fsx::Kind::File => {
                let fd = ctx.fs.open_in(&src, libc::O_RDONLY | libc::O_NOFOLLOW, 0).map_err(|e| OpError::Failed(format!("{}: {e}", src.display())))?;
                let mode = fsx::fstat(std::os::fd::AsFd::as_fd(&fd))?.st_mode & 0o7777;
                let mut data = Vec::new();
                io::Read::read_to_end(&mut fs::File::from(fd), &mut data)?;
                ctx.write_host(&dst, &data, mode)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn esp_free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and a zeroed out-struct.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Another system's boot folder on the ESP (`EFI/Microsoft`, `EFI/fedora`, ...).
pub fn foreign_os_on_esp(ctx: &Ctx, esp: &Path) -> Option<String> {
    let ours = ["boot", "ubuntu", "systemd", "linux", "nfua"];
    ctx.list(&esp.join("EFI"))
        .into_iter()
        .filter(|(_, k)| *k == fsx::Kind::Dir)
        .map(|(n, _)| n)
        .find(|n| !ours.contains(&n.to_ascii_lowercase().as_str()))
}

/// GOP mode of the firmware framebuffer, as the kernel saw it (`fb0`).
pub fn detect_splash_mode(ctx: &Ctx) -> Option<(u32, u32)> {
    if let Some(m) = ctx.read_text("/sys/class/graphics/fb0/modes") {
        if let Some(first) = m.lines().next() {
            let mode = first.split(':').nth(1).unwrap_or(first);
            let wh: String = mode.chars().take_while(|c| c.is_ascii_digit() || *c == 'x').collect();
            if let Some(r) = nfua_bootlogo::parse_mode(&wh) {
                return Some(r);
            }
        }
    }
    ctx.read_text("/sys/class/graphics/fb0/virtual_size").and_then(|s| nfua_bootlogo::parse_mode(&s))
}

// ---------------------------------------------------------------------------------------------
// install

#[derive(Debug, Clone)]
pub struct InstallOpts {
    pub esp: String,
    pub mode: Option<Mode>,
    /// `Some(true)` UEFI, `Some(false)` BIOS, `None` detect (`/sys/firmware/efi` in the root).
    pub uefi: Option<bool>,
    pub esp_uuid: Option<String>,
    pub root_uuid: Option<String>,
    pub root_fs: String,
    /// Btrfs subvolume of `/` (`None` = `@` on btrfs; `Some("")` = no subvolume).
    pub subvol: Option<String>,
    pub luks: bool,
    pub dual_boot: bool,
    pub splash_mode: Option<(u32, u32)>,
    pub esp_free: Option<u64>,
    pub sb_kernel: SbKernel,
    /// Broad start-up image (`MODULES=most`) instead of the lean one: the installer's fallback
    /// when a lean image cannot be built.
    pub initrd_full: bool,
}

impl Default for InstallOpts {
    fn default() -> Self {
        InstallOpts {
            esp: "/boot/efi".into(),
            mode: None,
            uefi: None,
            esp_uuid: None,
            root_uuid: None,
            root_fs: "btrfs".into(),
            subvol: None,
            luks: false,
            dual_boot: false,
            splash_mode: None,
            esp_free: None,
            sb_kernel: SbKernel::Generic,
            initrd_full: false,
        }
    }
}

fn uuid_ok(u: &str) -> bool {
    !u.is_empty() && u.len() <= 64 && u.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

pub fn install(ctx: &mut Ctx, o: &InstallOpts) -> Result<BootConfig, OpError> {
    if !o.esp.starts_with('/') || o.esp.contains("..") {
        return usage("--esp must be an absolute path");
    }
    let uefi = o.uefi.unwrap_or_else(|| efivar::is_uefi(&ctx.root));
    let esp = ctx.p(&o.esp);
    let foreign = if uefi { foreign_os_on_esp(ctx, &esp) } else { None };
    let free = o.esp_free.or_else(|| if uefi && ctx.is_dir(&esp) { esp_free_bytes(&esp) } else { None });
    let auto = config::choose_mode(uefi, free, o.dual_boot || foreign.is_some());
    let mode = match o.mode {
        None => auto,
        Some(Mode::SdBoot) if !uefi => return usage("systemd-boot mode needs UEFI firmware"),
        Some(Mode::SdBoot) if free.is_some_and(|f| f < config::SDBOOT_MIN_ESP_FREE) => {
            return usage(format!(
                "the EFI partition has {} MiB free; systemd-boot mode needs {} MiB (use grub-lean)",
                free.unwrap_or(0) >> 20,
                config::SDBOOT_MIN_ESP_FREE >> 20
            ))
        }
        Some(Mode::Bios) if uefi => return usage("bios mode on UEFI firmware: use grub-lean"),
        Some(m) => m,
    };
    if let Some(n) = &foreign {
        ctx.note(format!("another system's boot folder on the EFI partition: EFI/{n}"));
    }
    if let Some(u) = &o.esp_uuid {
        if !uuid_ok(u) {
            return usage(format!("bad ESP volume id {u:?}"));
        }
    }
    let previous = ctx.config().ok();
    let cfg = BootConfig {
        mode,
        esp: o.esp.clone(),
        esp_uuid: o.esp_uuid.clone(),
        initrd: if o.initrd_full { "full" } else { "lean" }.into(),
        secure_boot_kernel: o.sb_kernel,
        splash_mode: o.splash_mode.or_else(|| detect_splash_mode(ctx)).unwrap_or((1920, 1080)),
        luks: o.luks,
        dual_boot: o.dual_boot || foreign.is_some(),
        timeout: 0,
        default_entry: "nfua-*".into(),
    };
    let leaving = previous.filter(|p| p.mode == Mode::SdBoot && mode != Mode::SdBoot);
    if let Some(prev) = &leaving {
        // never leave the ESP without a working GRUB handoff: grub-install's config must be there
        let pesp = ctx.esp(prev);
        let ours = ctx.read_host_text(&pesp.join(grub::ROUTER_REL)).is_some_and(|t| t.starts_with(grub::ROUTER_HEADER));
        if ours && ctx.read_host(&pesp.join(grub::ORIG_REL)).is_err() {
            return usage(format!(
                "{} is missing, so EFI/ubuntu/grub.cfg cannot be given back to GRUB: run grub-install first, then this again",
                grub::ORIG_REL
            ));
        }
    }
    if let Some(prev) = leaving {
        leave_sdboot(ctx, &prev)?;
    }
    // the panic fallback record goes into every lean start-up image built from now on, so it
    // exists before the first one is built
    write_oneshot_record(ctx, &cfg)?;

    // lean (or, on request, broad) start-up image
    for (path, text, mode) in assets::INITRAMFS {
        let text = if o.initrd_full && path == assets::LEAN_CONF.0 { assets::BROAD_CONF } else { text };
        ctx.write(path, text.as_bytes(), mode)?;
    }
    for (file, keys) in [
        ("/etc/default/amd64-microcode", vec![("AMD64UCODE_INITRAMFS", "auto".to_string())]),
        ("/etc/default/intel-microcode", vec![("IUCODE_TOOL_INITRAMFS", "auto".to_string()), ("IUCODE_TOOL_SCANCPUS", "yes".to_string())]),
    ] {
        let old = ctx.read_text(file).unwrap_or_default();
        let new = grub::set_keys(&old, &keys);
        if new != old {
            ctx.write(file, new.as_bytes(), 0o644)?;
        }
    }
    let modules_file = "/etc/initramfs-tools/modules";
    let old = ctx.read_text(modules_file).unwrap_or_default();
    let new = luks_modules(&old, o.luks);
    if new != old {
        ctx.write(modules_file, new.as_bytes(), 0o644)?;
    }

    // kernel command line
    if let Some(u) = &o.root_uuid {
        if !uuid_ok(u) {
            return usage(format!("bad root file system UUID {u:?}"));
        }
        let mut line = format!("root=UUID={u}");
        let sv = match o.subvol.as_deref() {
            Some("") => None,
            Some(v) => Some(v.to_string()),
            None => (o.root_fs == "btrfs").then(|| "@".to_string()),
        };
        if let Some(sv) = sv {
            if !sdboot::valid_subvol(&sv) {
                return usage(format!("bad subvolume {sv:?}"));
            }
            line.push_str(&format!(" rootflags=subvol={sv}"));
        }
        line.push_str(" ro\n");
        ctx.write("/etc/nfua/boot/cmdline.d/10-root.conf", format!("# NFUA OS system partition (nfua-bootctl install)\n{line}").as_bytes(), 0o644)?;
    }
    let (pol_path, pol_text, pol_mode) = assets::CMDLINE_POLICY;
    if !ctx.exists(&ctx.p(pol_path)) {
        ctx.write(pol_path, pol_text.as_bytes(), pol_mode)?;
    }
    let luks_frag = ctx.p("/etc/nfua/boot/cmdline.d/80-luks.conf");
    if o.luks {
        ctx.write_host(&luks_frag, b"# Encrypted system: the passphrase screen needs the boot splash.\nsplash\n", 0o644)?;
    } else {
        ctx.remove_host(&luks_frag)?;
    }
    write_cmdline_outputs(ctx)?;

    match mode {
        Mode::SdBoot => {
            let data = ctx.read(SDBOOT_EFI).map_err(|e| OpError::Failed(format!("{SDBOOT_EFI}: {e} (install systemd-boot-efi)")))?;
            ctx.write_host(&esp.join(sdboot::SDBOOT_REL), &data, 0o644)?;
            ctx.write_host(&esp.join(sdboot::LOADER_CONF_REL), sdboot::render_loader_conf(cfg.timeout, &cfg.default_entry).as_bytes(), 0o644)?;
        }
        Mode::GrubLean | Mode::Bios => {
            let old = ctx.read_text("/etc/default/grub").unwrap_or_default();
            let new = grub::set_keys(&old, &grub::fast_grub_keys(cfg.dual_boot, cfg.timeout, mode == Mode::Bios));
            ctx.write("/etc/default/grub", new.as_bytes(), 0o644)?;
            if mode == Mode::Bios {
                let (w, h) = cfg.splash_mode;
                let png = nfua_bootlogo::render_png(w, h, &nfua_bootlogo::Logo::for_screen(w, h)).map_err(OpError::Failed)?;
                ctx.write(grub::GRUB_BACKGROUND, &png, 0o644)?;
            }
        }
    }
    write_grub_scripts(ctx, mode)?;
    // the mode is committed last, after the transition and every file above are in place
    ctx.write(config::BOOT_TOML, cfg.render().as_bytes(), 0o644)?;
    ctx.note(format!("boot mode: {}", mode.as_str()));
    sync(ctx)?;
    ctx.note("next: build the start-up images (update-initramfs -u -k all), then nfua-bootctl kernel-added --all");
    Ok(cfg)
}

/// grub.d scripts per mode: the Secure Boot default switch in every UEFI mode (also the GRUB
/// menu systemd-boot mode falls back to), the all-drivers entry in the GRUB modes.
fn write_grub_scripts(ctx: &mut Ctx, mode: Mode) -> Result<(), OpError> {
    for (asset, wanted) in [(assets::GRUB_SB_ROUTER, mode != Mode::Bios), (assets::GRUB_FULL_ENTRY, mode.is_grub())] {
        let host = ctx.p(asset.0);
        if wanted {
            ctx.write_if_changed(&host, asset.1.as_bytes(), asset.2)?;
        } else {
            ctx.remove_host(&host)?;
        }
    }
    Ok(())
}

/// Switching away from systemd-boot mode: give the ESP back to GRUB (restore grub-install's
/// `EFI/ubuntu/grub.cfg`) and remove our systemd-boot files, so nothing stale can start.
fn leave_sdboot(ctx: &mut Ctx, prev: &BootConfig) -> Result<(), OpError> {
    let esp = ctx.esp(prev);
    let router = esp.join(grub::ROUTER_REL);
    let orig = esp.join(grub::ORIG_REL);
    if ctx.read_host_text(&router).is_some_and(|t| t.starts_with(grub::ROUTER_HEADER)) {
        match ctx.read_host(&orig) {
            Ok(data) => {
                ctx.write_host(&router, &data, 0o644)?;
                ctx.remove_host(&orig)?;
                ctx.note("restored grub-install's EFI/ubuntu/grub.cfg");
            }
            Err(e) => return fail(format!("{}: {e}; run grub-install first", grub::ORIG_REL)),
        }
    }
    for (file, ..) in list_ukis(ctx, prev) {
        ctx.remove_host(&uki_dir(ctx, prev).join(file))?;
    }
    let entries = esp.join(sdboot::ENTRIES_REL);
    for (n, _) in ctx.list(&entries) {
        if (n.starts_with("nfua-") || n.starts_with("snap-nfua-")) && n.ends_with(".conf") {
            ctx.remove_host(&entries.join(&n))?;
        }
    }
    ctx.remove_tree(&esp.join(sdboot::KERNEL_DIR_REL))?;
    let loader = esp.join(sdboot::LOADER_CONF_REL);
    if ctx.read_host_text(&loader).is_some_and(|t| t.starts_with("# NFUA OS (nfua-bootctl)")) {
        ctx.remove_host(&loader)?;
        ctx.remove_host(&esp.join(sdboot::SDBOOT_REL))?;
    }
    ctx.remove_host(&ctx.p(ONESHOT_VAR))?;
    ctx.note("systemd-boot files removed from the EFI partition");
    Ok(())
}

/// `/etc/initramfs-tools/modules` with the passphrase-keyboard block added (LUKS) or removed.
pub fn luks_modules(old: &str, luks: bool) -> String {
    let mut out = String::new();
    let mut skip = false;
    for l in old.lines() {
        if l == assets::LUKS_MODULES_BEGIN {
            skip = true;
            continue;
        }
        if skip {
            if l == assets::LUKS_MODULES_END {
                skip = false;
            }
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    if luks {
        out.push_str(assets::LUKS_MODULES_BEGIN);
        out.push('\n');
        for m in assets::LUKS_KEYBOARD_MODULES {
            out.push_str(m);
            out.push('\n');
        }
        out.push_str(assets::LUKS_MODULES_END);
        out.push('\n');
    }
    out
}

/// `/etc/kernel/cmdline` and the GRUB drop-in from the fragments.
pub fn write_cmdline_outputs(ctx: &mut Ctx) -> Result<Vec<String>, OpError> {
    let words = ctx.cmdline_words()?;
    let line = format!("{}\n", words.join(" "));
    let host = ctx.p(config::KERNEL_CMDLINE);
    ctx.write_if_changed(&host, line.as_bytes(), 0o644)?;
    let host = ctx.p(config::GRUB_CMDLINE_CFG);
    ctx.write_if_changed(&host, config::render_grub_cmdline_cfg(&words).as_bytes(), 0o644)?;
    Ok(words)
}

// ---------------------------------------------------------------------------------------------
// kernels and images

fn os_release(ctx: &Ctx) -> String {
    ctx.read_text("/etc/os-release")
        .or_else(|| ctx.read_text("/usr/lib/os-release"))
        .unwrap_or_else(|| "NAME=\"NFUA OS\"\nID=nfua\n".into())
}

fn uki_dir(ctx: &Ctx, cfg: &BootConfig) -> PathBuf {
    ctx.esp(cfg).join(sdboot::UKI_DIR_REL)
}

/// Our UKIs on the ESP: `(file name, kver, flavor, counter)`.
pub fn list_ukis(ctx: &Ctx, cfg: &BootConfig) -> Vec<(String, String, Flavor, Counted)> {
    let mut v: Vec<_> = ctx
        .list(&uki_dir(ctx, cfg))
        .into_iter()
        .filter(|(_, k)| *k == fsx::Kind::File)
        .filter_map(|(n, _)| counter::parse_uki(&n).map(|(k, f, c)| (n, k, f, c)))
        .collect();
    v.sort_by(|a, b| counter::vercmp(&b.1, &a.1).then(a.0.cmp(&b.0)));
    v
}

fn full_initrd_path(kver: &str) -> String {
    format!("{STATE_DIR}/initrd-full-{kver}")
}

/// Build one UKI and put it on the ESP. Lean images get a fresh boot counter.
pub fn build_uki(ctx: &mut Ctx, cfg: &BootConfig, kver: &str, flavor: Flavor, linux_abs: &str, initrd_abs: &str) -> Result<String, OpError> {
    let stub = ctx.read(STUB).map_err(|e| OpError::Failed(format!("{STUB}: {e} (install systemd-boot-efi)")))?;
    let linux = ctx.read(linux_abs).map_err(|e| OpError::Failed(format!("{linux_abs}: {e}")))?;
    let initrd = ctx.read(initrd_abs).map_err(|e| OpError::Failed(format!("{initrd_abs}: {e}")))?;
    let mut words = ctx.cmdline_words()?;
    config::push_word(&mut words, format!("nfua.boot={}", if flavor == Flavor::Full { "full" } else { "lean" }));
    let osrel = uki::osrel_for(&os_release(ctx), kver, flavor);
    let (w, h) = cfg.splash_mode;
    let splash = nfua_bootlogo::render_bmp(&nfua_bootlogo::Logo::for_screen(w, h));
    let img = uki::build(&uki::UkiParts {
        stub: &stub,
        linux: &linux,
        initrd: &initrd,
        cmdline: &words.join(" "),
        osrel: osrel.as_bytes(),
        uname: Some(kver),
        splash: Some(&splash),
        ucode: None,
    })
    .map_err(OpError::Failed)?;
    // never publish an image that does not pass the structural check
    uki::check_image(&img).map_err(|e| OpError::Failed(format!("{kver}: {e}; nothing was written")))?;
    let name = match flavor {
        Flavor::Lean => counter::uki_file(kver, Flavor::Lean, Some(counter::INITIAL_TRIES)),
        Flavor::Full => counter::uki_file(kver, Flavor::Full, None),
    };
    let dir = uki_dir(ctx, cfg);
    ctx.write_host(&dir.join(&name), &img, 0o644)?;
    // drop the other copies of this kernel + flavour (older counters, blessed name)
    for (file, k, f, _) in list_ukis(ctx, cfg) {
        if k == kver && f == flavor && file != name {
            ctx.remove_host(&dir.join(&file))?;
        }
    }
    ctx.note(format!("{}: {name} ({} MiB)", sdboot::UKI_DIR_REL, img.len().div_ceil(1 << 20)));
    Ok(name)
}

/// Copy a kernel + start-up image byte for byte to `$ESP/nfua/<kver>/`.
fn copy_kernel_pair(ctx: &mut Ctx, cfg: &BootConfig, kver: &str, linux_abs: &str, initrd_abs: &str) -> Result<(), OpError> {
    let dir = ctx.esp(cfg).join(sdboot::KERNEL_DIR_REL).join(kver);
    let linux = ctx.read(linux_abs).map_err(|e| OpError::Failed(format!("{linux_abs}: {e}")))?;
    let initrd = ctx.read(initrd_abs).map_err(|e| OpError::Failed(format!("{initrd_abs}: {e}")))?;
    let a = ctx.write_if_changed(&dir.join("linux"), &linux, 0o644)?;
    let b = ctx.write_if_changed(&dir.join("initrd"), &initrd, 0o644)?;
    if a || b {
        ctx.note(format!("{}/{kver}: kernel and start-up image copied", sdboot::KERNEL_DIR_REL));
    }
    Ok(())
}

/// Copy of `/etc/initramfs-tools` with `MODULES=most` for the fallback image.
pub fn prepare_full_confdir(ctx: &mut Ctx) -> Result<PathBuf, OpError> {
    let dst = ctx.p(FULL_CONFDIR);
    ctx.remove_tree(&dst)?;
    let src = ctx.p("/etc/initramfs-tools");
    if ctx.is_dir(&src) {
        copy_tree(ctx, &src, &dst, 0)?;
    }
    ctx.write_host(&dst.join("conf.d/90-nfua-lean.conf"), assets::FULL_CONF.as_bytes(), 0o644)?;
    Ok(dst)
}

/// GRUB modes: full-driver start-up image the `11_nfua_full` menu entry starts.
pub const GRUB_FULL_PREFIX: &str = "/boot/nfua-initrd-full-";

/// GRUB modes: the kernel of the all-drivers entry (the newest NFUA kernel, else the newest).
pub fn grub_fallback_kver(installed: &[String]) -> Option<String> {
    installed.iter().find(|k| !is_generic(k)).or_else(|| installed.first()).cloned()
}

/// GRUB modes: build the full-driver image (`MODULES=most`) for the all-drivers menu entry,
/// then remove the other kernels' ones. A failure is a warning: the normal entries still work.
fn grub_fallback(ctx: &mut Ctx, rebuild: Option<&str>) -> Result<(), OpError> {
    let Some(k) = grub_fallback_kver(&ctx.installed_kernels()) else {
        return Ok(());
    };
    let out_abs = format!("{GRUB_FULL_PREFIX}{k}");
    let out = ctx.p(&out_abs);
    if rebuild == Some(k.as_str()) || !ctx.is_file(&out) {
        let confdir = prepare_full_confdir(ctx)?.to_string_lossy().to_string();
        if ctx.real {
            let tmp = ctx.p(&format!("/boot/.nfua-initrd-full-{k}.new"));
            ctx.remove_host(&tmp)?;
            let built = ctx.run("mkinitramfs", &["-d", &confdir, "-o", &tmp.to_string_lossy(), &k]).and_then(|()| {
                ctx.fs.chmod(&tmp, 0o600).and_then(|()| ctx.fs.rename_replace(&tmp, &out)).map_err(|e| OpError::Failed(format!("{out_abs}: {e}")))
            });
            if let Err(e) = built {
                let _ = ctx.remove_host(&tmp);
                ctx.note(format!("warning: the all-drivers start-up image for {k} was not built ({e}); run: sudo nfua-bootctl kernel-added {k}"));
                return Ok(());
            }
            ctx.note(format!("{out_abs}: all-drivers start-up image (GRUB menu entry 'NFUA OS (all drivers)')"));
        } else {
            ctx.note(format!("not run on a fake root: mkinitramfs -d {FULL_CONFDIR} -o {out_abs} {k}"));
        }
    }
    // older ones go once the current one exists
    if ctx.is_file(&out) {
        let boot = ctx.p("/boot");
        for (n, _) in ctx.list(&boot) {
            if n.strip_prefix("nfua-initrd-full-").is_some_and(|o| o != k) && ctx.remove_host(&boot.join(&n))? {
                ctx.note(format!("removed /boot/{n}"));
            }
        }
    }
    Ok(())
}

pub fn kernel_added(ctx: &mut Ctx, kver: &str, image: Option<&str>) -> Result<(), OpError> {
    if !valid_kver(kver) {
        return usage(format!("bad kernel version {kver:?}"));
    }
    let cfg = ctx.config()?;
    if cfg.mode.is_grub() {
        ctx.note(format!("{}: GRUB mode, update-grub adds {kver}", cfg.mode.as_str()));
        return grub_fallback(ctx, Some(kver));
    }
    add_one(ctx, &cfg, kver, image)?;
    sync(ctx)
}

pub fn kernel_added_all(ctx: &mut Ctx) -> Result<(), OpError> {
    let cfg = ctx.config()?;
    if cfg.mode.is_grub() {
        ctx.note(format!("{}: GRUB mode, update-grub adds the kernels", cfg.mode.as_str()));
        return grub_fallback(ctx, None);
    }
    let kernels = ctx.installed_kernels();
    if kernels.is_empty() {
        return fail("no kernels in /boot");
    }
    // only what the pruner keeps: the newest two of each family and the running kernel
    let mut keep: Vec<String> = kernels
        .iter()
        .filter(|k| !is_generic(k))
        .take(2)
        .chain(kernels.iter().filter(|k| is_generic(k)).take(2))
        .cloned()
        .collect();
    if let Some(r) = ctx.running.clone().filter(|r| kernels.contains(r) && !keep.contains(r)) {
        keep.push(r);
    }
    for k in keep {
        if !ctx.exists(&ctx.p(&format!("/boot/initrd.img-{k}"))) {
            ctx.note(format!("{k}: no start-up image yet, skipped"));
            continue;
        }
        add_one(ctx, &cfg, &k, None)?;
    }
    sync(ctx)
}

fn add_one(ctx: &mut Ctx, cfg: &BootConfig, kver: &str, image: Option<&str>) -> Result<(), OpError> {
    let linux = image.map(str::to_string).unwrap_or_else(|| format!("/boot/vmlinuz-{kver}"));
    let initrd = format!("/boot/initrd.img-{kver}");
    if is_generic(kver) {
        if cfg.luks {
            ctx.note(format!("{kver}: encrypted system, the Canonical kernel starts from /boot through GRUB (no unauthenticated start-up image on the EFI partition)"));
        } else {
            copy_kernel_pair(ctx, cfg, kver, &linux, &initrd)?;
        }
        return Ok(());
    }
    build_uki(ctx, cfg, kver, Flavor::Lean, &linux, &initrd)?;
    let newest_nfua = ctx.installed_kernels().into_iter().find(|k| !is_generic(k));
    if newest_nfua.as_deref() == Some(kver) {
        let full = full_initrd_path(kver);
        if ctx.real {
            let confdir = prepare_full_confdir(ctx)?;
            let confdir = confdir.to_string_lossy().to_string();
            let out = ctx.p(&full).to_string_lossy().to_string();
            ctx.run("mkinitramfs", &["-d", &confdir, "-o", &out, kver])?;
        } else {
            prepare_full_confdir(ctx)?;
            ctx.note(format!("not run on a fake root: mkinitramfs -d {FULL_CONFDIR} -o {full} {kver}"));
        }
        if ctx.exists(&ctx.p(&full)) {
            build_uki(ctx, cfg, kver, Flavor::Full, &linux, &full)?;
        }
    }
    if wants_pair(ctx, cfg, kver) {
        copy_kernel_pair(ctx, cfg, kver, &linux, &initrd)?;
    }
    Ok(())
}

/// An NFUA kernel gets a byte-exact copy on the ESP when it is the Secure Boot kernel or a
/// restore snapshot boots it (snapshot entries use that stable, uncounted copy).
fn wants_pair(ctx: &Ctx, cfg: &BootConfig, kver: &str) -> bool {
    (cfg.secure_boot_kernel == SbKernel::Nfua && !cfg.luks) || snapshot_pair_refs(ctx, cfg).contains(kver)
}

/// Kernel copies the snapshots need on the ESP: each snapshot's NFUA kernel, and its signed
/// kernel unless the system is encrypted (no Secure Boot route from the ESP then).
fn snapshot_pair_refs(ctx: &Ctx, cfg: &BootConfig) -> BTreeSet<String> {
    ctx.snapshots().into_iter().flat_map(|s| std::iter::once(s.kver).chain(s.sb_kver.filter(|_| !cfg.luks))).collect()
}

pub fn initrd_updated(ctx: &mut Ctx, kver: &str, initrd: &str) -> Result<(), OpError> {
    if !valid_kver(kver) {
        return usage(format!("bad kernel version {kver:?}"));
    }
    if !initrd.starts_with('/') || initrd.contains("..") {
        return usage("start-up image path must be absolute");
    }
    let cfg = ctx.config()?;
    if cfg.mode.is_grub() {
        return Ok(());
    }
    let linux = format!("/boot/vmlinuz-{kver}");
    if is_generic(kver) {
        if !cfg.luks {
            copy_kernel_pair(ctx, &cfg, kver, &linux, initrd)?;
        }
    } else {
        build_uki(ctx, &cfg, kver, Flavor::Lean, &linux, initrd)?;
        if wants_pair(ctx, &cfg, kver) {
            copy_kernel_pair(ctx, &cfg, kver, &linux, initrd)?;
        }
    }
    sync(ctx)
}

/// Kernel releases the restore snapshots still boot.
pub fn snapshot_refs(ctx: &Ctx) -> BTreeSet<String> {
    ctx.snapshots().into_iter().flat_map(|s| std::iter::once(s.kver).chain(s.sb_kver)).collect()
}

pub fn kernel_removed(ctx: &mut Ctx, kver: &str) -> Result<(), OpError> {
    if !valid_kver(kver) {
        return usage(format!("bad kernel version {kver:?}"));
    }
    let cfg = ctx.config()?;
    if cfg.mode.is_grub() {
        let full = ctx.p(&format!("{GRUB_FULL_PREFIX}{kver}"));
        if ctx.remove_host(&full)? {
            ctx.note(format!("removed {GRUB_FULL_PREFIX}{kver}"));
        }
        return grub_fallback(ctx, None);
    }
    if snapshot_refs(ctx).contains(kver) {
        ctx.note(format!("{kver}: kept on the EFI partition, a restore snapshot still boots it"));
    }
    // the same retention rules as every sync: the files go only if nothing protects them
    sync(ctx)
}

// ---------------------------------------------------------------------------------------------
// sync

fn esp_kernel_dirs(ctx: &Ctx, cfg: &BootConfig) -> Vec<String> {
    let base = ctx.esp(cfg).join(sdboot::KERNEL_DIR_REL);
    let mut v: Vec<String> = ctx
        .list(&base)
        .into_iter()
        .filter(|(k, kind)| *kind == fsx::Kind::Dir && valid_kver(k))
        .filter(|(k, _)| ctx.is_file(&base.join(k).join("linux")) && ctx.is_file(&base.join(k).join("initrd")))
        .map(|(k, _)| k)
        .collect();
    v.sort_by(|a, b| counter::vercmp(b, a));
    v
}

/// What stays on the EFI partition (kernel releases per kind of file).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keep {
    pub lean: BTreeSet<String>,
    pub full: BTreeSet<String>,
    /// `$ESP/nfua/<kver>` copies.
    pub pairs: BTreeSet<String>,
}

/// The one retention policy (every sync, kernel removal included). Kept:
/// - the running kernel's files, whatever else happens;
/// - lean images: the newest two installed NFUA kernels that have one, and the newest blessed
///   (known-good) one;
/// - the full-driver image of the newest installed kernel that has one (an older one stays until
///   the newer exists);
/// - Canonical kernel copies: the newest two installed ones that carry a signature;
/// - NFUA kernel copies for the Secure Boot path (the newest two), and the kernel copy of every
///   restore snapshot.
///
/// `None` (nothing is pruned) when `/boot` lists no kernel (a separate `/boot` not mounted,
/// a rescue chroot) or does not list the running kernel.
pub fn retention(ctx: &mut Ctx, cfg: &BootConfig) -> Option<Keep> {
    let installed = ctx.installed_kernels();
    if installed.is_empty() {
        ctx.note("no kernels in /boot (is /boot mounted?): nothing is removed from the EFI partition");
        return None;
    }
    let running = ctx.running.clone();
    if let Some(r) = &running {
        if !installed.contains(r) {
            ctx.note(format!("the running kernel {r} is not in /boot: nothing is removed from the EFI partition"));
            return None;
        }
    }
    let refs = snapshot_pair_refs(ctx, cfg);
    let ukis = list_ukis(ctx, cfg);
    let has = |k: &str, f: Flavor| ukis.iter().any(|u| u.1 == k && u.2 == f);
    let nfua: Vec<&String> = installed.iter().filter(|k| !is_generic(k)).collect();
    let mut keep = Keep::default();
    keep.lean.extend(nfua.iter().filter(|k| has(k, Flavor::Lean)).take(2).map(|k| k.to_string()));
    if let Some(good) = nfua.iter().find(|k| ukis.iter().any(|u| u.1 == ***k && u.2 == Flavor::Lean && u.3.left.is_none())) {
        keep.lean.insert(good.to_string());
    }
    // full-driver image: the newest installed kernel's; with none, the newest one there is
    // (an old fallback is better than none until a new one is built)
    match nfua.iter().find(|k| has(k, Flavor::Full)) {
        Some(f) => {
            keep.full.insert(f.to_string());
        }
        None => keep.full.extend(ukis.iter().find(|u| u.2 == Flavor::Full).map(|u| u.1.clone())),
    }
    let kdirs = esp_kernel_dirs(ctx, cfg);
    let present = |k: &String| kdirs.contains(k);
    let signed = |k: &String| ctx.read_host(&ctx.esp(cfg).join(sdboot::KERNEL_DIR_REL).join(k).join("linux")).is_ok_and(|d| crate::pe::has_signature(&d));
    if !cfg.luks {
        keep.pairs.extend(installed.iter().filter(|k| is_generic(k) && present(k) && signed(k)).take(2).cloned());
    }
    if cfg.secure_boot_kernel == SbKernel::Nfua && !cfg.luks {
        keep.pairs.extend(nfua.iter().filter(|k| present(k)).take(2).map(|k| k.to_string()));
    }
    if let Some(r) = &running {
        keep.lean.insert(r.clone());
        keep.full.insert(r.clone());
        if !(cfg.luks && is_generic(r)) {
            keep.pairs.insert(r.clone());
        }
    }
    // restore snapshots boot their kernel's stable copy
    keep.pairs.extend(refs);
    Some(keep)
}

/// Remove what the retention policy does not keep. Runs after the new files, entries and the
/// router are written, so nothing still routes to a removed file.
fn prune(ctx: &mut Ctx, cfg: &BootConfig, keep: &Keep) -> Result<(), OpError> {
    let dir = uki_dir(ctx, cfg);
    for (file, k, f, _) in list_ukis(ctx, cfg) {
        let kept = match f {
            Flavor::Lean => keep.lean.contains(&k),
            Flavor::Full => keep.full.contains(&k),
        };
        if !kept && ctx.remove_host(&dir.join(&file))? {
            ctx.note(format!("pruned {}/{file}", sdboot::UKI_DIR_REL));
        }
    }
    for k in esp_kernel_dirs(ctx, cfg) {
        if !keep.pairs.contains(&k) {
            let kd = ctx.esp(cfg).join(sdboot::KERNEL_DIR_REL).join(&k);
            if ctx.remove_tree(&kd)? {
                ctx.note(format!("pruned {}/{k}", sdboot::KERNEL_DIR_REL));
            }
        }
    }
    Ok(())
}

/// Snapshot entry file name: outside the `nfua-*` default pattern, so systemd-boot never starts
/// an old snapshot on its own.
pub fn snapshot_entry_name(id: &str) -> String {
    format!("snap-nfua-{id}.conf")
}

/// Render everything on the ESP from the current state: signed loaders, systemd-boot, its
/// config and entries, the Secure Boot router, the one-shot fallback record; then prune.
pub fn sync(ctx: &mut Ctx) -> Result<(), OpError> {
    let cfg = ctx.config()?;
    write_cmdline_outputs(ctx)?;
    write_grub_scripts(ctx, cfg.mode)?;
    if cfg.mode.is_grub() {
        return Ok(());
    }
    let esp = ctx.esp_mounted(&cfg)?;
    sweep_tmp(ctx, &esp)?;
    // signed loaders (only where grub-install already set up EFI/ubuntu)
    if ctx.is_dir(&esp.join("EFI/ubuntu")) {
        for (dst, cands) in SIGNED_LOADERS {
            if let Some(data) = cands.iter().find_map(|c| ctx.read(c).ok()) {
                if ctx.write_if_changed(&esp.join(dst), &data, 0o644)? {
                    ctx.note(format!("updated {dst}"));
                }
            }
        }
    }
    if let Ok(data) = ctx.read(SDBOOT_EFI) {
        if ctx.write_if_changed(&esp.join(sdboot::SDBOOT_REL), &data, 0o644)? {
            ctx.note(format!("updated {}", sdboot::SDBOOT_REL));
        }
    }
    ctx.write_if_changed(&esp.join(sdboot::LOADER_CONF_REL), sdboot::render_loader_conf(cfg.timeout, &cfg.default_entry).as_bytes(), 0o644)?;
    write_oneshot_record(ctx, &cfg)?;

    // stable copies for the snapshots' kernels (their entries never name a counted file)
    for s in ctx.snapshots() {
        let k = s.kver.clone();
        let have = esp_kernel_dirs(ctx, &cfg).contains(&k);
        let (linux, initrd) = (format!("/boot/vmlinuz-{k}"), format!("/boot/initrd.img-{k}"));
        if !have && ctx.is_file(&ctx.p(&linux)) && ctx.is_file(&ctx.p(&initrd)) {
            copy_kernel_pair(ctx, &cfg, &k, &linux, &initrd)?;
        }
    }

    let keep = retention(ctx, &cfg);
    let kept = |k: &String| keep.as_ref().is_none_or(|kp| kp.pairs.contains(k));
    let words = ctx.cmdline_words()?;
    let kdirs: Vec<String> = esp_kernel_dirs(ctx, &cfg).into_iter().filter(|k| kept(k)).collect();
    let entries = esp.join(sdboot::ENTRIES_REL);

    // Type #1 entries for the Canonical kernels (selectable from the systemd-boot menu)
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    let plain: Vec<String> = config::sb_words(&words);
    for k in kdirs.iter().filter(|k| is_generic(k)) {
        let name = format!("nfua-generic-{k}.conf");
        let e = Type1 {
            title: format!("NFUA OS (Canonical kernel {k})"),
            sort_key: "nfua-z-generic".into(),
            version: k.clone(),
            payload: Payload::Kernel { linux: format!("/nfua/{k}/linux"), initrd: format!("/nfua/{k}/initrd") },
            options: plain.clone(),
        };
        ctx.write_if_changed(&entries.join(&name), sdboot::render_entry(&e).as_bytes(), 0o644)?;
        wanted.insert(name);
    }
    // snapshot entries: the snapshot kernel's stable copy with the snapshot's root
    for s in ctx.snapshots() {
        if !kdirs.contains(&s.kver) {
            ctx.note(format!("snapshot {}: no kernel copy for {} on the EFI partition", s.id, s.kver));
            continue;
        }
        let name = snapshot_entry_name(&s.id);
        let e = Type1 {
            title: format!("NFUA OS: {}", s.title),
            sort_key: "nfua-y-snap".into(),
            version: s.id.clone(),
            payload: Payload::Kernel { linux: format!("/nfua/{}/linux", s.kver), initrd: format!("/nfua/{}/initrd", s.kver) },
            options: s.cmdline(&words),
        };
        ctx.write_if_changed(&entries.join(&name), sdboot::render_entry(&e).as_bytes(), 0o644)?;
        wanted.insert(name);
    }
    for (n, _) in ctx.list(&entries) {
        let ours = n.starts_with("nfua-generic-") || n.starts_with("nfua-snap-") || n.starts_with("snap-nfua-");
        if ours && n.ends_with(".conf") && !wanted.contains(&n) {
            ctx.remove_host(&entries.join(&n))?;
        }
    }

    // Secure Boot router
    publish_router(ctx, &cfg, &esp, &kdirs)?;

    // everything new is in place: now remove what is no longer kept
    if let Some(k) = &keep {
        prune(ctx, &cfg, k)?;
    }
    if let Some(free) = esp_free_bytes(&esp) {
        if free < 48 << 20 {
            ctx.note(format!("warning: only {} MiB left on the EFI partition", free >> 20));
        }
    }
    ctx.sync_esp(&esp);
    Ok(())
}

/// systemd-boot one-shot entry the lean image's panic script sets: a stable pattern that
/// matches whichever full-driver image is on the ESP (systemd-boot matches one-shot entries as
/// a pattern against the entry ids, newest first), so the record never names a pruned file.
pub const ONESHOT_PATTERN: &str = "nfua-*-full.efi";

/// The one-shot fallback record (efivarfs bytes) for the lean start-up image. Written in
/// systemd-boot mode before any start-up image is built, removed in the GRUB modes.
fn write_oneshot_record(ctx: &mut Ctx, cfg: &BootConfig) -> Result<(), OpError> {
    let var = ctx.p(ONESHOT_VAR);
    if cfg.mode == Mode::SdBoot {
        ctx.write_if_changed(&var, &efivar::encode_string(efivar::ATTR_NV_BS_RT, ONESHOT_PATTERN), 0o644)?;
    } else {
        ctx.remove_host(&var)?;
    }
    Ok(())
}

/// Remove temp files an interrupted write left behind (`.<name>.nfua-tmp-*`) in the folders
/// this tool writes on the EFI partition and in its state folder. Runs under the boot-file
/// lock, so no other `nfua-bootctl` is writing one right now.
fn sweep_tmp(ctx: &mut Ctx, esp: &Path) -> Result<(), OpError> {
    let mut dirs: Vec<PathBuf> = ["", "EFI/Linux", "EFI/ubuntu", "EFI/systemd", "loader", "loader/entries", sdboot::KERNEL_DIR_REL]
        .iter()
        .map(|d| esp.join(d))
        .collect();
    let kd = esp.join(sdboot::KERNEL_DIR_REL);
    dirs.extend(ctx.list(&kd).into_iter().filter(|(_, k)| *k == fsx::Kind::Dir).map(|(n, _)| kd.join(n)));
    dirs.push(ctx.p(STATE_DIR));
    for d in dirs {
        for (n, kind) in ctx.list(&d) {
            if n.starts_with('.') && n.contains(fsx::TMP_MARK) && kind == fsx::Kind::File && ctx.remove_host(&d.join(&n))? {
                ctx.note(format!("removed a leftover temp file {}", d.join(&n).strip_prefix(&ctx.root).unwrap_or(&d).display()));
            }
        }
    }
    Ok(())
}

/// The ESP router for the current state (what `sync` writes to `EFI/ubuntu/grub.cfg`).
pub fn router_text(ctx: &Ctx, cfg: &BootConfig) -> Result<String, OpError> {
    router_plan(ctx, cfg, &esp_kernel_dirs(ctx, cfg)).map(|p| p.text)
}

/// The router for the current state and whether it may replace grub-install's config.
pub struct RouterPlan {
    pub text: String,
    /// Something usable to route to: systemd-boot with a start-up image, or a signed kernel.
    pub active: bool,
}

/// Inputs of the ESP router, all checked on the EFI partition:
/// - systemd-boot counts only when its binary is a PE image and there is an image or entry to
///   start;
/// - Secure Boot kernels are installed (or running) kernels whose copy carries a signature; an
///   encrypted system has none (its Secure Boot path stays GRUB's own, from `/boot`, where the
///   start-up image is not on the unencrypted, unauthenticated ESP);
/// - grub-install's config (`grub.cfg.orig`) stays reachable.
fn router_plan(ctx: &Ctx, cfg: &BootConfig, kdirs: &[String]) -> Result<RouterPlan, OpError> {
    let esp = ctx.esp(cfg);
    let words = ctx.cmdline_words()?;
    let plain: Vec<String> = config::sb_words(&words);
    let sb_nfua = cfg.secure_boot_kernel == SbKernel::Nfua;
    let installed = ctx.installed_kernels();
    let usable = |k: &String| installed.is_empty() || installed.contains(k) || ctx.running.as_ref() == Some(k);
    let signed = |k: &String| ctx.read_host(&esp.join(sdboot::KERNEL_DIR_REL).join(k).join("linux")).is_ok_and(|d| crate::pe::has_signature(&d));
    let sb_kernels: Vec<grub::SbKernel> = if cfg.luks {
        Vec::new()
    } else {
        kdirs.iter().filter(|k| is_generic(k) != sb_nfua && usable(k) && signed(k)).map(|k| grub::SbKernel { kver: k.clone() }).collect()
    };
    let snapshots = if cfg.luks {
        Vec::new()
    } else {
        ctx.snapshots()
            .into_iter()
            .filter_map(|s| {
                let k = if sb_nfua { Some(s.kver.clone()) } else { s.sb_kver.clone() }?;
                (kdirs.contains(&k) && signed(&k)).then(|| grub::SnapshotRoute { id: s.id.clone(), title: s.title.clone(), kver: k, cmdline: s.cmdline(&plain) })
            })
            .collect()
    };
    let sdboot_bin = ctx.read_host(&esp.join(sdboot::SDBOOT_REL)).is_ok_and(|d| crate::pe::parse(&d).is_ok());
    let something = !list_ukis(ctx, cfg).is_empty() || kdirs.iter().any(|k| is_generic(k));
    let sdboot = sdboot_bin && something;
    let current = ctx.read_host_text(&esp.join(grub::ROUTER_REL));
    let orig = ctx.is_file(&esp.join(grub::ORIG_REL)) || current.as_deref().is_some_and(|t| !t.starts_with(grub::ROUTER_HEADER));
    let active = sdboot || !sb_kernels.is_empty();
    let text = grub::render_router(&grub::RouterInput { esp_uuid: cfg.esp_uuid.clone(), sb_kernels, sb_nfua, cmdline_sb: plain, snapshots, sdboot, orig })
        .map_err(OpError::Failed)?;
    Ok(RouterPlan { text, active })
}

/// Write the router (keeping grub-install's config as `grub.cfg.orig`), or, with nothing usable
/// to route to, leave or put grub-install's config back.
fn publish_router(ctx: &mut Ctx, cfg: &BootConfig, esp: &Path, kdirs: &[String]) -> Result<(), OpError> {
    let plan = router_plan(ctx, cfg, kdirs)?;
    let rpath = esp.join(grub::ROUTER_REL);
    let opath = esp.join(grub::ORIG_REL);
    let current = ctx.read_host_text(&rpath);
    let ours = current.as_deref().is_some_and(|t| t.starts_with(grub::ROUTER_HEADER));
    if !plan.active {
        if ours {
            if let Ok(orig) = ctx.read_host(&opath) {
                ctx.write_host(&rpath, &orig, 0o644)?;
                ctx.remove_host(&opath)?;
                ctx.note("nothing to start from the EFI partition: grub-install's EFI/ubuntu/grub.cfg is back");
                return Ok(());
            }
        } else {
            ctx.note("the boot router is not active yet: no start-up image, systemd-boot or signed kernel on the EFI partition");
            return Ok(());
        }
    }
    if let Some(old) = current.filter(|_| !ours) {
        ctx.write_host(&opath, old.as_bytes(), 0o644)?;
        ctx.note("kept the previous EFI/ubuntu/grub.cfg as grub.cfg.orig");
    }
    if ctx.write_if_changed(&rpath, plan.text.as_bytes(), 0o644)? {
        ctx.note(format!("wrote the Secure Boot router {}", grub::ROUTER_REL));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// boot counting, self-heal

/// Kernel whose lean start-up image was rebuilt after a fallback start (one line).
pub const HEALED: &str = "/var/lib/nfua-boot/healed";

/// Mark the running entry good: drop its `+LEFT-DONE` counter. Only NFUA's own lean images
/// (`EFI/Linux/nfua-<kver>+L-D.efi`) are touched; an entry that is already good is fine.
pub fn bless(ctx: &mut Ctx) -> Result<(), OpError> {
    let cfg = ctx.config()?;
    let Some(p) = efivar::read_string(&ctx.root, "LoaderBootCountPath", efivar::LOADER_GUID) else {
        ctx.note("this start-up is not counted; nothing to mark");
        return Ok(());
    };
    let rel = p.trim_start_matches('\\').replace('\\', "/");
    if rel.is_empty() || rel.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return fail(format!("unexpected LoaderBootCountPath {p:?}"));
    }
    let (dir, file) = rel.rsplit_once('/').unwrap_or(("", &rel));
    let ours = counter::parse_uki(file).filter(|(_, f, c)| *f == Flavor::Lean && c.left.is_some());
    let Some((kver, _, c)) = ours.filter(|_| dir.eq_ignore_ascii_case(sdboot::UKI_DIR_REL)) else {
        ctx.note(format!("{rel}: not an NFUA start-up image; left to its owner"));
        return Ok(());
    };
    let esp = ctx.esp_mounted(&cfg)?;
    let host = esp.join(sdboot::UKI_DIR_REL).join(file);
    let good = host.with_file_name(c.blessed().file_name());
    if !ctx.is_file(&host) {
        if ctx.is_file(&good) {
            ctx.note(format!("{}: already marked good", c.blessed().file_name()));
            return Ok(());
        }
        return fail(format!("{rel}: not found on the EFI partition"));
    }
    ctx.rename_noreplace(&host, &good)?;
    ctx.sync_esp(&esp);
    ctx.note(format!("marked good: {}", c.blessed().file_name()));
    // the lean image works on this hardware again: a later fallback may rebuild it once more
    if ctx.read_text(HEALED).is_some_and(|t| t.trim() == kver) {
        let h = ctx.p(HEALED);
        ctx.remove_host(&h)?;
    }
    Ok(())
}

/// After a fallback start (`nfua.boot=full`): log it and rebuild the lean start-up image for the
/// hardware this system now runs on, once per kernel. If the rebuilt image fails again, it stays
/// marked bad and the full-driver image keeps starting until the next kernel or a good lean start.
pub fn heal(ctx: &mut Ctx) -> Result<(), OpError> {
    let cmd = ctx.read_text("/proc/cmdline").unwrap_or_default();
    if !cmd.split_whitespace().any(|w| w == "nfua.boot=full") {
        ctx.note("normal start-up; nothing to rebuild");
        return Ok(());
    }
    let kver = ctx.read_text("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).unwrap_or_default();
    if !valid_kver(&kver) {
        return fail("cannot tell the running kernel version");
    }
    if ctx.read_text(HEALED).is_some_and(|t| t.trim() == kver) {
        ctx.note(format!(
            "NFUA OS started with all drivers again: the lean start-up image rebuilt for {kver} still does not find the system disk; it is not rebuilt again, the full-driver image starts until the next kernel update"
        ));
        return Ok(());
    }
    ctx.note(format!(
        "NFUA OS started with all drivers because the lean start-up image did not find the system disk; rebuilding the lean image for this hardware ({kver})"
    ));
    ctx.write(HEALED, format!("{kver}\n").as_bytes(), 0o644)?;
    ctx.run("update-initramfs", &["-u", "-k", &kver])
}

// ---------------------------------------------------------------------------------------------
// snapshots, defaults, command line

pub fn snapshot_add(ctx: &mut Ctx, s: &Snapshot, snapshot_path: &str) -> Result<(), OpError> {
    if !sdboot::valid_snapshot_id(&s.id) || !sdboot::valid_subvol(&s.subvol) || !valid_kver(&s.kver) {
        return usage("bad snapshot id, subvolume or kernel version");
    }
    if s.sb_kver.as_deref().is_some_and(|k| !valid_kver(k)) {
        return usage("bad Secure Boot kernel version");
    }
    if !snapshot_path.starts_with('/') || snapshot_path.contains("..") {
        return usage("--path must be an absolute path inside the root");
    }
    for k in std::iter::once(&s.kver).chain(s.sb_kver.as_ref()) {
        let mods = ctx.p(&format!("{}/usr/lib/modules/{k}", snapshot_path.trim_end_matches('/')));
        if !ctx.is_dir(&mods) {
            return usage(format!("the snapshot has no kernel modules for {k} ({}): it could not boot that kernel", mods.display()));
        }
    }
    ctx.write(&format!("{}/{}.conf", sdboot::SNAPSHOT_DIR, s.id), s.render().as_bytes(), 0o644)?;
    ctx.note(format!("snapshot {} can be booted", s.id));
    sync_if_sdboot(ctx)
}

pub fn snapshot_remove(ctx: &mut Ctx, id: &str) -> Result<(), OpError> {
    if !sdboot::valid_snapshot_id(id) {
        return usage("bad snapshot id");
    }
    let host = ctx.p(&format!("{}/{id}.conf", sdboot::SNAPSHOT_DIR));
    if !ctx.remove_host(&host)? {
        return usage(format!("no snapshot {id}"));
    }
    sync_if_sdboot(ctx)
}

fn sync_if_sdboot(ctx: &mut Ctx) -> Result<(), OpError> {
    match ctx.config() {
        Ok(c) if c.mode == Mode::SdBoot => sync(ctx),
        _ => Ok(()),
    }
}

fn grub_apply(ctx: &mut Ctx, keys: &[(&str, String)]) -> Result<(), OpError> {
    let old = ctx.read_text("/etc/default/grub").unwrap_or_default();
    ctx.write("/etc/default/grub", grub::set_keys(&old, keys).as_bytes(), 0o644)?;
    ctx.run("update-grub", &[])
}

pub fn set_default(ctx: &mut Ctx, pattern: &str) -> Result<(), OpError> {
    let mut cfg = ctx.config()?;
    // the raw argument itself must be one valid value (it ends up in boot.toml, loader.conf
    // and the shell-sourced /etc/default/grub)
    if !config::valid_default_entry(pattern) {
        return usage(format!("default entry {pattern:?}: letters, digits and - _ . * ? + @ > only"));
    }
    if cfg.mode.is_grub() && pattern.contains(['*', '?']) {
        return usage("GRUB takes a menu entry id, title or number, not a pattern");
    }
    cfg.default_entry = pattern.to_string();
    ctx.write(config::BOOT_TOML, cfg.render().as_bytes(), 0o644)?;
    if cfg.mode.is_grub() {
        grub_apply(ctx, &[("GRUB_DEFAULT", format!("\"{}\"", cfg.default_entry))])
    } else {
        sync(ctx)
    }
}

pub fn set_timeout(ctx: &mut Ctx, secs: u32) -> Result<(), OpError> {
    if secs > 600 {
        return usage("timeout is 0 to 600 seconds");
    }
    let mut cfg = ctx.config()?;
    cfg.timeout = secs;
    ctx.write(config::BOOT_TOML, cfg.render().as_bytes(), 0o644)?;
    if cfg.mode.is_grub() {
        let style = if secs == 0 { "hidden" } else { "menu" };
        grub_apply(ctx, &[("GRUB_TIMEOUT_STYLE", style.into()), ("GRUB_TIMEOUT", secs.to_string())])
    } else {
        sync(ctx)
    }
}

/// Add or remove words in one command-line fragment, then rebuild what depends on it.
pub fn cmdline_edit(ctx: &mut Ctx, frag: &str, add: bool, words: &[String]) -> Result<Vec<String>, OpError> {
    if !config::valid_fragment(frag) {
        return usage(format!("fragment name {frag:?}: use NN-name, e.g. 60-mitigations"));
    }
    for w in words {
        if !config::safe_word(w) {
            return usage(format!("unsupported kernel argument {w:?}"));
        }
    }
    let cfg = ctx.config()?;
    let path = format!("{}/{frag}.conf", config::CMDLINE_DIR);
    let mut cur = config::fragment_words(&ctx.read_text(&path).unwrap_or_default());
    if add {
        for w in words {
            config::push_word(&mut cur, w.clone());
        }
    } else {
        cur.retain(|w| !words.contains(w));
    }
    let host = ctx.p(&path);
    if cur.is_empty() {
        ctx.remove_host(&host)?;
    } else {
        ctx.write_host(&host, format!("{}\n", cur.join(" ")).as_bytes(), 0o644)?;
    }
    let all = write_cmdline_outputs(ctx)?;
    if cfg.mode.is_grub() {
        ctx.run("update-grub", &[])?;
    } else {
        // the command line lives inside the images: rebuild them
        for k in ctx.installed_kernels().into_iter().filter(|k| !is_generic(k)) {
            let initrd = format!("/boot/initrd.img-{k}");
            if ctx.exists(&ctx.p(&initrd)) {
                build_uki(ctx, &cfg, &k, Flavor::Lean, &format!("/boot/vmlinuz-{k}"), &initrd)?;
                let full = full_initrd_path(&k);
                if ctx.exists(&ctx.p(&full)) && list_ukis(ctx, &cfg).iter().any(|u| u.1 == k && u.2 == Flavor::Full) {
                    build_uki(ctx, &cfg, &k, Flavor::Full, &format!("/boot/vmlinuz-{k}"), &full)?;
                }
            }
        }
        sync(ctx)?;
    }
    Ok(all)
}

// ---------------------------------------------------------------------------------------------
// status

pub fn status(ctx: &Ctx) -> serde_json::Value {
    use serde_json::json;
    let cfg = ctx.config().ok();
    let sb = efivar::secure_boot(&ctx.root);
    let cmd = ctx.read_text("/proc/cmdline").unwrap_or_default();
    let boot_kind = cmd.split_whitespace().find_map(|w| w.strip_prefix("nfua.boot=")).map(str::to_string);
    let t = |n: &str| efivar::loader_time(&ctx.root, n);
    let mut v = json!({
        "configured": cfg.is_some(),
        "mode": cfg.as_ref().map(|c| c.mode.as_str()),
        "uefi": efivar::is_uefi(&ctx.root),
        "secure_boot": sb,
        "started_as": boot_kind,
        "fallback_start": cmd.split_whitespace().any(|w| w == "nfua.boot=full"),
        "loader_time_init_us": t("LoaderTimeInitUSec"),
        "loader_time_exec_us": t("LoaderTimeExecUSec"),
        "boot_count_path": efivar::read_string(&ctx.root, "LoaderBootCountPath", efivar::LOADER_GUID),
        "kernels": ctx.installed_kernels(),
        "snapshots": ctx.snapshots().iter().map(|s| json!({"id": s.id, "title": s.title, "kver": s.kver, "sb_kver": s.sb_kver})).collect::<Vec<_>>(),
    });
    if let Some(c) = &cfg {
        let esp = ctx.esp(c);
        let ukis: Vec<_> = list_ukis(ctx, c)
            .into_iter()
            .map(|(file, k, f, cnt)| {
                let size = ctx.fs.open_in(&uki_dir(ctx, c).join(&file), libc::O_PATH, 0).ok().and_then(|fd| fsx::fstat(std::os::fd::AsFd::as_fd(&fd)).ok()).map_or(0, |st| st.st_size as u64);
                json!({"file": file, "kver": k, "full": f == Flavor::Full, "tries_left": cnt.left, "tries_done": cnt.done, "bytes": size})
            })
            .collect();
        let router = ctx.read_host_text(&esp.join(grub::ROUTER_REL));
        v["esp"] = json!(c.esp);
        v["esp_free_bytes"] = json!(esp_free_bytes(&esp));
        v["ukis"] = json!(ukis);
        v["secure_boot_kernels"] = json!(esp_kernel_dirs(ctx, c));
        v["router_present"] = json!(router.as_deref().is_some_and(|r| r.starts_with(grub::ROUTER_HEADER)));
        v["splash_mode"] = json!(format!("{}x{}", c.splash_mode.0, c.splash_mode.1));
        v["cmdline"] = json!(ctx.cmdline_words().unwrap_or_default().join(" "));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luks_block_is_idempotent_and_removable() {
        let base = "# modules\nfoo\n";
        let with = luks_modules(base, true);
        assert!(with.starts_with(base));
        assert!(with.contains("\nusbhid\n") && with.contains("\ni8042\n"));
        assert_eq!(luks_modules(&with, true), with);
        assert_eq!(luks_modules(&with, false), base);
    }

    #[test]
    fn foreign_os_detection() {
        let d = std::env::temp_dir().join(format!("nfua-bootctl-esp-{}-{}", std::process::id(), crate::unique()));
        fs::create_dir_all(d.join("EFI/ubuntu")).unwrap();
        fs::create_dir_all(d.join("EFI/BOOT")).unwrap();
        fs::create_dir_all(d.join("EFI/Linux")).unwrap();
        let c = Ctx::open(Some(&d), false, false).unwrap();
        assert_eq!(foreign_os_on_esp(&c, &c.root), None);
        fs::create_dir_all(d.join("EFI/Microsoft/Boot")).unwrap();
        assert_eq!(foreign_os_on_esp(&c, &c.root).as_deref(), Some("Microsoft"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn gate_refuses_the_real_root_only() {
        assert!(matches!(Ctx::open(None, true, true), Err(OpError::Refused(_))));
        assert!(Ctx::open(None, false, true).is_ok(), "read-only commands are fine");
        let d = std::env::temp_dir().join(format!("nfua-bootctl-gate-{}-{}", std::process::id(), crate::unique()));
        fs::create_dir_all(&d).unwrap();
        let c = Ctx::open(Some(&d), true, true).unwrap();
        assert!(!c.real);
        // a fake root that is a symlink to / is still the real root
        let l = d.join("slash");
        std::os::unix::fs::symlink("/", &l).unwrap();
        assert!(matches!(Ctx::open(Some(&l), true, true), Err(OpError::Refused(_))));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn real_root_and_lock() {
        assert!(is_real_root(Path::new("/")));
        let d = std::env::temp_dir().join(format!("nfua-bootctl-lock-{}-{}", std::process::id(), crate::unique()));
        fs::create_dir_all(&d).unwrap();
        assert!(!is_real_root(&fs::canonicalize(&d).unwrap()));
        let mut a = Ctx::open(Some(&d), true, true).unwrap();
        assert_eq!(a.running, None, "a fake root has no running kernel unless given");
        a.lock().unwrap();
        a.lock().unwrap(); // re-entrant within one context
        // a second holder is refused while the first one holds it
        let f = fs::File::open(d.join("var/lib/nfua-boot/lock")).unwrap();
        // SAFETY: flock on our own descriptor.
        assert_ne!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        drop(a);
        assert_eq!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn stale_temp_files_are_swept() {
        let d = std::env::temp_dir().join(format!("nfua-bootctl-sweep-{}-{}", std::process::id(), crate::unique()));
        fs::create_dir_all(d.join("esp/EFI/Linux")).unwrap();
        fs::create_dir_all(d.join("esp/nfua/7.0.0-48-generic")).unwrap();
        fs::write(d.join("esp/EFI/Linux/.nfua-7.3.8-nfua2+3-0.efi.nfua-tmp-123-4-0000"), b"x").unwrap();
        fs::write(d.join("esp/nfua/7.0.0-48-generic/.linux.nfua-tmp-1-1-1"), b"x").unwrap();
        fs::write(d.join("esp/EFI/Linux/nfua-7.3.8-nfua2+3-0.efi"), b"keep").unwrap();
        let mut c = Ctx::open(Some(&d), true, false).unwrap();
        let esp = c.p("/esp");
        sweep_tmp(&mut c, &esp).unwrap();
        assert_eq!(fs::read_dir(d.join("esp/EFI/Linux")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(d.join("esp/nfua/7.0.0-48-generic")).unwrap().count(), 0);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let d = std::env::temp_dir().join(format!("nfua-bootctl-paths-{}-{}", std::process::id(), crate::unique()));
        fs::create_dir_all(d.join("etc")).unwrap();
        let mut c = Ctx::open(Some(&d), true, false).unwrap();
        assert_eq!(c.p("/../../etc/x"), c.root.join("etc/x"));
        // absolute symlink is re-rooted, never read from the host
        fs::create_dir_all(d.join("usr/lib")).unwrap();
        fs::write(d.join("usr/lib/os-release"), "ID=fake\n").unwrap();
        std::os::unix::fs::symlink("/usr/lib/os-release", d.join("etc/os-release")).unwrap();
        assert_eq!(c.read_text("/etc/os-release").as_deref(), Some("ID=fake\n"));
        // a directory symlink out of the root is refused for writes
        std::os::unix::fs::symlink("/tmp", d.join("escape")).unwrap();
        assert!(c.write("/escape/x", b"1", 0o644).is_err());
        let probe = format!("nfua-bootctl-must-not-exist-{}", crate::unique());
        assert!(c.write(&format!("/escape/{probe}/x"), b"1", 0o644).is_err());
        assert!(!Path::new("/tmp").join(&probe).exists(), "no directory created outside the root");
        fs::remove_dir_all(&d).unwrap();
    }
}
