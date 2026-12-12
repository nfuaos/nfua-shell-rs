//! Command line. Only `--service` touches the system bus, and only as root.

use crate::services::registry::{self, SERVICES};
use crate::Config;
use serde_json::json;

const USAGE: &str = "\
nfua-helperd: root helper of the NFUA OS system tools (started by the system bus)

  --service NAME     serve one service of --list-services, or all (root only)
  --state-dir DIR    with --service / --status: parent of the state folders (default /var/lib)
  --status           what is installed here, as JSON (reads files only)
  --list-services    the services in this binary
  --version          the version

  restore point jobs (root only; started by systemd units and the package manager):
  --restore-boot       carry out a scheduled restore (nfua-restore-boot.service); nothing pending = exit 0
  --restore-scheduled  a Scheduled restore point (nfua-restore-scheduled.timer), when a schedule is chosen
  --restore-apt-hook   a restore point before package changes (older hook files; nfua-snapshot apt-plan does
                       the same through /etc/apt/apt.conf.d/80-nfua-btrfs-snapshot; list on stdin);
                       always exits 0 so package changes are never stopped
  --root DIR           with a restore job: a test system tree instead of / (never / itself)

  graphics card job (root only; started by nfua-gpu-clocks.service):
  --gpu-boot-apply     set the kept clock policy again (/etc/nfua/gpu-clocks.json, else the snappy
                       memory floor); on battery power or without an NVIDIA card nothing is done, exit 0

  processor job (root only; started by nfua-cpu-clocks.service):
  --cpu-boot-apply     set the kept processor clock policy again (/etc/nfua/cpu-clocks.json, else the
                       balanced preset); on battery power or without cpufreq nothing is done, exit 0

  charge limit job (root only; started by nfua-settings-charge-limit.service):
  --chargelimit-boot   reapply the saved battery charge limit (/var/lib/nfua-settings/charge-limit.json)

  kernel job (root only; started by nfua-kernel-ok.timer once the desktop is up):
  --kernel-boot-ok     remember that the running kernel started this system fine (the kernel pruner
                       keeps such kernels as the way back)

  firewall boot job (root only; started by nfua-firewall.service):
  --firewall-apply     apply /etc/nfua-firewall/config.json + /var/lib/nfua-firewall/state.json via
                       nftables (table inet nfua_firewall), or flush when disabled; then load the app
                       rules (App Guard) into the kernel
  --firewall-refresh-idents
                       pick up programs that changed on disk (package manager hook, path units)
  --firewall-bind-cgroup UNIT
                       a system unit with app rules started: enforce them on its new cgroup
  --firewall-revert-unconfirmed GEN
                       a risky app rule change was not confirmed in time: put the one before back
";

pub fn run(args: Vec<String>) -> i32 {
    let mut cfg = Config::default();
    let mut service = None;
    let mut mode = None;
    let mut root = None;
    let mut state = None;
    let mut operand: Option<String> = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--service" => match it.next() {
                Some(n) => service = Some(n),
                None => return usage("--service needs a name"),
            },
            "--state-dir" => match it.next().filter(|d| d.starts_with('/')) {
                Some(d) => state = Some(d),
                None => return usage("--state-dir needs a full path"),
            },
            "--root" => match it.next().filter(|d| d.starts_with('/')) {
                Some(d) => root = Some(d),
                None => return usage("--root needs a full path"),
            },
            "--status" | "--list-services" | "--version" | "--restore-boot" | "--restore-scheduled"
            | "--restore-apt-hook" | "--gpu-boot-apply" | "--cpu-boot-apply" | "--chargelimit-boot"
            | "--firewall-apply" | "--kernel-boot-ok" => {
                if mode.is_some() {
                    return usage("only one of the modes at a time");
                }
                mode = Some(a)
            }
            "--firewall-refresh-idents" | "--firewall-bind-cgroup" | "--firewall-revert-unconfirmed" => {
                if mode.is_some() {
                    return usage("only one of the modes at a time");
                }
                if a != "--firewall-refresh-idents" {
                    match it.next() {
                        Some(v) => operand = Some(v),
                        None => return usage(&format!("{a} needs a value")),
                    }
                }
                mode = Some(a)
            }
            "--help" | "-h" => {
                print!("{USAGE}");
                return 0;
            }
            _ => return usage(&format!("unknown option {a}")),
        }
    }
    let job = mode.as_deref().is_some_and(|m| m.starts_with("--restore-"));
    if let Some(r) = root {
        if !job {
            return usage("--root only goes with a restore job");
        }
        if std::fs::canonicalize(&r).map(|p| p == std::path::Path::new("/")).unwrap_or(true) {
            return usage("--root must be an existing test folder, never /");
        }
        cfg = Config::with_root(r);
    }
    if let Some(d) = state {
        cfg.state_base = d.into();
    }
    match (mode.as_deref(), service) {
        (Some(m), None) if job => return restore_job(m, cfg),
        (Some("--gpu-boot-apply"), None) => return gpu_boot(cfg),
        (Some("--cpu-boot-apply"), None) => return cpu_boot(cfg),
        (Some("--chargelimit-boot"), None) => return chargelimit_boot(cfg),
        (Some("--firewall-apply"), None) => return firewall_boot(cfg),
        (Some("--kernel-boot-ok"), None) => return kernel_boot_ok(&cfg),
        (Some(m @ ("--firewall-refresh-idents" | "--firewall-bind-cgroup" | "--firewall-revert-unconfirmed")), None) => {
            return firewall_job(m, operand.as_deref().unwrap_or(""), cfg)
        }
        (Some("--version"), None) => println!("nfua-helperd {}", env!("CARGO_PKG_VERSION")),
        (Some("--list-services"), None) => print!("{}", list_services()),
        (Some("--status"), None) => println!("{}", status(&cfg)),
        (None, Some(name)) => return serve(&name, cfg),
        (None, None) => return usage("nothing to do"),
        _ => return usage("--service cannot be combined with that option"),
    }
    0
}

