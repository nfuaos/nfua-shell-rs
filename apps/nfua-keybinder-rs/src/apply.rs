//! Turning a plan into atomic, reversible writes: gate check, automatic per-run backup,
//! ordered ops with rollback on failure, undo journal, and profile export/import.
//! 1:1 port of `nfua_keybinder/apply.py`.

use crate::combo::{self, Mods};
use crate::readers::CollectResult;
use crate::{catalog, gate, journal, names, store, xkbapply};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn backup_slot() -> &'static Mutex<Option<PathBuf>> {
    static SLOT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

#[derive(Debug)]
pub enum ApplyError {
    Permission(String),
    Other(String),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Permission(s) | Self::Other(s) => write!(f, "{s}"),
        }
    }
}

pub fn snapshot(kind: &str) -> Result<Value, String> {
    let vals = store::xf_all()?;
    let mut xf = Map::new();
    for (p, v) in vals {
        let inside = store::GROUP_ROOTS
            .iter()
            .any(|r| p == *r || p.starts_with(&format!("{r}/")));
        if inside {
            xf.insert(
                p.clone(),
                json!({"type": store::prop_type(&p), "value": v}),
            );
        }
    }
    let query = env::var("DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|d| xkbapply::current_spec(&d).ok())
        .map(|s| s.as_json())
        .unwrap_or(Value::Null);
    Ok(json!({
        "format": 1,
        "app": "nfua-keybinder",
        "kind": kind,
        "made": store::now_iso(),
        "xfconf": Value::Object(xf),
        "xkb": {
            "query": query,
            "remaps": store::read_remaps(),
        },
    }))
}

pub fn ensure_backup() -> Result<String, String> {
    if let Ok(guard) = backup_slot().lock() {
        if let Some(ref p) = *guard {
            if p.is_file() {
                return Ok(p.to_string_lossy().into_owned());
            }
        }
    }
    let dir = store::subfolder("backups");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let p = dir.join(format!("{}.json", store::now_stamp()));
    let snap = snapshot("backup")?;
    let body = serde_json::to_string_pretty(&snap).map_err(|e| e.to_string())?;
    store::durable_write(&p, &body).map_err(|e| e.to_string())?;
    if let Ok(mut guard) = backup_slot().lock() {
        *guard = Some(p.clone());
    }
    Ok(p.to_string_lossy().into_owned())
}

pub fn check_cad_xfconf_change(path: &str, value: Option<&str>) -> Result<(), String> {
    if nfua_common_rs::session::cad_rebind_allowed() {
        return Ok(());
    }
    let (is_cmd, accel) = if let Some(rest) = path.strip_prefix("/commands/custom/") {
        (true, rest)
    } else if let Some(rest) = path.strip_prefix("/xfwm4/custom/") {
        (false, rest)
    } else {
        return Ok(());
    };
    if accel == "override" || accel.ends_with("/startup-notify") {
        return Ok(());
    }
    if !nfua_session_rs::hotkeys::Accel::parse(accel).is_ok_and(|a| a.is_security_chord()) {
        return Ok(());
    }
    match value {
        None => Err(crate::plan::cad_notice()),
        Some(v) if is_cmd && nfua_session_rs::hotkeys::is_security_command(v) => Ok(()),
        Some("") if !is_cmd => Ok(()),
        Some(_) => Err(crate::plan::cad_notice()),
    }
}

pub fn read_profile(path: &Path) -> Result<Value, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let d: Value =
        serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(obj) = d.as_object() else {
        return Err(format!("{} is not a Key Binder profile", path.display()));
    };
    if obj.get("format").and_then(Value::as_u64) != Some(1) {
        return Err(format!("{} is not a Key Binder profile", path.display()));
    }
    let Some(xf) = obj.get("xfconf").and_then(Value::as_object) else {
        return Err(format!("{} is not a Key Binder profile", path.display()));
    };
    for (p, v) in xf {
        let inside = store::GROUP_ROOTS
            .iter()
            .any(|r| p == *r || p.starts_with(&format!("{r}/")));
        if !inside {
            return Err(format!(
                "{}: {p} is outside the shortcut lists",
                path.display()
            ));
        }
        let Some(val) = v
            .as_object()
            .and_then(|o| o.get("value"))
            .and_then(Value::as_str)
        else {
            return Err(format!("{}: bad value for {p}", path.display()));
        };
        check_cad_xfconf_change(p, Some(val)).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    if let Some(rmap) = obj.get("xkb").and_then(|x| x.get("remaps")).and_then(Value::as_object) {
        for (k, v) in rmap {
            if !v.as_str().is_some_and(|s| store::valid_remap(k, s)) {
                return Err(format!("{}: invalid key remap {k:?}", path.display()));
            }
        }
    }
    Ok(d)
}

pub fn ops_for_profile(prof: &Value) -> Result<Vec<Value>, String> {
    let now = store::xf_all()?;
    let mine: BTreeSet<String> = now
        .keys()
        .filter(|p| {
            store::GROUP_ROOTS
                .iter()
                .any(|r| p.as_str() == *r || p.starts_with(&format!("{r}/")))
        })
        .cloned()
        .collect();
    let want = prof
        .get("xfconf")
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid profile".to_string())?;
    let mut ops = Vec::new();
    let mut to_remove: Vec<&String> = mine.iter().filter(|p| !want.contains_key(*p)).collect();
    to_remove.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then_with(|| a.cmp(b)));
    for p in to_remove {
        check_cad_xfconf_change(p, None)?;
        ops.push(json!({"kind": "xfconf", "path": p, "type": store::prop_type(p), "after": Value::Null}));
    }
    let mut to_set: Vec<(&String, &Value)> = want.iter().collect();
    to_set.sort_by(|a, b| a.0.matches('/').count().cmp(&b.0.matches('/').count()).then_with(|| a.0.cmp(b.0)));
    for (p, v) in to_set {
        let val = v.get("value").and_then(Value::as_str).unwrap_or("");
        check_cad_xfconf_change(p, Some(val))?;
        if now.get(p).map(String::as_str) != Some(val) {
            let typ = v
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_else(|| store::prop_type(p));
            ops.push(json!({"kind": "xfconf", "path": p, "type": typ, "after": val}));
        }
    }
    let mut rem: BTreeMap<String, String> = BTreeMap::new();
    if let Some(rmap) = prof
        .get("xkb")
        .and_then(|x| x.get("remaps"))
        .and_then(Value::as_object)
    {
        for (k, v) in rmap {
            if let Some(s) = v.as_str() {
                if !store::valid_remap(k, s) {
                    return Err(format!("invalid key remap in the profile: {k:?} -> {s:?}"));
                }
                rem.insert(k.clone(), s.to_string());
            }
        }
    }
    if rem != store::read_remaps() {
        ops.extend(remap_ops(&rem));
    }
    Ok(ops)
}

