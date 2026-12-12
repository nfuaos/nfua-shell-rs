//! Dry-run planning (`--plan open AREA`) and detached launching of owning apps
//! mirroring `nfua_security/launch.py`.

use crate::checks::{Action, Tile};
use crate::probes::Probe;
use crate::safety;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Resolve `[command, args...]` for an action, or `None` if its owning app is not installed.
pub fn argv_of(act: &Action, probe: &Probe) -> Option<Vec<String>> {
    let arg_refs: Vec<&str> = act.args.iter().map(String::as_str).collect();
    probe.app_argv(&act.app, &arg_refs)
}

/// Human-readable command line for the UI: the home folder is shown as `~` so the
/// account name never appears in the window (or in screenshots of it).
pub fn display_argv(argv: &[String], home: Option<&str>) -> String {
    let home = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty());
    argv.iter()
        .map(|a| match home {
            Some(h) if a == h => "~".to_string(),
            Some(h) if a.starts_with(&format!("{h}/")) => format!("~{}", &a[h.len()..]),
            _ => a.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the `--plan open AREA` JSON payload (always read-only).
pub fn plan(tile: &Tile, probe: &Probe) -> Value {
    let mut buttons = Vec::new();
    if let Some(ref fix) = tile.fix {
        let argv = argv_of(fix, probe);
        buttons.push(json!({
            "kind": "fix",
            "label": fix.label,
            "app": fix.app,
            "argv": argv,
            "installed": argv.is_some(),
        }));
    }
    for m in &tile.more {
        let argv = argv_of(m, probe);
        buttons.push(json!({
            "kind": "more",
            "label": m.label,
            "app": m.app,
            "argv": argv,
            "installed": argv.is_some(),
        }));
    }
    let why = safety::gate_env(&probe.env);
    let mut out = Map::new();
    out.insert("area".into(), json!(tile.id));
    out.insert("state".into(), json!(tile.state));
    out.insert("buttons".into(), Value::Array(buttons));
    out.insert("would_open".into(), json!(why.is_none()));
    if let Some(w) = why {
        out.insert("why".into(), json!(w));
    }
    Value::Object(out)
}

/// Open the app owning an action (detached), or record into `$NFUA_SECURITY_OPENED` in test harness.
/// Always refused when automation / read-only gate is active.
pub fn open_action(act: &Action, probe: &Probe) -> (bool, String) {
    if let Some(why) = safety::gate_env(&probe.env) {
        return (false, why);
    }
    let Some(argv) = argv_of(act, probe) else {
        return (false, format!("{} is not installed.", act.app));
    };

    let rec = probe
        .env
        .get("NFUA_SECURITY_OPENED")
        .filter(|s| !s.is_empty())
        .cloned();
    if safety::in_harness_env(&probe.env) || rec.is_some() {
        let Some(rec_path) = rec else {
            return (
                false,
                "test harness without $NFUA_SECURITY_OPENED: nothing is started".to_string(),
            );
        };
        let line = json!({
            "argv": argv,
            "label": act.label,
        });
        match OpenOptions::new().create(true).append(true).open(&rec_path) {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{line}") {
                    return (false, format!("Could not record launch: {e}"));
                }
                return (true, "recorded".to_string());
            }
            Err(e) => return (false, format!("Could not record launch: {e}")),
        }
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for k in probe.env.keys() {
        if k.starts_with("NFUA_SECURITY_") {
            cmd.env_remove(k);
        }
    }
    // Detach into its own session so closing Security never kills the opened app.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(mut child) => {
            // The opened app outlives nothing here but is still our child: reap it when it
            // exits so a long-running Security window never collects zombies.
            let _ = std::thread::Builder::new()
                .name("reap-opened-app".into())
                .spawn(move || {
                    let _ = child.wait();
                });
            (true, "started".to_string())
        }
        Err(e) => {
            let base = Path::new(&argv[0])
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&argv[0]);
            (false, format!("Could not start {base}: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// Regression (2026-12-04 manual QA): the gated "Would open:" hint printed the full
    /// home path, putting the account name into the window and its screenshots.
    #[test]
    fn test_display_argv_hides_home_folder() {
        let argv = v(&["/home/someone/.local/bin/nfua-firewall", "--page", "onoff"]);
        assert_eq!(
            display_argv(&argv, Some("/home/someone")),
            "~/.local/bin/nfua-firewall --page onoff"
        );
        assert_eq!(
            display_argv(&argv, Some("/home/someone/")),
            "~/.local/bin/nfua-firewall --page onoff"
        );
        // A sibling folder that merely shares the prefix is not the home folder.
        let other = v(&["/home/someone2/bin/app"]);
        assert_eq!(display_argv(&other, Some("/home/someone")), "/home/someone2/bin/app");
        // System paths and an unknown / empty home are left alone.
        let sys = v(&["/usr/bin/nfua-settings", "--page", "performance"]);
        assert_eq!(
            display_argv(&sys, Some("/home/someone")),
            "/usr/bin/nfua-settings --page performance"
        );
        assert_eq!(display_argv(&argv, None), argv.join(" "));
        assert_eq!(display_argv(&argv, Some("")), argv.join(" "));
    }

    fn zombie_children() -> Vec<String> {
        let mut out = Vec::new();
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
            return out;
        };
        for t in tasks.flatten() {
            let kids = std::fs::read_to_string(t.path().join("children")).unwrap_or_default();
            for pid in kids.split_whitespace() {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                // "<pid> (<comm>) <state> ..."
                if let Some(rest) = stat.rsplit_once(") ") {
                    if rest.1.starts_with('Z') && stat.contains("(true)") {
                        out.push(pid.to_string());
                    }
                }
            }
        }
        out
    }

    /// Wave-2 regression: an opened app that exits was never waited for and stayed a
    /// zombie for the lifetime of the Security window.
    #[test]
    fn test_opened_app_is_reaped() {
        let mut env = std::collections::HashMap::new();
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        let probe = Probe::from_env(env);
        let act = Action::new("Open true", "true", &[]);
        let (ok, why) = open_action(&act, &probe);
        assert!(ok, "{why}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if zombie_children().is_empty() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "zombie left: {:?}", zombie_children());
        }
    }

    #[test]
    fn test_open_action_refused_when_gated_or_missing() {
        let mut env = std::collections::HashMap::new();
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        env.insert("NFUA_SECURITY_READONLY".to_string(), "1".to_string());
        let act = Action::new("Open true", "true", &[]);
        let (ok, why) = open_action(&act, &Probe::from_env(env.clone()));
        assert!(!ok && why.contains("Read-only"));

        env.remove("NFUA_SECURITY_READONLY");
        let missing = Action::new("Open x", "nfua-no-such-app-xyz", &[]);
        let (ok, why) = open_action(&missing, &Probe::from_env(env));
        assert!(!ok && why.contains("not installed"), "{why}");
    }
}