/// The restore point jobs, with the real programs.
fn restore_job(mode: &str, cfg: Config) -> i32 {
    use crate::restore_modes::{Job, HOOK_INPUT_MAX};
    use std::sync::Arc;
    // Files and folders these jobs make are readable by the restore window.
    // SAFETY: `umask` only sets this process's file mode mask.
    unsafe { libc::umask(0o022) };
    let apt = mode == "--restore-apt-hook";
    let say: crate::restore_modes::Log = if apt {
        Arc::new(|t: &str| eprintln!("{t}"))
    } else {
        Arc::new(|t: &str| println!("{t}"))
    };
    let job = Job {
        disk: crate::points::real_disk(&cfg),
        cfg,
        runner: Arc::new(crate::runner::SystemRunner),
        env: std::env::vars().collect(),
        // SAFETY: `geteuid` has no preconditions.
        euid: unsafe { libc::geteuid() },
        log: say,
    };
    match mode {
        "--restore-boot" => job.boot(),
        "--restore-scheduled" => match job.scheduled() {
            Ok(m) => {
                println!("scheduled restore point {}", m["id"].as_str().unwrap_or(""));
                0
            }
            Err(why) => {
                println!("no scheduled point: {why}");
                // Only a refused job is an error; "nothing to do" is not.
                if why.starts_with("refused") { 3 } else { 0 }
            }
        },
        _ => {
            // The package manager must never fail because of a restore point.
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = std::io::stdin().lock().take(HOOK_INPUT_MAX as u64).read_to_end(&mut buf);
                let _ = job.apt_hook(&String::from_utf8_lossy(&buf));
            }));
            if run.is_err() {
                eprintln!("NFUA OS: no restore point made (internal error)");
            }
            0
        }
    }
}

/// The boot-time clock policy, with the real card tool. Never fails the start of the computer: only a
/// refused clock change is an error.
fn gpu_boot(cfg: Config) -> i32 {
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the graphics card is not changed inside a test harness");
        return 3;
    }
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: --gpu-boot-apply runs as root, started by nfua-gpu-clocks.service");
        return 3;
    }
    let runner = std::sync::Arc::new(crate::runner::SystemRunner);
    crate::services::gpu::boot_apply(cfg, runner, &|t: &str| println!("{t}"))
}

/// The boot-time processor policy, with the real sysfs. Never fails the start of the computer: only a
/// refused clock change is an error.
fn cpu_boot(cfg: Config) -> i32 {
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the processor clocks are not changed inside a test harness");
        return 3;
    }
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: --cpu-boot-apply runs as root, started by nfua-cpu-clocks.service");
        return 3;
    }
    let runner = std::sync::Arc::new(crate::runner::SystemRunner);
    crate::services::gpu::cpu_boot_apply(cfg, runner, &|t: &str| println!("{t}"))
}