pub fn shell_command(aid: &str) -> (Option<String>, String) {
    let Some(a) = catalog::action_by_id(aid) else {
        return (None, "unknown action".into());
    };
    let (path, how) = names::command(&a.program);
    let Some(p) = path else {
        return (None, format!("{} is not installed", a.program));
    };
    let mut parts = vec![p];
    parts.extend(a.args.clone());
    (Some(catalog::shlex_join(&parts)), how)
}

fn group_values(
    result: &CollectResult,
    group: &str,
) -> (bool, BTreeMap<String, String>, BTreeMap<String, String>) {
    let over = result
        .values
        .get(&format!("/{group}/custom/override"))
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let mut cust = BTreeMap::new();
    let mut dflt = BTreeMap::new();
    for (p, v) in &result.values {
        let parts: Vec<&str> = p.split('/').collect();
        if parts.len() == 4 && parts[1] == group && parts[3] != "override" {
            if parts[2] == "custom" {
                cust.insert(parts[3].to_string(), v.clone());
            } else if parts[2] == "default" {
                dflt.insert(parts[3].to_string(), v.clone());
            }
        }
    }
    (over, cust, dflt)
}

fn same_combo(accel: &str, mods: &Mods, keysym: &str) -> bool {
    let Some((m, k)) = combo::parse_accel(accel) else {
        return false;
    };
    let norm = |s: &str| {
        if s.len() == 1 {
            s.to_ascii_lowercase()
        } else {
            s.to_string()
        }
    };
    &m == mods && norm(&k) == norm(keysym)
}

fn ensure_override(ops: &mut Vec<Value>, result: &CollectResult, group: &str) {
    let (over, cust, dflt) = group_values(result, group);
    if over {
        return;
    }
    for (accel, v) in dflt {
        if !cust.contains_key(&accel) {
            ops.push(json!({
                "kind": "xfconf",
                "path": format!("/{group}/custom/{accel}"),
                "type": "string",
                "after": v,
            }));
        }
    }
    ops.push(json!({
        "kind": "xfconf",
        "path": format!("/{group}/custom/override"),
        "type": "bool",
        "after": "true",
    }));
}

pub fn remap_ops(new_remaps: &BTreeMap<String, String>) -> Vec<Value> {
    let ap = store::autostart_path().to_string_lossy().into_owned();
    let after = if new_remaps.is_empty() {
        Value::Null
    } else {
        Value::String(store::autostart_text())
    };
    vec![
        json!({"kind": "remaps", "after": new_remaps}),
        json!({"kind": "file", "path": ap, "after": after}),
    ]
}

