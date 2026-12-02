//! On-demand conflict checker against `nfua-keybinder` and internal snippet/macro rules.
//!
//! 1:1 parity with `nfua_macros/conflicts.py`. Never called on keypress.

use crate::model::{self, MacroRule, Rule, Scope, SnippetRule};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeybinderBinding {
    #[serde(default)]
    pub combo: String,
    #[serde(default)]
    pub accel: String,
    #[serde(default)]
    pub mods: Vec<String>,
    #[serde(default)]
    pub keysym: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub source_label: String,
    #[serde(default)]
    pub state: String,
}

impl KeybinderBinding {
    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let state = obj
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("active")
            .to_string();
        if state == "inactive" {
            return None;
        }
        let mods = obj
            .get("mods")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let src = obj.get("source").and_then(Value::as_object);
        let source_id = src
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let source_label = src
            .and_then(|s| s.get("label"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Some(Self {
            combo: obj
                .get("combo")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            accel: obj
                .get("accel")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            mods,
            keysym: obj
                .get("keysym")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            label: obj
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            source_id,
            source_label,
            state,
        })
    }

    fn identity(&self) -> Option<(BTreeSet<String>, String)> {
        let mods: BTreeSet<String> = self.mods.iter().map(|m| m.to_ascii_lowercase()).collect();
        if !self.keysym.is_empty() {
            if let Ok((_, norm_ks)) = model::parse_combo(&self.keysym, false) {
                return Some((mods, norm_ks.to_ascii_lowercase()));
            }
            return Some((mods, self.keysym.to_ascii_lowercase()));
        }
        for cand in [&self.accel, &self.combo] {
            if !cand.is_empty() {
                if let Ok(id) = model::combo_identity(cand) {
                    return Some(id);
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConflictEntry {
    pub kind: String,
    pub severity: String,
    pub rule_id: String,
    pub rule_name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_combo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct ConflictReport {
    pub conflicts: Vec<ConflictEntry>,
    pub by_rule: BTreeMap<String, Vec<ConflictEntry>>,
    pub count: usize,
    pub keybinder_available: bool,
    pub keybinder_error: Option<String>,
}

impl ConflictReport {
    pub fn to_json(&self) -> Value {
        json!({
            "conflicts": self.conflicts,
            "by_rule": self.by_rule,
            "count": self.count,
            "keybinder_available": self.keybinder_available,
            "keybinder_error": self.keybinder_error,
        })
    }
}

fn find_keybinder_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join("nfua-keybinder");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Fetch active bindings from `nfua-keybinder --list --json` with bounded timeout.
pub fn load_keybinder_bindings(timeout: Duration) -> (Vec<KeybinderBinding>, Option<String>) {
    let Some(exe) = find_keybinder_exe() else {
        return (Vec::new(), Some("nfua-keybinder command not found".into()));
    };
    let mut child = match Command::new(&exe)
        .args(["--list", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("failed to query nfua-keybinder: {e}")),
            );
        }
    };

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (
                        Vec::new(),
                        Some("failed to query nfua-keybinder: timed out".into()),
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return (
                    Vec::new(),
                    Some(format!("failed to query nfua-keybinder: {e}")),
                );
            }
        }
    }

    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("failed to query nfua-keybinder: {e}")),
            );
        }
    };
    if !output.status.success() {
        let code = output.status.code().unwrap_or(1);
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        let msg = if !err.trim().is_empty() {
            err.trim().to_string()
        } else {
            out.trim().to_string()
        };
        let suffix = if msg.is_empty() {
            String::new()
        } else {
            format!(": {msg}")
        };
        return (
            Vec::new(),
            Some(format!("nfua-keybinder exited {code}{suffix}")),
        );
    }

    let data: Value = match serde_json::from_slice(&output.stdout) {
        Ok(v) => v,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("invalid JSON from nfua-keybinder: {e}")),
            );
        }
    };
    let active = data
        .get("bindings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(KeybinderBinding::from_json)
                .collect()
        })
        .unwrap_or_default();
    (active, None)
}

fn scopes_clearly_disjoint(a: &Scope, b: &Scope) -> bool {
    if a.mode == "include" && b.mode == "include" {
        let pa: HashSet<String> = a
            .wm_class
            .iter()
            .chain(a.title.iter())
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let pb: HashSet<String> = b
            .wm_class
            .iter()
            .chain(b.title.iter())
            .map(|s| s.to_ascii_lowercase())
            .collect();
        if !pa.is_empty() && !pb.is_empty() && pa.is_disjoint(&pb) {
            return true;
        }
    }
    false
}

