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
    for (k, _) in &probe.env {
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
        Ok(_) => (true, "started".to_string()),
        Err(e) => {
            let base = Path::new(&argv[0])
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&argv[0]);
            (false, format!("Could not start {base}: {e}"))
        }
    }
}
