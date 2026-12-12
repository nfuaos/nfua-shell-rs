//! Dry-run planner: `COMBO=ACTION` -> what would be written, what it replaces, conflicts,
//! game warnings, and safety class (`normal` vs `red` with 15 s keep-or-revert).
//! 1:1 port of `nfua_keybinder/plan.py`.

use crate::combo::{self, Mods};
use crate::model::{is_shown, Binding};
use crate::readers::{physical_name, CollectResult};
use crate::{apply, catalog, gate, store};
use nfua_common_rs::session;
use nfua_session_rs::hotkeys::Accel;
use serde_json::{json, Value};
use std::collections::HashSet;

pub const GAME_KEYSYMS: &[&str] = &[
    "space", "Tab", "Escape", "Return", "Shift_L", "Shift_R", "Control_L", "Control_R", "Alt_L",
    "Caps_Lock", "Up", "Down", "Left", "Right",
];

pub const CRITICAL_KEYSYMS: &[&str] = &[
    "Super_L", "Super_R", "Control_L", "Control_R", "Shift_L", "Shift_R", "Alt_L", "Alt_R",
    "Return", "Escape", "BackSpace",
];

pub fn remap_targets() -> Vec<String> {
    let mut out: Vec<String> = [
        "Delete", "BackSpace", "Escape", "Return", "Tab", "Insert", "Home", "End", "Prior",
        "Next", "Menu", "Caps_Lock", "Num_Lock", "Scroll_Lock", "Print", "Pause", "Super_L",
        "Control_L", "Shift_L", "Alt_L", "ISO_Level3_Shift", "Multi_key",
        "XF86AudioMute", "XF86AudioLowerVolume", "XF86AudioRaiseVolume", "XF86AudioPlay",
        "XF86AudioPrev", "XF86AudioNext",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    for i in 1..=24 {
        out.push(format!("F{i}"));
    }
    out
}

fn critical_combo_reason(mods: &Mods, keysym: &str) -> Option<&'static str> {
    let mv = mods.to_vec();
    match (mv.as_slice(), keysym) {
        (["ctrl", "alt"], "Delete" | "KP_Delete") => Some("the Ctrl+Alt+Del screen"),
        (["alt"], "Tab") | (["shift", "alt"], "Tab") => Some("switching windows"),
        ([], "XF86PowerOff") => Some("the power button"),
        (["super"], "l") => Some("locking the screen"),
        _ => None,
    }
}

/// Why Ctrl+Alt+Del cannot be changed.
pub fn cad_notice() -> String {
    format!(
        "Ctrl+Alt+Delete is reserved by the system for the security screen and cannot be rebound \
         (root override: {})",
        session::ALLOW_REBIND_CAD
    )
}

/// Ctrl+Alt+Del may only get the security screen or its default back.
fn takes_security_keys(accel: &str, action: &Value) -> bool {
    Accel::parse(accel).is_ok_and(|a| a.is_security_chord())
        && action["type"] != "default"
        && action["id"] != "security-screen"
}

fn is_f_key(s: &str) -> bool {
    if let Some(rest) = s.strip_prefix('F').or_else(|| s.strip_prefix('f')) {
        return (1..=2).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_digit());
    }
    false
}

