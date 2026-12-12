//! `nfua-bootctl`: NFUA OS boot manager. See `nfua-bootctl help`.

use nfua_bootctl::config::{Mode, SbKernel};
use nfua_bootctl::ops::{self, Ctx, InstallOpts, OpError};
use nfua_bootctl::sdboot::Snapshot;
use nfua_bootctl::{fsx, grub, uki};
use nfua_bootlogo::{Logo, PixelFormat};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const HELP: &str = "\
nfua-bootctl [--root DIR] [--running-kernel KVER] COMMAND

Boot setup
  install [--esp /boot/efi] [--mode auto|sdboot|grub-lean|bios] [--firmware auto|uefi|bios]
          [--esp-uuid ID] [--root-uuid UUID] [--root-fs btrfs|ext4] [--subvol @ | --no-subvol] [--luks]
          [--dual-boot] [--splash-mode WxH] [--esp-free BYTES] [--secure-boot-kernel generic|nfua]
          [--initrd lean|full]
  sync                          rewrite the EFI partition from the current state
  status [--json]
  sb-router [--check]           print the Secure Boot router (and check it with grub-script-check)

Kernels (called by the kernel and initramfs hooks)
  kernel-added KVER [VMLINUZ] | kernel-added --all
  kernel-removed KVER
  initrd-updated KVER INITRD

Start-up health
  bless                         mark the running start-up entry as good
  heal                          after a fallback start, rebuild the lean start-up image

Menu
  set-default PATTERN | set-timeout SECONDS
  cmdline show | cmdline add FRAGMENT WORD... | cmdline remove FRAGMENT WORD...
  snapshot-entry add --id ID --kver KVER [--sb-kver KVER] --subvol SUBVOL [--title TEXT] [--path DIR]
  snapshot-entry remove --id ID | snapshot-entry list

Images
  uki build --stub F --linux F --initrd F [--initrd F] [--cmdline TEXT|@FILE] [--osrel F]
            [--uname KVER] [--splash F] [--ucode F] -o OUT
  uki inspect FILE
  splash render --mode WxH [--scale N] --format bmp|png|xrgb8888|bgrx8888|rgbx8888 -o OUT

--root DIR works on a fake root (tests, installer target). On the real system, commands that
change boot files refuse to run from an automated session. --running-kernel names the kernel
that must never be pruned (default: the running kernel on the real system).
";

struct Args {
    v: Vec<String>,
}

impl Args {
    fn take_flag(&mut self, f: &str) -> bool {
        match self.v.iter().position(|a| a == f) {
            Some(i) => {
                self.v.remove(i);
                true
            }
            None => false,
        }
    }

    fn take_opt(&mut self, f: &str) -> Result<Option<String>, OpError> {
        match self.v.iter().position(|a| a == f) {
            Some(i) if i + 1 < self.v.len() => {
                let val = self.v.remove(i + 1);
                self.v.remove(i);
                Ok(Some(val))
            }
            Some(_) => Err(OpError::Usage(format!("{f} needs a value"))),
            None => Ok(None),
        }
    }

    fn take_all(&mut self, f: &str) -> Result<Vec<String>, OpError> {
        let mut out = Vec::new();
        while let Some(v) = self.take_opt(f)? {
            out.push(v);
        }
        Ok(out)
    }

    fn need(&mut self, f: &str) -> Result<String, OpError> {
        self.take_opt(f)?.ok_or_else(|| OpError::Usage(format!("{f} is required")))
    }

    fn pos(&mut self) -> Option<String> {
        (!self.v.is_empty()).then(|| self.v.remove(0))
    }

    fn done(&self) -> Result<(), OpError> {
        match self.v.first() {
            Some(a) => Err(OpError::Usage(format!("unexpected argument {a:?}"))),
            None => Ok(()),
        }
    }
}

fn agent() -> bool {
    nfua_common_rs::paths::in_automation()
}

/// Boot locations an automated session never writes to.
const PROTECTED: [&str; 5] = ["/boot", "/boot/efi", "/efi", "/sys", "/proc"];