/// Check `rules` for keybinder collisions, duplicate hotkeys, duplicate triggers,
/// and immediate-prefix overlaps.
pub fn check_conflicts(
    rules: &[Rule],
    keybinder_bindings: Option<&[KeybinderBinding]>,
) -> ConflictReport {
    let owned_kb;
    let (kb_list, kb_error) = match keybinder_bindings {
        Some(slice) => (slice, None),
        None => {
            let (b, err) = load_keybinder_bindings(Duration::from_secs(5));
            owned_kb = b;
            (owned_kb.as_slice(), err)
        }
    };
    let kb_available = kb_error.is_none();

    let mut kb_index: BTreeMap<(BTreeSet<String>, String), Vec<&KeybinderBinding>> = BTreeMap::new();
    for b in kb_list {
        if let Some(ident) = b.identity() {
            kb_index.entry(ident).or_default().push(b);
        }
    }

    let mut conflicts: Vec<ConflictEntry> = Vec::new();
    let mut by_rule: BTreeMap<String, Vec<ConflictEntry>> = BTreeMap::new();

    let mut add = |entry: ConflictEntry| {
        by_rule
            .entry(entry.rule_id.clone())
            .or_default()
            .push(entry.clone());
        conflicts.push(entry);
    };

    // 1. Macro conflicts vs nfua-keybinder and internal duplicate macro hotkeys
    let macros: Vec<&MacroRule> = rules
        .iter()
        .filter_map(|r| match r {
            Rule::Macro(m) => Some(m),
            _ => None,
        })
        .collect();
    let mut macro_groups: BTreeMap<(BTreeSet<String>, String), Vec<&MacroRule>> = BTreeMap::new();

    for &m in &macros {
        let Ok(ident) = model::combo_identity(&m.hotkey) else {
            continue;
        };
        macro_groups.entry(ident.clone()).or_default().push(m);

        if let Some(hits) = kb_index.get(&ident) {
            for kb in hits {
                let other_combo = if !kb.combo.is_empty() {
                    kb.combo.clone()
                } else if !kb.accel.is_empty() {
                    kb.accel.clone()
                } else {
                    m.hotkey.clone()
                };
                let other_label = if !kb.label.is_empty() {
                    kb.label.clone()
                } else {
                    "System shortcut".to_string()
                };
                let other_source = if !kb.source_label.is_empty() {
                    kb.source_label.clone()
                } else if !kb.source_id.is_empty() {
                    kb.source_id.clone()
                } else {
                    "nfua-keybinder".to_string()
                };
                let lbl_for_msg = if !kb.label.is_empty() {
                    kb.label.clone()
                } else {
                    other_combo.clone()
                };
                let src_for_msg = if !kb.source_label.is_empty() {
                    kb.source_label.as_str()
                } else {
                    "system"
                };
                add(ConflictEntry {
                    kind: "keybinder".into(),
                    severity: if m.enabled { "error" } else { "warning" }.into(),
                    rule_id: m.id.clone(),
                    rule_name: m.name.clone(),
                    hotkey: Some(m.hotkey.clone()),
                    trigger: None,
                    other_combo: Some(other_combo),
                    other_label: Some(other_label),
                    other_source: Some(other_source),
                    other_id: None,
                    other_name: None,
                    other_ids: None,
                    other_names: None,
                    message: format!(
                        "Conflicts with Key Binder shortcut '{lbl_for_msg}' ({src_for_msg})"
                    ),
                });
            }
        }
    }

    for group in macro_groups.values() {
        if group.len() < 2 {
            continue;
        }
        for (idx, &m) in group.iter().enumerate() {
            let others: Vec<&MacroRule> = group
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != idx)
                .map(|(_, &o)| o)
                .collect();
            let both_enabled = m.enabled && others.iter().any(|o| o.enabled);
            let disjoint = others
                .iter()
                .all(|o| scopes_clearly_disjoint(&m.scope, &o.scope));
            let sev = if both_enabled && !disjoint {
                "error"
            } else {
                "warning"
            };
            let other_ids: Vec<String> = others.iter().map(|o| o.id.clone()).collect();
            let other_names: Vec<String> = others.iter().map(|o| o.name.clone()).collect();
            let joined = other_names.join(", ");
            add(ConflictEntry {
                kind: "duplicate_hotkey".into(),
                severity: sev.into(),
                rule_id: m.id.clone(),
                rule_name: m.name.clone(),
                hotkey: Some(m.hotkey.clone()),
                trigger: None,
                other_combo: None,
                other_label: None,
                other_source: None,
                other_id: None,
                other_name: None,
                other_ids: Some(other_ids),
                other_names: Some(other_names),
                message: format!("Duplicate macro hotkey {} shared with {joined}", m.hotkey),
            });
        }
    }

    // 2. Snippet conflicts: exact duplicates and immediate-prefix overlaps
    let snippets: Vec<&SnippetRule> = rules
        .iter()
        .filter_map(|r| match r {
            Rule::Snippet(s) => Some(s),
            _ => None,
        })
        .collect();

    for i in 0..snippets.len() {
        let a = snippets[i];
        let ta = &a.trigger;
        for b in snippets.iter().skip(i + 1) {
            let tb = &b.trigger;
            let case_fold = !a.case_sensitive || !b.case_sensitive;
            let ca = if case_fold {
                ta.to_lowercase()
            } else {
                ta.clone()
            };
            let cb = if case_fold {
                tb.to_lowercase()
            } else {
                tb.clone()
            };
            let both_enabled = a.enabled && b.enabled;
            let disjoint = scopes_clearly_disjoint(&a.scope, &b.scope);
            let sev = if both_enabled && !disjoint {
                "error"
            } else {
                "warning"
            };

            if ca == cb {
                add(ConflictEntry {
                    kind: "duplicate_trigger".into(),
                    severity: sev.into(),
                    rule_id: a.id.clone(),
                    rule_name: a.name.clone(),
                    hotkey: None,
                    trigger: Some(ta.clone()),
                    other_combo: None,
                    other_label: None,
                    other_source: None,
                    other_id: Some(b.id.clone()),
                    other_name: Some(b.name.clone()),
                    other_ids: None,
                    other_names: None,
                    message: format!(
                        "Duplicate trigger '{}' conflicts with snippet '{}'",
                        ta, b.name
                    ),
                });
                add(ConflictEntry {
                    kind: "duplicate_trigger".into(),
                    severity: sev.into(),
                    rule_id: b.id.clone(),
                    rule_name: b.name.clone(),
                    hotkey: None,
                    trigger: Some(tb.clone()),
                    other_combo: None,
                    other_label: None,
                    other_source: None,
                    other_id: Some(a.id.clone()),
                    other_name: Some(a.name.clone()),
                    other_ids: None,
                    other_names: None,
                    message: format!(
                        "Duplicate trigger '{}' conflicts with snippet '{}'",
                        tb, a.name
                    ),
                });
            } else if a.boundary == "immediate" && cb.starts_with(&ca) {
                add(ConflictEntry {
                    kind: "prefix_overlap".into(),
                    severity: sev.into(),
                    rule_id: b.id.clone(),
                    rule_name: b.name.clone(),
                    hotkey: None,
                    trigger: Some(tb.clone()),
                    other_combo: None,
                    other_label: None,
                    other_source: None,
                    other_id: Some(a.id.clone()),
                    other_name: Some(a.name.clone()),
                    other_ids: None,
                    other_names: None,
                    message: format!(
                        "Immediate snippet '{}' ('{}') fires before '{}' can complete",
                        a.name, ta, tb
                    ),
                });
            } else if b.boundary == "immediate" && ca.starts_with(&cb) {
                add(ConflictEntry {
                    kind: "prefix_overlap".into(),
                    severity: sev.into(),
                    rule_id: a.id.clone(),
                    rule_name: a.name.clone(),
                    hotkey: None,
                    trigger: Some(ta.clone()),
                    other_combo: None,
                    other_label: None,
                    other_source: None,
                    other_id: Some(b.id.clone()),
                    other_name: Some(b.name.clone()),
                    other_ids: None,
                    other_names: None,
                    message: format!(
                        "Immediate snippet '{}' ('{}') fires before '{}' can complete",
                        b.name, tb, ta
                    ),
                });
            }
        }
    }

    let count = conflicts.len();
    ConflictReport {
        conflicts,
        by_rule,
        count,
        keybinder_available: kb_available,
        keybinder_error: kb_error,
    }
}
