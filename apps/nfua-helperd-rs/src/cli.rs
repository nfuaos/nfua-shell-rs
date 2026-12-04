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
  --restore-apt-hook   a restore point before package changes (DPkg::Pre-Install-Pkgs, list on stdin);
                       always exits 0 so package changes are never stopped
  --root DIR           with a restore job: a test system tree instead of / (never / itself)
";

pub fn run(args: Vec<String>) -> i32 {
    let mut cfg = Config::default();
    let mut service = None;
    let mut mode = None;
    let mut root = None;
    let mut state = None;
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
            | "--restore-apt-hook" => {
                if mode.is_some() {
                    return usage("only one of the modes at a time");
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
        assert_eq!(v["services"].as_array().unwrap().len(), 13);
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