/// Output files of the image commands: from an automated session never into the real boot
/// locations. The check is made on the directory actually opened (its path as the kernel
/// resolved it, and its file system), and the file is then written relative to that open
/// directory: an exclusive temp file renamed over the name, so a symlink there is replaced and
/// never followed.
fn guard_dir(dir: &std::os::fd::OwnedFd, out: &str) -> Result<(), OpError> {
    use std::os::fd::AsRawFd;
    let refused = || OpError::Refused(format!("refusing to write {out} from an automated session"));
    let real = std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())).map_err(|_| refused())?;
    if PROTECTED.iter().any(|p| real.starts_with(p)) {
        return Err(refused());
    }
    let st = fsx::fstat(std::os::fd::AsFd::as_fd(dir)).map_err(|_| refused())?;
    let root_dev = fsx::dev_ino(Path::new("/")).map(|d| d.0).ok();
    for p in PROTECTED {
        // a separately mounted boot file system, reached through any other path
        if let Ok((dev, _)) = fsx::dev_ino(Path::new(p)) {
            if Some(dev) != root_dev && dev == st.st_dev {
                return Err(refused());
            }
        }
    }
    Ok(())
}

fn read_file(p: &str) -> Result<Vec<u8>, OpError> {
    std::fs::read(p).map_err(|e| OpError::Failed(format!("{p}: {e}")))
}