/// Parse `'Ctrl+Alt+K'` / `'<Primary>k'` / `'super+shift+s'` -> `(Mods, keysym)`.
pub fn parse_combo(text: &str) -> Result<(Mods, String), String> {
    let t = text.trim();
    if t.starts_with('<') {
        return combo::parse_accel(t)
            .ok_or_else(|| format!("cannot read the combination {t:?}"));
    }
    // Split on '+' that is followed by at least one character
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = t.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '+' && i + 1 < chars.len() {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    if parts.is_empty() {
        return Err("empty combination".into());
    }
    let key = parts.pop().unwrap();
    let m = combo::layer_from_text(&parts.join("+"))?;
    let mut keysym = combo::keysym_from_human(&key)
        .map(String::from)
        .unwrap_or(key);
    if keysym.len() == 1 {
        keysym = keysym.to_ascii_lowercase();
    } else if is_f_key(&keysym) {
        keysym = keysym.to_ascii_uppercase();
    }
    Ok((m, keysym))
}

pub fn parse_action(text: &str) -> Result<Value, String> {
    let t = text.trim();
    if matches!(t, "none" | "nothing" | "disable") {
        return Ok(json!({"type": "none"}));
    }
    if t == "default" {
        return Ok(json!({"type": "default"}));
    }
    let Some((kind, val_raw)) = t.split_once(':') else {
        return Err("action must be program:CMD, shell:ID, wm:ACTION, key:KEYSYM, none or default".into());
    };
    let val = val_raw.trim();
    if val.is_empty() {
        return Err("empty action value".into());
    }
    match kind {
        "program" => Ok(json!({"type": "program", "command": val})),
        "shell" => {
            let a = catalog::action_by_id(val)
                .ok_or_else(|| format!("unknown shell action {val:?}"))?;
            Ok(json!({"type": "shell", "id": val, "label": a.label}))
        }
        "wm" => Ok(json!({"type": "wm", "action": val, "label": catalog::wm_label(val)})),
        "key" => Ok(json!({"type": "remap", "keysym": val})),
        _ => Err(format!("unknown action kind {kind:?}")),
    }
}

pub fn action_text(a: &Value) -> String {
    match a.get("type").and_then(Value::as_str).unwrap_or("") {
        "program" => format!(
            "run {}",
            a.get("command").and_then(Value::as_str).unwrap_or("")
        ),
        "shell" | "wm" => a
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "remap" => format!(
            "gives {}",
            combo::key_text(a.get("keysym").and_then(Value::as_str))
        ),
        "none" => "nothing (disabled)".into(),
        _ => "the default".into(),
    }
}

fn same_action(b: &Binding, action: &Value) -> bool {
    let t = action.get("type").and_then(Value::as_str).unwrap_or("");
    match t {
        "shell" => b.action.get("shell") == action.get("id"),
        "program" => {
            b.action.get("type").and_then(Value::as_str) == Some("command")
                && b.action.get("value") == action.get("command")
        }
        "wm" => {
            b.action.get("type").and_then(Value::as_str) == Some("wm")
                && b.action.get("value") == action.get("action")
        }
        "none" => b.kind == "disabled",
        _ => false,
    }
}

pub fn make(spec: &str, result: &CollectResult) -> Result<Value, String> {
    let Some((left, right)) = spec.split_once('=') else {
        return Err("a plan is \"COMBO=ACTION\"".into());
    };
    let (mods, keysym) = parse_combo(left)?;
    let action = parse_action(right)?;
    let accel = combo::to_accel(&mods, Some(&keysym));
    if takes_security_keys(&accel, &action) && !session::cad_rebind_allowed() {
        return Err(cad_notice());
    }
    let keys: Vec<String> = result
        .keymap
        .as_ref()
        .map(|km| km.find(&keysym))
        .unwrap_or_default();
    let key_set: HashSet<&str> = keys.iter().map(String::as_str).collect();

    let on_combo: Vec<&Binding> = result
        .bindings
        .iter()
        .filter(|b| {
            b.mods == mods
                && is_shown(&b.state)
                && b.keysym.is_some()
                && (b.keysym.as_deref() == Some(keysym.as_str())
                    || (!keys.is_empty() && b.keys.iter().any(|k| key_set.contains(k.as_str()))))
                && b.source.id != "xkb"
        })
        .collect();

    let mut writes: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut own_remap = false;
    let act_type = action.get("type").and_then(Value::as_str).unwrap_or("");

    match act_type {
        "remap" => {
            if !mods.is_empty() {
                return Err("a key remap takes one key without modifiers".into());
            }
            let sym = action.get("keysym").and_then(Value::as_str).unwrap_or("");
            if !store::valid_remap("KEY", sym) {
                return Err(format!("refused remap target {sym:?}"));
            }
            let opts = result.spec.option_list().join(",");
            writes.push(json!({
                "where": format!("own XKB symbols file + setxkbmap (keeping the options {opts})"),
                "key": keys,
                "to": action.get("keysym"),
            }));
        }
        "wm" => {
            writes.push(json!({
                "where": format!("{} /xfwm4/custom/{accel}", store::origin()),
                "value": action.get("action"),
            }));
        }
        "program" | "shell" | "none" => {
            let value = if act_type == "program" {
                action
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else if act_type == "shell" {
                let sid = action.get("id").and_then(Value::as_str).unwrap_or("");
                let a = catalog::action_by_id(sid);
                let (cmd, how) = apply::shell_command(sid);
                match cmd {
                    None => {
                        notes.push(format!("cannot be applied now: {how}"));
                        format!("<{}: not installed>", a.map(|x| x.program.as_str()).unwrap_or(sid))
                    }
                    Some(c) => {
                        if how.contains("older name") {
                            if let Some(a) = a {
                                notes.push(format!(
                                    "{} still runs under its older name until its rename: the command found now is written",
                                    a.program
                                ));
                            }
                        }
                        c
                    }
                }
            } else {
                String::new()
            };
            writes.push(json!({
                "where": format!("{} /commands/custom/{accel}", store::origin()),
                "value": value,
            }));
        }
        _ => {
            let has_own = mods.is_empty()
                && result
                    .bindings
                    .iter()
                    .any(|b| b.source.id == "remaps" && b.keys.iter().any(|k| key_set.contains(k.as_str())));
            if has_own {
                own_remap = true;
                writes.push(json!({
                    "where": format!("own remap table: the remap of {} goes", keys.join(",")),
                }));
            } else {
                writes.push(json!({
                    "where": format!("{}: the own entry for {accel} goes, the default comes back", store::origin()),
                }));
            }
        }
    }

    for b in &on_combo {
        if b.source.id.starts_with("watcher:") {
            if b.state == "planned" {
                notes.push(format!(
                    "{} is reserved by {} ({}), which is not installed yet: once it is, both act",
                    b.combo_text(),
                    b.source.label,
                    b.label
                ));
            } else {
                notes.push(format!(
                    "{} is also taken by {} ({}): that one is changed only in its own settings",
                    b.combo_text(),
                    b.source.label,
                    b.label
                ));
            }
        }
    }

    let mut critical = critical_combo_reason(&mods, &keysym);
    if act_type == "remap" || CRITICAL_KEYSYMS.contains(&keysym.as_str()) {
        critical = critical.or(Some("a key of the keyboard itself"));
    }

    let game: Option<String> = if mods.is_empty()
        && act_type != "default"
        && (GAME_KEYSYMS.contains(&keysym.as_str())
            || (keysym.len() == 1 && keysym.chars().all(|c| c.is_ascii_alphanumeric()))
            || is_f_key(&keysym))
    {
        Some(format!(
            "games use {} alone: a binding without a modifier takes it from every game",
            combo::key_text(Some(&keysym))
        ))
    } else {
        None
    };

    let conflict: Vec<Value> = on_combo
        .iter()
        .filter(|b| !same_action(b, &action))
        .map(|b| {
            json!({
                "label": b.label,
                "source": b.source.label,
                "own_settings": b.source.id.starts_with("watcher:"),
                "planned": b.state == "planned",
                "same": false,
            })
        })
        .collect();

    let replaces: Vec<Value> = on_combo
        .iter()
        .map(|b| {
            json!({
                "label": b.label,
                "source": b.source.label,
                "where": b.where_from,
            })
        })
        .collect();

    let (ok, why) = gate::writes_allowed(act_type == "remap" || own_remap);
    let safety = match critical {
        Some(c) => json!({"level": "red", "why": format!("touches {c}"), "keep_or_revert_s": 15}),
        None => json!({"level": "normal"}),
    };

    Ok(json!({
        "combo": combo::text(&mods, Some(&keysym), None),
        "accel": accel,
        "keys": keys,
        "action": action,
        "replaces": replaces,
        "writes": writes,
        "notes": notes,
        "conflict": conflict,
        "own_remap": own_remap,
        "game_warning": game,
        "safety": safety,
        "would_write_here": ok,
        "why_not": why,
        "changed": false,
    }))
}

pub fn restore_remap(key: &str, result: &CollectResult) -> Result<Value, String> {
    if !store::read_remaps().contains_key(key) {
        return Err(format!("no own remap on {key}"));
    }
    let sym = result
        .keymap
        .as_ref()
        .and_then(|km| km.sym(key, 0, 0).map(String::from))
        .unwrap_or_else(|| key.to_string());
    let mut p = make(&format!("{sym}=default"), result)?;
    let replaces: Vec<Value> = result
        .bindings
        .iter()
        .filter(|b| b.source.id == "remaps" && b.keys.iter().any(|k| k == key))
        .map(|b| json!({"label": b.label, "source": b.source.label, "where": b.where_from}))
        .collect();
    let (ok, why) = gate::writes_allowed(true);
    if let Some(obj) = p.as_object_mut() {
        obj.insert("keys".into(), json!([key]));
        obj.insert("own_remap".into(), json!(true));
        obj.insert(
            "writes".into(),
            json!([{"where": format!("own remap table: the remap of {key} goes")}]),
        );
        obj.insert("replaces".into(), Value::Array(replaces));
        obj.insert("conflict".into(), json!([]));
        obj.insert("combo".into(), json!(physical_name(result.keymap.as_ref(), key)));
        obj.insert("would_write_here".into(), json!(ok));
        obj.insert("why_not".into(), json!(why));
    }
    Ok(p)
}

pub fn restore_all(result: &CollectResult) -> Value {
    let mut back = Vec::new();
    let mut removed = Vec::new();
    let mut returns = Vec::new();
    for b in &result.bindings {
        if !b.source.id.starts_with("xfconf-") {
            continue;
        }
        if b.state == "active" && b.changed {
            if let Some(ref d) = b.default {
                back.push(json!({
                    "combo": b.combo_text(),
                    "now": b.label,
                    "default": d.get("label").and_then(Value::as_str).unwrap_or(""),
                    "where": b.where_from,
                }));
            } else {
                removed.push(json!({
                    "combo": b.combo_text(),
                    "now": b.label,
                    "where": b.where_from,
                }));
            }
        } else if b.state == "inactive" && b.id.contains(":default:") {
            returns.push(json!({
                "combo": b.combo_text(),
                "default": b.label,
                "where": b.where_from,
            }));
        }
    }
    let (ok, why) = gate::writes_allowed(false);
    json!({
        "back_to_default": back,
        "removed": removed,
        "defaults_back": returns,
        "counts": {
            "back_to_default": back.len(),
            "removed": removed.len(),
            "defaults_back": returns.len(),
        },
        "safety": {
            "level": "red",
            "why": "changes many keys at once, Ctrl+Alt+Del and Alt+Tab among them",
            "keep_or_revert_s": 15,
        },
        "would_write_here": ok,
        "why_not": why,
        "changed": false,
    })
}