pub fn ops_for_plan(p: &Value, result: &CollectResult) -> Result<Vec<Value>, String> {
    let a = p.get("action").ok_or_else(|| "missing action".to_string())?;
    let accel_str = p
        .get("accel")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing accel".to_string())?;
    let (mods, keysym) = combo::parse_accel(accel_str)
        .ok_or_else(|| format!("cannot parse accel {accel_str}"))?;
    let act_type = a.get("type").and_then(Value::as_str).unwrap_or("");
    let own_remap = p.get("own_remap").and_then(Value::as_bool).unwrap_or(false);

    if act_type == "remap" || (act_type == "default" && own_remap) {
        let keys: Vec<String> = p
            .get("keys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|k| !k.starts_with("sym:"))
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        if keys.len() != 1 {
            return Err(format!(
                "a remap needs exactly one physical key (found {})",
                if keys.is_empty() {
                    "none".to_string()
                } else {
                    format!("{keys:?}")
                }
            ));
        }
        let mut rem = store::read_remaps();
        if act_type == "remap" {
            let target = a
                .get("keysym")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing remap target".to_string())?;
            rem.insert(keys[0].clone(), target.to_string());
        } else {
            rem.remove(&keys[0]);
        }
        return Ok(remap_ops(&rem));
    }

    let (_, c_cust, c_dflt) = group_values(result, "commands");
    let (_, w_cust, w_dflt) = group_values(result, "xfwm4");
    let c_same: Vec<String> = c_cust.keys().filter(|k| same_combo(k, &mods, &keysym)).cloned().collect();
    let c_dsame: Vec<String> = c_dflt.keys().filter(|k| same_combo(k, &mods, &keysym)).cloned().collect();
    let w_same: Vec<String> = w_cust.keys().filter(|k| same_combo(k, &mods, &keysym)).cloned().collect();
    let w_dsame: Vec<String> = w_dflt.keys().filter(|k| same_combo(k, &mods, &keysym)).cloned().collect();

    let mut ops = Vec::new();
    match act_type {
        "program" | "shell" | "none" => {
            let value = if act_type == "program" {
                a.get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else if act_type == "shell" {
                let sid = a.get("id").and_then(Value::as_str).unwrap_or("");
                let lbl = a.get("label").and_then(Value::as_str).unwrap_or(sid);
                let (cmd, how) = shell_command(sid);
                cmd.ok_or_else(|| format!("cannot bind {lbl}: {how}"))?
            } else {
                String::new()
            };
            ensure_override(&mut ops, result, "commands");
            let acc = c_same.first().map(String::as_str).unwrap_or(accel_str);
            for other in c_same.iter().skip(1) {
                ops.push(json!({"kind": "xfconf", "path": format!("/commands/custom/{other}"), "type": "string", "after": Value::Null}));
            }
            ops.push(json!({"kind": "xfconf", "path": format!("/commands/custom/{acc}"), "type": "string", "after": value}));
            for wacc in &w_same {
                ops.push(json!({"kind": "xfconf", "path": format!("/xfwm4/custom/{wacc}"), "type": "string", "after": Value::Null}));
            }
        }
        "wm" => {
            ensure_override(&mut ops, result, "xfwm4");
            let acc = w_same.first().map(String::as_str).unwrap_or(accel_str);
            for other in w_same.iter().skip(1) {
                ops.push(json!({"kind": "xfconf", "path": format!("/xfwm4/custom/{other}"), "type": "string", "after": Value::Null}));
            }
            let wm_act = a.get("action").and_then(Value::as_str).unwrap_or("");
            ops.push(json!({"kind": "xfconf", "path": format!("/xfwm4/custom/{acc}"), "type": "string", "after": wm_act}));
            for cacc in &c_same {
                ops.push(json!({"kind": "xfconf", "path": format!("/commands/custom/{cacc}"), "type": "string", "after": Value::Null}));
            }
        }
        "default" => {
            for (g, same, dsame, dflt) in [
                ("commands", &c_same, &c_dsame, &c_dflt),
                ("xfwm4", &w_same, &w_dsame, &w_dflt),
            ] {
                if !same.is_empty() || !dsame.is_empty() {
                    ensure_override(&mut ops, result, g);
                }
                let target = dsame.first().map(String::as_str);
                for acc in same {
                    if target == Some(acc.as_str()) {
                        continue;
                    }
                    ops.push(json!({"kind": "xfconf", "path": format!("/{g}/custom/{acc}"), "type": "string", "after": Value::Null}));
                }
                if let Some(t) = target {
                    if let Some(dv) = dflt.get(t) {
                        ops.push(json!({"kind": "xfconf", "path": format!("/{g}/custom/{t}"), "type": "string", "after": dv}));
                    }
                }
            }
        }
        _ => {}
    }

    if ops.is_empty() {
        return Err("nothing to change".into());
    }
    Ok(ops)
}

pub fn ops_restore_all(result: &CollectResult) -> Vec<Value> {
    let mut ops = Vec::new();
    for g in ["commands", "xfwm4"] {
        let root = format!("/{g}/custom");
        let prefix = format!("{root}/");
        let over = format!("{root}/override");
        let mut cur: Vec<&String> = result
            .values
            .keys()
            .filter(|p| p.starts_with(&prefix) && p.as_str() != over)
            .collect();
        cur.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then_with(|| a.cmp(b)));
        let droot = format!("/{g}/default");
        let dprefix = format!("{droot}/");
        let mut defs: Vec<(&String, &String)> = result
            .values
            .iter()
            .filter(|(p, _)| p.starts_with(&dprefix))
            .collect();
        defs.sort_by(|a, b| a.0.matches('/').count().cmp(&b.0.matches('/').count()).then_with(|| a.0.cmp(b.0)));
        let restored_paths: BTreeSet<String> = defs
            .iter()
            .map(|(p, _)| format!("{root}{}", &p[droot.len()..]))
            .collect();
        for p in cur {
            if restored_paths.contains(p)
                && check_cad_xfconf_change(p, None).is_err()
            {
                continue;
            }
            ops.push(json!({"kind": "xfconf", "path": p, "type": store::prop_type(p), "after": Value::Null}));
        }
        for (p, v) in defs {
            let dst = format!("{root}{}", &p[droot.len()..]);
            ops.push(json!({"kind": "xfconf", "path": dst, "type": store::prop_type(&dst), "after": v}));
        }
        ops.push(json!({"kind": "xfconf", "path": over, "type": "bool", "after": "true"}));
    }
    ops
}

fn needs_display(ops: &[Value]) -> bool {
    ops.iter()
        .any(|o| o.get("kind").and_then(Value::as_str) == Some("remaps"))
}

fn do_op(op: &Value) -> Result<Value, String> {
    let mut out = op.as_object().cloned().unwrap_or_default();
    let kind = out.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "xfconf" => {
            let path = out
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing xfconf path".to_string())?
                .to_string();
            let before = store::xf_get(&path);
            out.insert(
                "before".into(),
                before.map(Value::String).unwrap_or(Value::Null),
            );
            let after_val = out.get("after").and_then(Value::as_str);
            check_cad_xfconf_change(&path, after_val)?;
            match after_val {
                None => store::xf_remove(&path)?,
                Some(val) => {
                    let typ = out.get("type").and_then(Value::as_str);
                    store::xf_set(&path, val, typ)?;
                }
            }
        }
        "remaps" => {
            let before = store::read_remaps();
            out.insert("before".into(), json!(before));
            let mut after = BTreeMap::new();
            if let Some(obj) = out.get("after").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        after.insert(k.clone(), s.to_string());
                    }
                }
            }
            store::write_remaps(&after)?;
            // Clearing every remap is the recovery path (a text console, an X server that is
            // gone or wedged): the files are what the next sign-in loads, so they are cleared
            // even when the live keyboard map cannot be reloaded. The step says so instead of
            // rolling back and leaving the remaps (and their sign-in entry) in place.
            let x_optional = after.is_empty()
                && out.get(X_OPTIONAL).and_then(Value::as_bool).unwrap_or(false);
            if !after.is_empty()
                || env::var("DISPLAY")
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            {
                if let Err(err) = xkbapply::apply(None, Some(&after)) {
                    if x_optional {
                        out.insert(X_ERROR.into(), json!(err));
                    } else {
                        let _ = store::write_remaps(&before);
                        return Err(err);
                    }
                }
            }
        }
        "file" => {
            let path_str = out
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing file path".to_string())?
                .to_string();
            let p = Path::new(&path_str);
            let before = store::read_file(p);
            out.insert(
                "before".into(),
                before.map(Value::String).unwrap_or(Value::Null),
            );
            let after = out.get("after").and_then(Value::as_str);
            store::write_file(p, after)?;
        }
        _ => {}
    }
    Ok(Value::Object(out))
}