fn write_out(out: &str, data: &[u8]) -> Result<(), OpError> {
    let p = PathBuf::from(out);
    let name = match p.components().next_back() {
        Some(std::path::Component::Normal(n)) => n.to_os_string(),
        _ => return Err(OpError::Usage(format!("{out}: not a file name"))),
    };
    let parent = p.parent().filter(|x| !x.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = std::fs::File::open(parent)
        .and_then(|f| {
            if f.metadata()?.is_dir() {
                Ok(std::os::fd::OwnedFd::from(f))
            } else {
                Err(std::io::Error::other("not a directory"))
            }
        })
        .map_err(|e| OpError::Failed(format!("{}: {e}", parent.display())))?;
    if agent() {
        guard_dir(&dir, out)?;
    }
    fsx::write_at(std::os::fd::AsFd::as_fd(&dir), &name, data, 0o644).map_err(|e| OpError::Failed(format!("{out}: {e}")))
}

fn run(mut a: Args) -> Result<Vec<String>, OpError> {
    let root = a.take_opt("--root")?.map(PathBuf::from);
    let root = root.as_deref();
    let running = a.take_opt("--running-kernel")?;
    if running.as_deref().is_some_and(|k| !nfua_bootctl::valid_kver(k)) {
        return Err(OpError::Usage("--running-kernel: bad kernel version".into()));
    }
    let cmd = a.pos().ok_or_else(|| OpError::Usage("no command".into()))?;
    // changing commands take the boot-file lock; `heal` does not (it runs update-initramfs,
    // whose hook calls nfua-bootctl again)
    let open = |mutating: bool| -> Result<Ctx, OpError> {
        let mut c = Ctx::open(root, mutating, agent())?;
        if running.is_some() {
            c.running = running.clone();
        }
        if mutating && cmd != "heal" {
            c.lock()?;
        }
        Ok(c)
    };
    match cmd.as_str() {
        "help" | "--help" | "-h" => Ok(vec![HELP.trim_end().to_string()]),
        "install" => {
            let mut o = InstallOpts::default();
            if let Some(e) = a.take_opt("--esp")? {
                o.esp = e;
            }
            o.mode = match a.take_opt("--mode")?.as_deref() {
                None | Some("auto") => None,
                Some(m) => Some(Mode::parse(m).ok_or_else(|| OpError::Usage(format!("unknown mode {m}")))?),
            };
            o.uefi = match a.take_opt("--firmware")?.as_deref() {
                None | Some("auto") => None,
                Some("uefi") => Some(true),
                Some("bios") => Some(false),
                Some(f) => return Err(OpError::Usage(format!("unknown firmware {f}"))),
            };
            o.esp_uuid = a.take_opt("--esp-uuid")?;
            o.root_uuid = a.take_opt("--root-uuid")?;
            if let Some(f) = a.take_opt("--root-fs")? {
                o.root_fs = f;
            }
            o.subvol = a.take_opt("--subvol")?;
            if a.take_flag("--no-subvol") {
                o.subvol = Some(String::new());
            }
            o.luks = a.take_flag("--luks");
            o.initrd_full = match a.take_opt("--initrd")?.as_deref() {
                None | Some("lean") => false,
                Some("full") => true,
                Some(i) => return Err(OpError::Usage(format!("unknown start-up image {i} (lean or full)"))),
            };
            o.dual_boot = a.take_flag("--dual-boot");
            o.splash_mode = match a.take_opt("--splash-mode")? {
                Some(m) => Some(nfua_bootlogo::parse_mode(&m).ok_or_else(|| OpError::Usage(format!("bad mode {m}")))?),
                None => None,
            };
            o.esp_free = match a.take_opt("--esp-free")? {
                Some(b) => Some(b.parse().map_err(|_| OpError::Usage("--esp-free takes bytes".into()))?),
                None => None,
            };
            o.sb_kernel = match a.take_opt("--secure-boot-kernel")?.as_deref() {
                None | Some("generic") => SbKernel::Generic,
                Some("nfua") => SbKernel::Nfua,
                Some(k) => return Err(OpError::Usage(format!("unknown Secure Boot kernel {k}"))),
            };
            a.done()?;
            let mut c = open(true)?;
            ops::install(&mut c, &o)?;
            Ok(c.log)
        }
        "kernel-added" => {
            let all = a.take_flag("--all");
            let mut c = open(true)?;
            if all {
                a.done()?;
                ops::kernel_added_all(&mut c)?;
            } else {
                let k = a.pos().ok_or_else(|| OpError::Usage("kernel-added KVER [VMLINUZ]".into()))?;
                let img = a.pos();
                a.done()?;
                ops::kernel_added(&mut c, &k, img.as_deref())?;
            }
            Ok(c.log)
        }
        "kernel-removed" => {
            let k = a.pos().ok_or_else(|| OpError::Usage("kernel-removed KVER".into()))?;
            a.done()?;
            let mut c = open(true)?;
            ops::kernel_removed(&mut c, &k)?;
            Ok(c.log)
        }
        "initrd-updated" => {
            let k = a.pos().ok_or_else(|| OpError::Usage("initrd-updated KVER INITRD".into()))?;
            let i = a.pos().ok_or_else(|| OpError::Usage("initrd-updated KVER INITRD".into()))?;
            a.done()?;
            let mut c = open(true)?;
            ops::initrd_updated(&mut c, &k, &i)?;
            Ok(c.log)
        }
        "sync" => {
            a.done()?;
            let mut c = open(true)?;
            ops::sync(&mut c)?;
            Ok(c.log)
        }
        "bless" => {
            a.done()?;
            let mut c = open(true)?;
            ops::bless(&mut c)?;
            Ok(c.log)
        }
        "heal" => {
            a.done()?;
            let mut c = open(true)?;
            ops::heal(&mut c)?;
            Ok(c.log)
        }
        "status" => {
            let json = a.take_flag("--json");
            a.done()?;
            let c = open(false)?;
            let v = ops::status(&c);
            if json {
                Ok(vec![serde_json::to_string_pretty(&v).unwrap_or_default()])
            } else {
                let mut out = Vec::new();
                if let Some(m) = v.as_object() {
                    for (k, val) in m {
                        out.push(format!("{k}: {val}"));
                    }
                }
                Ok(out)
            }
        }
        "sb-router" => {
            let check = a.take_flag("--check");
            a.done()?;
            let c = open(false)?;
            let cfg = c.config()?;
            let text = match cfg.mode {
                Mode::SdBoot => ops::router_text(&c, &cfg)?,
                Mode::GrubLean => nfua_bootctl::assets::GRUB_SB_ROUTER.1.to_string(),
                Mode::Bios => return Ok(vec!["bios mode: no Secure Boot router".into()]),
            };
            if check && cfg.mode == Mode::SdBoot {
                match grub::script_check(&text) {
                    Some(Ok(())) => eprintln!("grub-script-check: ok"),
                    Some(Err(e)) => return Err(OpError::Failed(format!("grub-script-check: {e}"))),
                    None => eprintln!("grub-script-check is not installed"),
                }
            }
            Ok(vec![text.trim_end().to_string()])
        }
        "set-default" => {
            let p = a.pos().ok_or_else(|| OpError::Usage("set-default PATTERN".into()))?;
            a.done()?;
            let mut c = open(true)?;
            ops::set_default(&mut c, &p)?;
            Ok(c.log)
        }
        "set-timeout" => {
            let s = a.pos().and_then(|s| s.parse().ok()).ok_or_else(|| OpError::Usage("set-timeout SECONDS".into()))?;
            a.done()?;
            let mut c = open(true)?;
            ops::set_timeout(&mut c, s)?;
            Ok(c.log)
        }
        "cmdline" => match a.pos().as_deref() {
            Some("show") | None => {
                a.done()?;
                let c = open(false)?;
                Ok(vec![c.cmdline_words()?.join(" ")])
            }
            Some(verb @ ("add" | "remove")) => {
                let frag = a.pos().ok_or_else(|| OpError::Usage("cmdline add|remove FRAGMENT WORD...".into()))?;
                let words: Vec<String> = std::mem::take(&mut a.v);
                if words.is_empty() {
                    return Err(OpError::Usage("no words given".into()));
                }
                let mut c = open(true)?;
                let all = ops::cmdline_edit(&mut c, &frag, verb == "add", &words)?;
                c.note(format!("command line: {}", all.join(" ")));
                Ok(c.log)
            }
            Some(x) => Err(OpError::Usage(format!("cmdline {x}?"))),
        },
        "snapshot-entry" => match a.pos().as_deref() {
            Some("add") => {
                let s = Snapshot {
                    id: a.need("--id")?,
                    kver: a.need("--kver")?,
                    sb_kver: a.take_opt("--sb-kver")?,
                    subvol: a.need("--subvol")?,
                    title: a.take_opt("--title")?.unwrap_or_default(),
                };
                let path = a.take_opt("--path")?.unwrap_or_else(|| format!("{}/{}", "/var/lib/nfua-restore/snapshots", s.id));
                a.done()?;
                let s = Snapshot { title: if s.title.is_empty() { format!("Snapshot {}", s.id) } else { s.title.clone() }, ..s };
                let mut c = open(true)?;
                ops::snapshot_add(&mut c, &s, &path)?;
                Ok(c.log)
            }
            Some("remove") => {
                let id = a.need("--id")?;
                a.done()?;
                let mut c = open(true)?;
                ops::snapshot_remove(&mut c, &id)?;
                Ok(c.log)
            }
            Some("list") => {
                a.done()?;
                let c = open(false)?;
                Ok(c.snapshots().iter().map(|s| format!("{}\t{}\t{}\t{}", s.id, s.kver, s.sb_kver.as_deref().unwrap_or("-"), s.title)).collect())
            }
            _ => Err(OpError::Usage("snapshot-entry add|remove|list".into())),
        },
        "uki" => match a.pos().as_deref() {
            Some("build") => {
                let stub = read_file(&a.need("--stub")?)?;
                let linux = read_file(&a.need("--linux")?)?;
                let mut initrd = Vec::new();
                for f in a.take_all("--initrd")? {
                    initrd.extend(read_file(&f)?);
                }
                let cmdline = match a.take_opt("--cmdline")? {
                    Some(c) => match c.strip_prefix('@') {
                        Some(f) => String::from_utf8(read_file(f)?).map_err(|_| OpError::Usage("command line file is not text".into()))?,
                        None => c,
                    },
                    None => String::new(),
                };
                let osrel = match a.take_opt("--osrel")? {
                    Some(f) => read_file(&f)?,
                    None => std::fs::read("/etc/os-release").unwrap_or_else(|_| b"ID=nfua\n".to_vec()),
                };
                let uname = a.take_opt("--uname")?;
                let splash = a.take_opt("--splash")?.map(|f| read_file(&f)).transpose()?;
                let ucode = a.take_opt("--ucode")?.map(|f| read_file(&f)).transpose()?;
                let out = a.take_opt("-o")?.or(a.take_opt("--output")?).ok_or_else(|| OpError::Usage("-o OUT is required".into()))?;
                a.done()?;
                let img = uki::build(&uki::UkiParts {
                    stub: &stub,
                    linux: &linux,
                    initrd: &initrd,
                    cmdline: &cmdline,
                    osrel: &osrel,
                    uname: uname.as_deref(),
                    splash: splash.as_deref(),
                    ucode: ucode.as_deref(),
                })
                .map_err(OpError::Failed)?;
                write_out(&out, &img)?;
                Ok(vec![format!("{out}: {} bytes", img.len())])
            }
            Some("inspect") => {
                let f = a.pos().ok_or_else(|| OpError::Usage("uki inspect FILE".into()))?;
                a.done()?;
                let d = read_file(&f)?;
                let (secs, sum) = uki::inspect(&d).map_err(OpError::Failed)?;
                let mut out = vec![format!("{f}: PE image, checksum {sum}")];
                for s in secs {
                    out.push(format!("  {:<9} va {:#010x}  size {:>10}  file {:#010x}", s.name, s.virtual_address, s.size, s.file_offset));
                }
                Ok(out)
            }
            _ => Err(OpError::Usage("uki build|inspect".into())),
        },
        "splash" => match a.pos().as_deref() {
            Some("render") => {
                let (w, h) = nfua_bootlogo::parse_mode(&a.need("--mode")?).ok_or_else(|| OpError::Usage("--mode WxH".into()))?;
                let logo = match a.take_opt("--scale")? {
                    Some(s) => Logo::with_scale(w, h, s.parse().map_err(|_| OpError::Usage("--scale N".into()))?),
                    None => Logo::for_screen(w, h),
                };
                let fmt = a.need("--format")?;
                let out = a.take_opt("-o")?.or(a.take_opt("--output")?).ok_or_else(|| OpError::Usage("-o OUT is required".into()))?;
                a.done()?;
                let raw = |f: &PixelFormat| nfua_bootlogo::render_raw(w, h, f, &logo).map_err(|e| OpError::Failed(e.to_string()));
                let data = match fmt.as_str() {
                    "bmp" => nfua_bootlogo::render_bmp(&logo),
                    "png" => nfua_bootlogo::render_png(w, h, &logo).map_err(OpError::Failed)?,
                    "xrgb8888" => raw(&PixelFormat::XRGB8888)?,
                    "bgrx8888" => raw(&PixelFormat::BGRX8888)?,
                    "rgbx8888" => raw(&PixelFormat::RGBX8888)?,
                    f => return Err(OpError::Usage(format!("unknown format {f}"))),
                };
                write_out(&out, &data)?;
                Ok(vec![format!("{out}: {fmt}, emblem {}px at ({}, {}), {}x zoom", logo.size, logo.x, logo.y, logo.scale)])
            }
            _ => Err(OpError::Usage("splash render".into())),
        },
        other => Err(OpError::Usage(format!("unknown command {other}"))),
    }
}

fn main() -> ExitCode {
    let a = Args { v: std::env::args().skip(1).collect() };
    match run(a) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            ExitCode::SUCCESS
        }
        Err(OpError::Usage(e)) => {
            eprintln!("nfua-bootctl: {e}\n(see nfua-bootctl help)");
            ExitCode::from(2)
        }
        Err(OpError::Refused(e)) => {
            eprintln!("nfua-bootctl: {e}");
            ExitCode::from(4)
        }
        Err(OpError::Failed(e)) => {
            eprintln!("nfua-bootctl: {e}");
            ExitCode::from(1)
        }
    }
}
