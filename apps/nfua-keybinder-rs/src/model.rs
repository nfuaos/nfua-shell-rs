//! Binding model and JSON serialization matching `nfua_keybinder/model.py`.

use crate::combo::{self, Mods};
use serde_json::{json, Map, Value};

pub const NAME: &str = "Key Binder";
pub const APP: &str = "nfua-keybinder";
pub const VERSION: &str = "0.4.0";

pub const KINDS: [&str; 5] = ["program", "shell", "window", "remap", "disabled"];
pub const SHOWN: [&str; 3] = ["active", "missing", "planned"];

pub fn kind_text(kind: &str) -> &'static str {
    match kind {
        "program" => "Program",
        "shell" => "Shell action",
        "window" => "Window action",
        "remap" => "Key remap",
        "disabled" => "Disabled",
        _ => "Program",
    }
}

pub fn is_shown(state: &str) -> bool {
    SHOWN.contains(&state)
}

#[derive(Debug, Clone)]
pub struct SourceRef {
    pub id: String,
    pub label: String,
}

impl SourceRef {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
        }
    }

    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub id: String,
    pub mods: Mods,
    pub keysym: Option<String>,
    pub trigger: Option<String>,
    pub kind: String,
    pub label: String,
    pub source: SourceRef,
    pub where_from: String,
    pub action: Value,
    pub state: String,
    pub default: Option<Value>,
    pub changed: bool,
    pub editable: bool,
    pub note: String,
    pub display: Option<String>,
    pub chord: Option<Mods>,
    pub place_syms: Option<Vec<String>>,
    pub accel: Option<String>,
    pub keys: Vec<String>,
    pub expected_by: Vec<String>,
}

impl Binding {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        mods: Mods,
        keysym: Option<String>,
        kind: &str,
        label: impl Into<String>,
        source: SourceRef,
        where_from: impl Into<String>,
        action: Value,
    ) -> Self {
        let k = if KINDS.contains(&kind) {
            kind.to_string()
        } else {
            "program".to_string()
        };
        let accel = keysym.as_deref().map(|ks| combo::to_accel(&mods, Some(ks)));
        Self {
            id: id.into(),
            mods,
            keysym,
            trigger: None,
            kind: k,
            label: label.into(),
            source,
            where_from: where_from.into(),
            action,
            state: "active".to_string(),
            default: None,
            changed: false,
            editable: false,
            note: String::new(),
            display: None,
            chord: None,
            place_syms: None,
            accel,
            keys: Vec::new(),
            expected_by: Vec::new(),
        }
    }

    pub fn combo_text(&self) -> String {
        if let Some(ref d) = self.display {
            return d.clone();
        }
        if let Some(ref ch) = self.chord {
            return combo::text(ch, None, self.trigger.as_deref());
        }
        combo::text(&self.mods, self.keysym.as_deref(), self.trigger.as_deref())
    }

    pub fn layer(&self) -> String {
        combo::layer_name(&self.mods)
    }

    pub fn as_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), json!(self.id));
        m.insert("combo".into(), json!(self.combo_text()));
        m.insert("accel".into(), json!(self.accel));
        m.insert("mods".into(), json!(self.mods.to_vec()));
        m.insert("keysym".into(), json!(self.keysym));
        m.insert("trigger".into(), json!(self.trigger));
        m.insert("layer".into(), json!(self.layer()));
        m.insert("keys".into(), json!(self.keys));
        m.insert("kind".into(), json!(self.kind));
        m.insert("label".into(), json!(self.label));
        m.insert("action".into(), self.action.clone());
        m.insert("source".into(), self.source.as_json());
        m.insert("where".into(), json!(self.where_from));
        m.insert("state".into(), json!(self.state));
        m.insert("changed".into(), json!(self.changed));
        m.insert(
            "default".into(),
            self.default.clone().unwrap_or(Value::Null),
        );
        m.insert("editable".into(), json!(self.editable));
        if !self.note.is_empty() {
            m.insert("note".into(), json!(self.note));
        }
        if !self.expected_by.is_empty() {
            m.insert("expected_by".into(), json!(self.expected_by));
        }
        Value::Object(m)
    }

    /// Search: `'alt+s'`, `'terminal'`, a source name, etc.
    pub fn matches(&self, query: &str) -> bool {
        let t = query.trim().to_lowercase();
        if t.is_empty() {
            return false;
        }
        let act_val = self
            .action
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let combo_s = self.combo_text();
        let hay = format!(
            "{} {} {} {} {} {}",
            combo_s,
            self.label,
            self.accel.as_deref().unwrap_or(""),
            act_val,
            self.source.label,
            self.kind
        )
        .to_lowercase();
        if hay.contains(&t) {
            return true;
        }
        let compact = t.replace(' ', "");
        compact == combo_s.to_lowercase().replace(' ', "")
    }
}

#[derive(Debug, Clone)]
pub struct Conflict {
    pub key: String,
    pub layer: String,
    pub combo: String,
    pub bindings: Vec<String>,
    pub labels: Vec<String>,
    pub planned: bool,
}

impl Conflict {
    pub fn as_json(&self) -> Value {
        json!({
            "key": self.key,
            "layer": self.layer,
            "combo": self.combo,
            "bindings": self.bindings,
            "labels": self.labels,
            "planned": self.planned,
        })
    }
}
