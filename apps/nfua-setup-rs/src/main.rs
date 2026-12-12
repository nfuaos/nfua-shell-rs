//! `nfua-setup`: the NFUA OS installer.

use nfua_setup::{plan, probe, runner, ui, VERSION};
use std::process::ExitCode;

const HELP: &str = "\
nfua-setup: install NFUA OS

Usage:
  nfua-setup                          start the graphical wizard
  nfua-setup --demo-probe PROBE.json --dry-run
                                      the wizard on a saved probe, installing nothing
  nfua-setup --demo-probe PROBE.json --dry-run --screenshot-steps DIR
                                      render every wizard page into DIR/step*.png and exit
  nfua-setup --probe-json             print what this computer has (disks, firmware, ...) as JSON
  nfua-setup --validate PLAN.json     check a plan and print its summary (writes nothing)
  nfua-setup --dry-run --unattended PLAN.json
                                      walk the whole install with live progress, writing nothing
  nfua-setup --unattended PLAN.json   install without questions (as root, from the live session)
  nfua-setup --warning TITLE TEXT     the installer's warning window: exit 0 continue (also Return,
                                      Escape, closing it), 3 stop, 4 no window could be shown
  nfua-setup --check-nvidia-warning   live session: on the NVIDIA ISO (without nfua.freegpu), a
                                      notice when an NVIDIA GPU is not bound to the nvidia driver;
                                      exit 0 (nothing to say, or OK), 4 no window could be shown
  nfua-setup --check-nvidia-warning --dry-run
                                      print the decision and the notice, open no window
  nfua-setup --help | --version

Options:
  --probe PROBE.json   use a saved probe instead of looking at this computer (dry run and
                       --validate only)
  --events-json        progress as one JSON object per line
  --print-commands     after a dry run, list every command it would have run
  --plan-template      print an example plan
  --screenshot FILE    with --warning / --check-nvidia-warning: render the window into a PNG
                       (no display needed) instead of showing it
  The NVIDIA check reads NFUA_INSTALL_SYS (/sys), NFUA_INSTALL_LIVE (/usr/share/nfua-live) and
  NFUA_INSTALL_CMDLINE (/proc/cmdline) when set.