fn inverse_op(op: &Value) -> Value {
    let mut inv = op.as_object().cloned().unwrap_or_default();
    let b = inv.get("before").cloned().unwrap_or(Value::Null);
    let a = inv.get("after").cloned().unwrap_or(Value::Null);
    inv.insert("before".into(), a);
    inv.insert("after".into(), b);
    Value::Object(inv)
}

pub fn run(ops: &[Value], what: &str, safety: &str, make_backup: bool) -> Result<Value, ApplyError> {
    let (ok, why) = gate::writes_allowed(needs_display(ops));
    if !ok {
        return Err(ApplyError::Permission(why));
    }
    let bpath = if make_backup {
        Some(ensure_backup().map_err(ApplyError::Other)?)
    } else {
        None
    };
    let mut done: Vec<Value> = Vec::new();
    for op in ops {
        match do_op(op) {
            Ok(d) => done.push(d),
            Err(err) => {
                for prev in done.iter().rev() {
                    let _ = do_op(&inverse_op(prev));
                }
                return Err(ApplyError::Other(err));
            }
        }
    }
    let mut entry = Map::new();
    entry.insert("what".into(), json!(what));
    entry.insert("ops".into(), Value::Array(done));
    entry.insert(
        "backup".into(),
        bpath.map(Value::String).unwrap_or(Value::Null),
    );
    entry.insert("safety".into(), json!(safety));
    journal::add(entry).map_err(ApplyError::Other)
}