/// The running kernel started the system fine: kept in booted.json for the kernel pruner.
fn kernel_boot_ok(cfg: &Config) -> i32 {
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the kernel records are not changed inside a test harness");
        return 3;
    }
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: --kernel-boot-ok runs as root, started by nfua-kernel-ok.service");
        return 3;
    }
    // The same check that blesses a start for the boot menu: a desktop (or login screen) that is
    // really up, not just a reached target while the display server crash-loops.
    let snap = crate::snapshot_modes::Snap::system(cfg);
    match snap.health() {
        crate::snapshot_modes::Health::Good => {}
        crate::snapshot_modes::Health::NotYet(why) | crate::snapshot_modes::Health::Unknown(why) => {
            eprintln!("nfua-helperd: the kernel is not recorded as good (yet): {why}");
            return 1;
        }
    }
    kernel_boot_record(cfg)
}

fn kernel_boot_record(cfg: &Config) -> i32 {
    match crate::kernels::record_booted(cfg) {
        Ok(abi) => {
            println!("kernel {abi} started fine");
            0
        }
        Err(e) => {
            eprintln!("nfua-helperd: {}", e.message);
            1
        }
    }
}

/// Reapply the kept battery charge limit at boot across all supported backends.
fn chargelimit_boot(cfg: Config) -> i32 {
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the battery charge limit is not changed inside a test harness");
        return 3;
    }
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: --chargelimit-boot runs as root, started by nfua-settings-charge-limit.service");
        return 3;
    }
    let runner = std::sync::Arc::new(crate::runner::SystemRunner);
    crate::services::chargelimit::boot_apply(cfg, runner, &|t: &str| println!("{t}"))
}

/// Apply the persisted nftables firewall ruleset at boot (or flush if disabled).
fn firewall_boot(cfg: Config) -> i32 {
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the firewall is not changed inside a test harness");
        return 3;
    }
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: --firewall-apply runs as root, started by nfua-firewall.service");
        return 3;
    }
    let runner = std::sync::Arc::new(crate::runner::SystemRunner);
    crate::services::firewall::boot_apply(cfg, runner, &|t: &str| println!("{t}"))
}

/// App Guard jobs started by systemd (path units, unit drop-ins, the revert timer) and the
/// package manager hook. A failure exits 1: a unit whose cgroup could not be bound to its rules
/// does not start unprotected, and a revert that did not happen shows as a failed job. (The
/// package manager hook ignores the exit code.)
fn firewall_job(mode: &str, operand: &str, cfg: Config) -> i32 {
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the firewall is not changed inside a test harness");
        return 3;
    }
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: {mode} runs as root");
        return 3;
    }
    let fw = crate::services::firewall::Firewall::new(cfg, std::sync::Arc::new(crate::runner::SystemRunner));
    let result = match mode {
        "--firewall-revert-unconfirmed" => match operand.parse::<u64>() {
            Ok(g) => fw.revert_unconfirmed(g).map(|done| {
                println!("{}", if done { format!("generation {g} was not confirmed: reverted") } else { "nothing to revert".into() })
            }),
            Err(_) => return usage("--firewall-revert-unconfirmed needs a generation number"),
        },
        "--firewall-bind-cgroup" => {
            if !crate::services::appguard::ident::valid_unit(operand) {
                return usage("--firewall-bind-cgroup needs a unit name such as name.service");
            }
            fw.refresh()
        }
        _ => fw.refresh(),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("nfua-helperd: {mode}: {}", e.message);
            1
        }
    }
}

fn usage(problem: &str) -> i32 {
    eprint!("nfua-helperd: {problem}\n\n{USAGE}");
    2
}

pub fn list_services() -> String {
    SERVICES.iter().map(|i| format!("{}\t{}\t{}\n", i.key, i.iface, i.path)).collect()
}

