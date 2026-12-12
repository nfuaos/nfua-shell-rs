//! App icon apply/restart and launcher refresh mirroring `nfua_studio/apply.py`.

use crate::catalog::{apps_dir, Slot};
use crate::gate;
use crate::userlayer::ChoiceEntry;
use nfua_common_rs::i18n;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const SHELL: &str = "nfua-shell";
pub const START_MENU: &str = "nfua-startmenu";

#[derive(Debug, Clone)]
pub struct ShellAppEntry {
    pub id: String,
    pub kind: String,
}

/// Parse `<apps>/nfua-shell/apps.toml` for `{folder_name -> {id, kind}}`.
pub fn shell_apps() -> HashMap<String, ShellAppEntry> {
    let mut out = HashMap::new();
    let Some(base) = apps_dir() else {
        return out;
    };
    let toml_path = base.join(SHELL).join("apps.toml");
    let Ok(text) = fs::read_to_string(&toml_path) else {
        return out;
    };
    let mut cur_dir: Option<String> = None;
    let mut cur_id: Option<String> = None;
    let mut cur_kind = "ondemand".to_string();

    let flush = |out: &mut HashMap<String, ShellAppEntry>,
                 dir: &mut Option<String>,
                 id: &mut Option<String>,
                 kind: &mut String| {
        if let (Some(d), Some(i)) = (dir.take(), id.take()) {
            let folder_base = Path::new(&d)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&d)
                .to_string();
            out.insert(
                folder_base,
                ShellAppEntry {
                    id: i,
                    kind: std::mem::replace(kind, "ondemand".to_string()),
                },
            );
        } else {
            *dir = None;
            *id = None;
            *kind = "ondemand".to_string();
        }
    };

    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line == "[[app]]" {
            flush(&mut out, &mut cur_dir, &mut cur_id, &mut cur_kind);
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match key {
                "dir" => cur_dir = Some(val),
                "id" => cur_id = Some(val),
                "kind" => cur_kind = val,
                _ => {}
            }
        }
    }
    flush(&mut out, &mut cur_dir, &mut cur_id, &mut cur_kind);
    out
}

pub fn how(slot: &Slot, table: &HashMap<String, ShellAppEntry>) -> (Option<&'static str>, Option<String>) {
    if slot.folder.is_none() {
        return (None, None);
    }
    let Some(row) = table.get(&slot.new_name) else {
        return (None, None);
    };
    if row.kind == "resident" {
        (Some("restart"), Some(row.id.clone()))
    } else {
        (Some("next-start"), Some(row.id.clone()))
    }
}

pub fn find_command(name: &str) -> Option<PathBuf> {
    let path_var = env::var("PATH").unwrap_or_default();
    for dir in path_var.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn restart_app(app_id: &str) -> Result<Vec<String>, String> {
    gate::check().map_err(|r| r.to_string())?;
    let Some(cmd) = find_command(SHELL) else {
        return Err(format!("the shell tool ({SHELL}) is not installed"));
    };
    let argv = vec![
        cmd.to_string_lossy().to_string(),
        "--restart".to_string(),
        app_id.to_string(),
    ];
    let mut child = Command::new(&cmd)
        .args(["--restart", app_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to launch {SHELL}: {e}"))?;
    // Reap off the UI thread so a finished restart never lingers as a zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(argv)
}

pub fn is_launcher_slot(slot_id: &str) -> bool {
    slot_id.ends_with(".app")
}

pub fn launcher_apps(
    before: &BTreeMap<String, ChoiceEntry>,
    after: &BTreeMap<String, ChoiceEntry>,
) -> Vec<String> {
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    keys.extend(before.keys());
    keys.extend(after.keys());
    let mut out = Vec::new();
    for k in keys {
        if is_launcher_slot(k) && before.get(k) != after.get(k) {
            if let Some(stem) = k.strip_suffix(".app") {
                out.push(stem.to_string());
            }
        }
    }
    out.sort();
    out
}

pub fn after_change(
    before: &BTreeMap<String, ChoiceEntry>,
    after: &BTreeMap<String, ChoiceEntry>,
    plan: bool,
) -> Option<Value> {
    let apps = launcher_apps(before, after);
    if apps.is_empty() {
        return None;
    }
    let mut changed_count = 0usize;
    let mut menu_reloaded = Value::Bool(false);
    if !plan && gate::check().is_ok() {
        // Ask nfua_common.assets --refresh-launchers if available (non-fatal)
        if let Some(py) = find_command("python3") {
            let mut cmd = Command::new(py);
            cmd.args(["-m", "nfua_common.assets", "--refresh-launchers"])
                .args(&apps)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                        changed_count = v.get("changed").and_then(Value::as_u64).unwrap_or(0) as usize;
                    }
                }
            }
        }
        if changed_count > 0 {
            if let Some(sm) = find_command(START_MENU) {
                let ok = Command::new(sm)
                    .arg("--reload")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                menu_reloaded = Value::Bool(ok);
            }
        }
    }
    Some(json!({
        "changed": changed_count,
        "written": [],
        "removed": [],
        "restored": [],
        "skipped": [],
        "problems": [],
        "apps": apps,
        "menu_reload": menu_reloaded,
        "plan": plan,
    }))
}

pub fn summary(res: Option<&Value>) -> Option<String> {
    let r = res?;
    if let Some(err) = r.get("error").and_then(Value::as_str) {
        return Some(format!(
            "{} ({err}).",
            i18n::tr_dyn("Launcher icons: not refreshed")
        ));
    }
    let n = r.get("changed").and_then(Value::as_u64).unwrap_or(0);
    let is_plan = r.get("plan").and_then(Value::as_bool).unwrap_or(false);
    let mut bits = vec![if n > 0 {
        format!(
            "{}: {n} {} {}",
            i18n::tr("Launcher icons"),
            if n == 1 {
                i18n::tr("file")
            } else {
                i18n::tr("files")
            },
            if is_plan {
                i18n::tr_dyn("would change")
            } else {
                i18n::tr_dyn("changed")
            }
        )
    } else {
        i18n::tr("Launcher icons: already up to date").to_string()
    }];
    match r.get("menu_reload") {
        Some(Value::Bool(true)) => bits.push(i18n::tr("the Start menu was reloaded").to_string()),
        Some(Value::String(why)) => bits.push(format!(
            "{} ({why})",
            i18n::tr("the Start menu was not reloaded")
        )),
        _ if is_plan && n > 0 => bits.push(i18n::tr("then the Start menu reloads").to_string()),
        _ => {}
    }
    Some(format!("{}.", bits.join("; ")))
}