pub fn undo(entry_id: Option<u64>) -> Result<Value, ApplyError> {
    let es = journal::entries();
    let gone = journal::undone_ids(&es);
    let target = match entry_id {
        None => journal::effective(&es)
            .into_iter()
            .rfind(|x| x.get("partial_undo_of").is_none())
            .ok_or_else(|| ApplyError::Other("nothing to undo".into()))?,
        Some(id) => {
            let e = es
                .iter()
                .find(|x| x.get("id").and_then(Value::as_u64) == Some(id))
                .cloned()
                .ok_or_else(|| ApplyError::Other(format!("no change {id} to undo")))?;
            if e.get("undo_of").is_some() || e.get("partial_undo_of").is_some() {
                return Err(ApplyError::Other(format!("no change {id} to undo")));
            }
            if gone.contains(&id) {
                return Err(ApplyError::Other(format!("change {id} is already undone")));
            }
            e
        }
    };
    let ops: Vec<Value> = target
        .get("ops")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().rev().map(inverse_op).collect())
        .unwrap_or_default();
    let (ok, why) = gate::writes_allowed(needs_display(&ops));
    if !ok {
        return Err(ApplyError::Permission(why));
    }
    let backup_now = backup_slot()
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|p| Value::String(p.to_string_lossy().into_owned()))
        .unwrap_or(Value::Null);
    let mut done = Vec::new();
    let what = target.get("what").and_then(Value::as_str).unwrap_or("");
    let tid = target.get("id").and_then(Value::as_u64).unwrap_or(0);
    for op in &ops {
        match do_op(op) {
            Ok(d) => done.push(d),
            Err(err) => {
                if !done.is_empty() {
                    let mut pe = Map::new();
                    pe.insert("what".into(), json!(format!("partial undo: {what}")));
                    pe.insert("ops".into(), Value::Array(done));
                    pe.insert("partial_undo_of".into(), json!(tid));
                    pe.insert("error".into(), json!(err));
                    pe.insert("backup".into(), backup_now);
                    let _ = journal::add(pe);
                }
                return Err(ApplyError::Other(err));
            }
        }
    }
    let mut entry = Map::new();
    entry.insert("what".into(), json!(format!("undo: {what}")));
    entry.insert("ops".into(), Value::Array(done));
    entry.insert("undo_of".into(), json!(tid));
    entry.insert("backup".into(), backup_now);
    journal::add(entry).map_err(ApplyError::Other)
}

/// Op flag: clearing the remaps may skip the live reload when X cannot be reached.
pub const X_OPTIONAL: &str = "x_optional";
/// Set on a done remaps op when the live reload failed: why.
pub const X_ERROR: &str = "x_error";

pub fn reset_remaps() -> Result<Value, ApplyError> {
    let empty = BTreeMap::new();
    let mut ops = remap_ops(&empty);
    if let Some(o) = ops.get_mut(0).and_then(Value::as_object_mut) {
        o.insert(X_OPTIONAL.into(), json!(true));
    }
    run(&ops, "reset the key remaps", "red", true)
}

/// Why the live keyboard map was not reloaded by a done journal entry, if it was not.
pub fn x_reload_error(entry: &Value) -> Option<String> {
    entry
        .get("ops")?
        .as_array()?
        .iter()
        .find_map(|o| o.get(X_ERROR).and_then(Value::as_str).map(String::from))
}