pub fn status(cfg: &Config) -> String {
    let rows: Vec<_> = SERVICES
        .iter()
        .map(|i| {
            let file = cfg.path(&format!("/usr/share/dbus-1/system-services/{}.service", i.iface));
            let exec = std::fs::read_to_string(&file).unwrap_or_default();
            json!({
                "service": i.key,
                "bus_name": i.iface,
                "activation_file": file.is_file(),
                "served_by_nfua_helperd":
                    exec.lines().any(|l| l.starts_with("Exec=") && l.contains("nfua-helperd")),
                "state_dir": cfg.state_dir(i.state_dir),
                "state_dir_exists": cfg.state_dir(i.state_dir).is_dir(),
            })
        })
        .collect();
    let v = json!({"version": env!("CARGO_PKG_VERSION"), "services": rows});
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

fn serve(name: &str, cfg: Config) -> i32 {
    if name != "all" && !SERVICES.iter().any(|i| i.key == name) {
        return usage(&format!("unknown service {name}"));
    }
    let set = |k: &str| std::env::var_os(k).is_some();
    if set("NFUA_HARNESS") || set("NFUA_NO_BUS") || set("NFUA_HIDDEN_DISPLAY") {
        eprintln!("nfua-helperd: the real system bus is not used inside a test harness");
        return 3;
    }
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("nfua-helperd: --service runs as root, started by the system bus");
        return 3;
    }
    match registry::run_system(name, cfg) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("nfua-helperd: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_root;

    #[test]
    fn bad_command_lines_are_refused() {
        let run = |a: &[&str]| run(a.iter().map(|s| s.to_string()).collect());
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["--service"]), 2);
        assert_eq!(run(&["--service", "nothing"]), 2);
        assert_eq!(run(&["--service", "all", "--status"]), 2);
        assert_eq!(run(&["--state-dir", "relative"]), 2);
        assert_eq!(run(&["--root", "/x"]), 2);
        assert_eq!(run(&["--version"]), 0);
        assert_eq!(run(&["--restore-boot", "--restore-scheduled"]), 2);
        assert_eq!(run(&["--restore-boot", "--service", "all"]), 2);
        assert_eq!(run(&["--status", "--root", "/tmp"]), 2);
        assert_eq!(run(&["--restore-boot", "--root", "/"]), 2);
        assert_eq!(run(&["--restore-boot", "--root", "relative"]), 2);
        // The boot job of the card takes no test root and no other mode (never runs the real tool here).
        assert_eq!(run(&["--gpu-boot-apply", "--root", "/tmp"]), 2);
        assert_eq!(run(&["--gpu-boot-apply", "--status"]), 2);
        assert_eq!(run(&["--gpu-boot-apply", "--service", "gpu"]), 2);
        // The same for the processor and charge limit jobs.
        assert_eq!(run(&["--cpu-boot-apply", "--root", "/tmp"]), 2);
        assert_eq!(run(&["--cpu-boot-apply", "--gpu-boot-apply"]), 2);
        assert_eq!(run(&["--cpu-boot-apply", "--service", "gpu"]), 2);
        assert_eq!(run(&["--cpu-boot-apply", "--state-dir", "relative"]), 2);
        assert_eq!(run(&["--chargelimit-boot", "--root", "/tmp"]), 2);
        assert_eq!(run(&["--chargelimit-boot", "--status"]), 2);
        assert_eq!(run(&["--chargelimit-boot", "--service", "chargelimit"]), 2);
        assert_eq!(run(&["--chargelimit-boot", "--state-dir", "relative"]), 2);
        assert_eq!(run(&["--firewall-apply", "--root", "/tmp"]), 2);
        assert_eq!(run(&["--firewall-apply", "--status"]), 2);
        assert_eq!(run(&["--firewall-apply", "--service", "firewall"]), 2);
        assert_eq!(run(&["--firewall-apply", "--state-dir", "relative"]), 2);
    }

    #[test]
    fn restore_jobs_with_nothing_to_do_exit_at_once() {
        let r = temp_root("cli-jobs");
        let root = r.path("/").to_string_lossy().into_owned();
        let state = r.path("/state").to_string_lossy().into_owned();
        let run = |a: &[&str]| run(a.iter().map(|s| s.to_string()).collect());
        // Nothing pending; no settings file = protection off: nothing is read from or written to /.
        assert_eq!(run(&["--restore-boot", "--root", &root, "--state-dir", &state]), 0);
        assert_eq!(run(&["--restore-scheduled", "--root", &root, "--state-dir", &state]), 0);
        assert!(!r.path("/state/nfua-restore/job.lock").exists());
    }

    #[test]
    fn status_reads_only_the_given_root() {
        let r = temp_root("status");
        let v: serde_json::Value = serde_json::from_str(&status(&r.config())).unwrap();
        assert_eq!(v["services"].as_array().unwrap().len(), 14);
        assert_eq!(v["services"][0]["activation_file"], false);
        r.write(
            "/usr/share/dbus-1/system-services/io.github.nfuaos.Firewall1.service",
            "[D-BUS Service]\nExec=/usr/libexec/nfua/nfua-helperd --service firewall\n",
        );
        let v: serde_json::Value = serde_json::from_str(&status(&r.config())).unwrap();
        assert_eq!(v["services"][0]["served_by_nfua_helperd"], true);
        assert!(list_services().contains("devmgr\tio.github.nfuaos.DevMgr1"));
    }
}