Plan (JSON):
  {\"mode\": {\"type\": \"erase_disk\", \"disk\": \"/dev/nvme0n1\"}
          | {\"type\": \"shrink_and_install_along\", \"source_part\": \"/dev/nvme0n1p3\",
             \"efi_part\": \"/dev/nvme0n1p1\", \"new_existing_bytes\": 322122547200,
             \"nfua_alloc_bytes\": 214748364800}
          | {\"type\": \"replace_partition\", \"root_part\": \"/dev/sda3\", \"efi_part\": \"/dev/sda1\"}
          | {\"type\": \"manual\", \"root_part\": ..., \"format_root\": true, \"efi_part\": ...,
             \"format_efi\": false, \"home_part\": null, \"format_home\": false},
   \"account\": {\"full_name\": \"..\", \"username\": \"..\", \"password\": \"..\", \"hostname\": \"..\",
               \"autologin\": false},
   \"region\": {\"locale\": \"uk_UA.UTF-8\", \"timezone\": \"Europe/Kyiv\", \"kb_layout\": \"us\",
              \"kb_extra\": \"ua\"},
   \"locale_code\": \"uk\"  (canonical BCP-47 UI language, default \"en\"),
   \"uefi\": true, \"squashfs_path\": \"/cdrom/casper/filesystem.squashfs\",
   \"root_fs\": \"btrfs\" | \"ext4\"   (default btrfs),
   \"continue_on_shared_esp\": true  (default),
   \"encrypt_luks2\": false, \"luks_passphrase\": \"\",
   \"oobe\": {\"scale\": 1.5, \"theme\": \"dark\", \"ui_style\": \"classic\", \"apply_live_display\": false}
           (optional; written into the new user's ~/.config/nfua),
   \"reboot\": false}
  region.kb_switch: \"ctrl_shift_release\" (default) | \"alt_shift_release\" | \"grp:win_space_toggle\" |
                    \"grp:caps_toggle\" | \"\" (none)

  The flat plan of the ISO's install test is accepted as well:
  {\"version\": 1, \"disk\": \"/dev/vda\", \"erase_disk\": true, \"filesystem\": \"btrfs\", \"encryption\": null,
   \"swap\": \"none\", \"locale\": \"en_US.UTF-8\", \"keyboard\": {\"layout\": \"us\", \"variant\": \"\"},
   \"timezone\": \"Etc/UTC\", \"hostname\": \"anna-pc\", \"user\": {\"full_name\": \"..\", \"login\": \"..\",
   \"password\": \"..\", \"autologin\": false}, \"reboot\": false}
  (UEFI or BIOS and the system image are what this computer has.)

On the live system the NFUA steps run through /usr/libexec/nfua-live/install-step; every one is
announced as `nfua-setup: run /usr/libexec/nfua-live/install-step STEP TARGET`, a failure as
`nfua-setup: FAILED: <reason>`.

Real installs refuse to run under automation (an agent session, NFUA_AGENT_READONLY=1,
NFUA_AUTOMATION=1 or NFUA_TEST set).
Exit: 0 done, 1 failed or refused, 2 usage.
";

struct Args {
    probe_json: bool,
    dry_run: bool,
    unattended: Option<String>,
    validate: Option<String>,
    probe_file: Option<String>,
    events_json: bool,
    print_commands: bool,
    demo_probe: Option<String>,
    screenshot_steps: Option<String>,
    warning: Option<(String, String)>,
    check_nvidia: bool,
    screenshot: Option<String>,
}

fn parse(argv: &[String]) -> Result<Option<Args>, String> {
    let mut a = Args {
        probe_json: false,
        dry_run: false,
        unattended: None,
        validate: None,
        probe_file: None,
        events_json: false,
        print_commands: false,
        demo_probe: None,
        screenshot_steps: None,
        warning: None,
        check_nvidia: false,
        screenshot: None,
    };
    let mut it = argv.iter();
    while let Some(x) = it.next() {
        let mut val = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a file"));
        match x.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("nfua-setup {VERSION}");
                return Ok(None);
            }
            "--plan-template" => {
                println!("{}", serde_json::to_string_pretty(&template()).unwrap_or_default());
                return Ok(None);
            }
            "--probe-json" => a.probe_json = true,
            "--dry-run" => a.dry_run = true,
            "--events-json" => a.events_json = true,
            "--print-commands" => a.print_commands = true,
            "--unattended" => a.unattended = Some(val("--unattended")?),
            "--validate" => a.validate = Some(val("--validate")?),
            "--probe" => a.probe_file = Some(val("--probe")?),
            "--demo-probe" => a.demo_probe = Some(val("--demo-probe")?),
            "--screenshot-steps" => a.screenshot_steps = Some(val("--screenshot-steps")?),
            "--screenshot" => a.screenshot = Some(val("--screenshot")?),
            "--check-nvidia-warning" => a.check_nvidia = true,
            "--warning" => {
                let (Some(t), Some(x)) = (it.next(), it.next()) else {
                    return Err("--warning needs TITLE and TEXT".into());
                };
                a.warning = Some((t.clone(), x.clone()));
            }
            other => return Err(format!("unknown option {other:?} (see --help)")),
        }
    }
    Ok(Some(a))
}

fn template() -> plan::InstallPlan {
    plan::InstallPlan {
        mode: plan::TargetMode::EraseDisk { disk: "/dev/nvme0n1".into() },
        account: plan::AccountConfig {
            full_name: "Anna Smith".into(),
            username: "anna".into(),
            password: "change me".into(),
            hostname: "anna-pc".into(),
            autologin: false,
        },
        region: nfua_setup::system::region_for_locale("uk_UA.UTF-8").unwrap_or_else(nfua_setup::system::default_region),
        locale_code: "uk".into(),
        install_lang_extras: false,
        uefi: true,
        squashfs_path: probe::SQUASHFS_CANDIDATES[0].into(),
        root_fs: plan::RootFs::Btrfs,
        continue_on_shared_esp: true,
        oobe: plan::OobeConfig { scale: Some(1.0), theme: "dark".into(), ui_style: "classic".into(), ..Default::default() },
        encrypt_luks2: false,
        luks_passphrase: String::new(),
        reboot: false,
    }
}

fn load_probe(file: Option<&str>) -> Result<probe::SystemProbe, String> {
    match file {
        Some(f) => {
            let t = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?;
            serde_json::from_str(&t).map_err(|e| format!("{f}: {e}"))
        }
        None => probe::probe_system(),
    }
}

/// A plan in either schema (native or the flat version 1 plan).
/// When `enforce_secret_perms` is true (real unattended installs) and `f` is a regular file
/// carrying a plaintext account password or LUKS2 passphrase, verifies on the opened FD (`fstat`)
/// that the file is owned by root or the current UID and is neither group- nor world-readable.
fn load_plan_checked(
    f: &str,
    probe: &probe::SystemProbe,
    enforce_secret_perms: bool,
) -> Result<plan::InstallPlan, String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let mut file = std::fs::File::open(f).map_err(|e| format!("{f}: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("{f}: stat: {e}"))?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| format!("{f}: {e}"))?;
    let parsed = plan::InstallPlan::from_json_any(&text, probe)?;
    if enforce_secret_perms && meta.file_type().is_file() {
        let has_secret =
            !parsed.account.password.is_empty() || (parsed.encrypt_luks2 && !parsed.luks_passphrase.is_empty());
        if has_secret {
            // SAFETY: geteuid has no preconditions.
            let my_uid = unsafe { libc::geteuid() };
            let uid = meta.uid();
            if uid != 0 && uid != my_uid {
                return Err(format!(
                    "Refusing plan file {f}: contains plaintext password/passphrase but is owned by uid {uid} (expected root or uid {my_uid})"
                ));
            }
            let mode = meta.permissions().mode() & 0o777;
            if (mode & 0o077) != 0 {
                return Err(format!(
                    "Refusing plan file {f}: contains plaintext password/passphrase with insecure permissions {mode:04o} (must not be group/world-readable; run `chmod 0600 {f}`)"
                ));
            }
        }
    }
    Ok(parsed)
}

/// The contract's failure line (stdout, read by the ISO's install test).
fn failed(reason: &str) {
    use std::io::Write;
    println!("nfua-setup: FAILED: {}", reason.replace('\n', " "));
    let _ = std::io::stdout().flush();
}

fn print_summary(steps: &[plan::PlanSummaryStep]) {
    for s in steps {
        println!("  {} {:<14} {}", if s.destructive { "!" } else { "-" }, s.title, s.detail);
    }
}

fn real_main() -> Result<u8, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(a) = parse(&argv).map_err(|e| {
        eprintln!("nfua-setup: {e}");
        "usage".to_string()
    })?
    else {
        return Ok(0);
    };
    if a.check_nvidia || a.warning.is_some() {
        return warnings(&a);
    }
    if a.screenshot.is_some() {
        eprintln!("nfua-setup: --screenshot goes with --warning or --check-nvidia-warning");
        return Ok(2);
    }
    if a.probe_json {
        let p = load_probe(a.probe_file.as_deref())?;
        println!("{}", serde_json::to_string_pretty(&p).map_err(|e| e.to_string())?);
        return Ok(0);
    }
    if let Some(f) = &a.validate {
        let pr = load_probe(a.probe_file.as_deref())?;
        let p = load_plan_checked(f, &pr, false)?;
        return match plan::validate_plan(&p, &pr) {
            Ok(steps) => {
                println!("The plan is valid:");
                print_summary(&steps);
                Ok(0)
            }
            Err(errs) => {
                eprintln!("The plan is refused:");
                for e in errs {
                    eprintln!("  x {e}");
                }
                Ok(1)
            }
        };
    }
    if let Some(f) = &a.unattended {
        return match unattended(&a, f) {
            Ok(()) => Ok(0),
            Err(e) => {
                if a.events_json {
                    eprintln!("nfua-setup: FAILED: {}", e.replace('\n', " "));
                } else {
                    failed(&e);
                }
                eprintln!("nfua-setup: {e}");
                Ok(1)
            }
        };
    }
    if a.demo_probe.is_some() || a.screenshot_steps.is_some() {
        if a.screenshot_steps.is_some() && !a.dry_run {
            eprintln!("nfua-setup: --screenshot-steps goes with --dry-run");
            return Ok(2);
        }
        let probe = match &a.demo_probe {
            Some(f) => Some(load_probe(Some(f))?),
            None => None,
        };
        if probe.is_some() && !a.dry_run {
            eprintln!("nfua-setup: --demo-probe goes with --dry-run (a real install looks at this computer itself)");
            return Ok(2);
        }
        let opts = ui::WizardOptions { probe, dry_run: a.dry_run, screenshot_dir: a.screenshot_steps.clone().map(Into::into) };
        return ui::run_wizard_with(opts).map(|c| c.clamp(0, 255) as u8);
    }
    if a.dry_run || a.probe_file.is_some() || a.events_json || a.print_commands {
        eprintln!("nfua-setup: --dry-run, --probe, --events-json and --print-commands go with --unattended (see --help)");
        return Ok(2);
    }
    ui::run_wizard().map(|c| c.clamp(0, 255) as u8)
}

/// `--warning` and `--check-nvidia-warning` (exit codes of [`ui::warning`]).
fn warnings(a: &Args) -> Result<u8, String> {
    use nfua_setup::gpu_warning;
    use ui::warning::{Dialog, CONTINUE};
    if a.check_nvidia && a.warning.is_some() {
        eprintln!("nfua-setup: --warning and --check-nvidia-warning go alone");
        return Ok(2);
    }
    let nv = gpu_warning::check(&gpu_warning::Sources::from_env());
    let dialog = match (&a.warning, &nv) {
        (Some((title, text)), _) => Dialog {
            title: title.clone(),
            text: text.clone(),
            // the graphics notice rides along with any installer warning (once)
            note: nv.as_ref().filter(|w| w.title != *title).map(|w| (w.title.clone(), w.body.clone())),
            notice_only: false,
        },
        (None, Some(w)) => Dialog { title: w.title.clone(), text: w.body.clone(), note: None, notice_only: true },
        (None, None) => {
            if a.dry_run {
                println!("nvidia-warning: none");
            }
            return Ok(CONTINUE as u8);
        }
    };
    if a.dry_run {
        if a.check_nvidia {
            println!("nvidia-warning: show");
            for d in nv.iter().flat_map(|w| &w.devices) {
                println!("device: {} {}", d.addr, d.driver.as_deref().unwrap_or("(no driver)"));
            }
        }
        println!("title: {}", dialog.title);
        println!("{}", dialog.text);
        if let Some((t, b)) = &dialog.note {
            println!("note: {t}\n{b}");
        }
        return Ok(CONTINUE as u8);
    }
    if let Some(f) = &a.screenshot {
        let s = ui::common::shm_surface::detect_scale_strict(None, 0).max(1.0);
        ui::warning::screenshot(&dialog, s, std::path::Path::new(f))?;
        println!("{f}");
        return Ok(CONTINUE as u8);
    }
    Ok(ui::warning::show(&dialog).clamp(0, 255) as u8)
}

fn unattended(a: &Args, f: &str) -> Result<(), String> {
    {
        if !a.dry_run && a.probe_file.is_some() {
            return Err("--probe is for dry runs only: a real install looks at this computer itself".into());
        }
        let pr = load_probe(a.probe_file.as_deref())?;
        let p = load_plan_checked(f, &pr, !a.dry_run)?;
        let reboot = p.reboot;
        if let Ok(steps) = plan::validate_plan(&p, &pr) {
            if !a.events_json {
                println!("{}", if a.dry_run { "Dry run (nothing is written):" } else { "Installing NFUA OS:" });
                print_summary(&steps);
            }
        }
        runner::install_signal_handlers();
        let (tx, rx) = std::sync::mpsc::channel::<runner::ProgressEvent>();
        let opts = runner::RunOptions {
            dry_run: a.dry_run,
            quiet_stdout: a.events_json,
            ..Default::default()
        };
        let worker = std::thread::spawn(move || runner::run_install_with(&p, &pr, &opts, tx));
        for ev in rx {
            if a.events_json {
                println!("{}", serde_json::to_string(&ev).unwrap_or_default());
            } else {
                let rate = match (ev.speed_mbs, ev.eta_secs) {
                    (Some(s), Some(e)) => format!("  ({s:.0} MB/s, {e} s left)"),
                    _ => String::new(),
                };
                let pct = if ev.percent <= 0.0 { 0.0 } else { ev.percent };
                let line = format!("[{:>2}/{}] {:5.1}%  {}: {}{rate}", ev.step_idx + 1, ev.step_count, pct, ev.stage, ev.detail);
                if ev.error.is_some() {
                    eprintln!("{line}");
                } else {
                    println!("{line}");
                }
            }
        }
        let report = worker.join().map_err(|_| "the install thread panicked".to_string())??;
        if reboot {
            if a.dry_run {
                if a.events_json {
                    eprintln!("nfua-setup: dry run: would restart now (systemctl -i reboot)");
                } else {
                    println!("nfua-setup: dry run: would restart now (systemctl -i reboot)");
                }
            } else {
                if a.events_json {
                    eprintln!("nfua-setup: restarting");
                } else {
                    println!("nfua-setup: restarting");
                }
                match std::process::Command::new("systemctl").args(["-i", "reboot"]).status() {
                    Ok(s) if s.success() => {}
                    Ok(s) => return Err(format!("reboot command (systemctl -i reboot) failed ({s})")),
                    Err(e) => return Err(format!("reboot command (systemctl -i reboot) failed: {e}")),
                }
            }
        }
        if a.print_commands {
            println!("Commands:");
            for c in &report.commands {
                println!("  {c}");
            }
            println!("Files:");
            for f in &report.files {
                println!("  {f}");
            }
        }
        Ok(())
    }
}

fn main() -> ExitCode {
    match real_main() {
        Ok(c) => ExitCode::from(c),
        Err(e) if e == "usage" => ExitCode::from(2),
        Err(e) => {
            eprintln!("nfua-setup: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn load_plan_checked_enforces_0600_for_real_secret_plans_only() {
        let dir = std::env::temp_dir().join(format!("nfua-setup-main-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plan_path = dir.join("secret-plan.json");
        let body = serde_json::to_string(&template()).unwrap();
        std::fs::write(&plan_path, &body).unwrap();
        std::fs::set_permissions(&plan_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let pr = probe::SystemProbe::default();
        // Dry-run / validate mode allows 0644 fixture files
        assert!(load_plan_checked(plan_path.to_str().unwrap(), &pr, false).is_ok());
        // Real install rejects 0644 file carrying plaintext password
        let err = load_plan_checked(plan_path.to_str().unwrap(), &pr, true).unwrap_err();
        assert!(err.contains("0644") && err.contains("chmod 0600"), "{err}");

        // Tightening to 0600 passes real install check
        std::fs::set_permissions(&plan_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load_plan_checked(plan_path.to_str().unwrap(), &pr, true).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
