//! Data model, validation, and normalization for NFUA Macros & Snippets (Schema v1).
//!
//! 1:1 parity with `nfua_macros/model.py`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const NAME: &str = "NFUA Macros & Snippets";
pub const APP: &str = "nfua-macros";
pub const CONFIG_APP: &str = "macros";
pub const VERSION: &str = "0.1.0";

pub const SCHEMA_VERSION: u32 = 1;
pub const DELAY_MIN_MS: u32 = 10;
pub const DELAY_MAX_MS: u32 = 10_000;
pub const MAX_MACRO_STEPS: usize = 32;
pub const MAX_KEY_STEPS: usize = 16;
pub const RUN_TIMEOUT_MIN_S: f64 = 0.5;
pub const RUN_TIMEOUT_MAX_S: f64 = 30.0;
pub const MAX_TRIGGER_LEN: usize = 64;

pub const TEMPLATE_VARS: &[&str] = &["date", "time", "datetime", "iso_date", "weekday", "clipboard"];

pub const MODS: &[&str] = &["ctrl", "shift", "alt", "super"];

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Validation error raised when a rule, hotkey, step, or document fails schema/safety checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError(pub String);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValidationError {}

pub type VResult<T> = Result<T, ValidationError>;

/// Window scoping rules (`global`, `include`, `exclude`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub mode: String,
    pub wm_class: Vec<String>,
    pub title: Vec<String>,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            mode: "global".to_string(),
            wm_class: Vec::new(),
            title: Vec::new(),
        }
    }
}

/// Ordered safe macro step types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MacroStep {
    Paste {
        text: String,
    },
    Key {
        combo: String,
    },
    Delay {
        ms: u32,
    },
    FocusOrLaunch {
        wm_class: String,
        title: String,
        command: String,
    },
    Run {
        command: String,
        to_clipboard: bool,
        timeout_s: f64,
    },
}

impl MacroStep {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Paste { .. } => "paste",
            Self::Key { .. } => "key",
            Self::Delay { .. } => "delay",
            Self::FocusOrLaunch { .. } => "focus_or_launch",
            Self::Run { .. } => "run",
        }
    }
}

/// Text expansion snippet rule (Schema v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnippetRule {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub trigger: String,
    pub boundary: String,
    pub case_sensitive: bool,
    pub delete_trigger: bool,
    pub send_mode: String,
    pub expansion_mode: String,
    pub template: String,
    pub phrases: Vec<String>,
    pub rotate_index: usize,
    pub scope: Scope,
}

/// Multi-step desktop macro rule (Schema v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacroRule {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub hotkey: String,
    pub steps: Vec<MacroStep>,
    pub scope: Scope,
}

/// Unified rule enum serialized in flat Schema v1 JSON (`kind: "snippet" | "macro"`).
#[derive(Debug, Clone, PartialEq)]
pub enum Rule {
    Snippet(SnippetRule),
    Macro(MacroRule),
}

impl Rule {
    pub fn id(&self) -> &str {
        match self {
            Self::Snippet(s) => &s.id,
            Self::Macro(m) => &m.id,
        }
    }

    pub fn set_id(&mut self, id: String) {
        match self {
            Self::Snippet(s) => s.id = id,
            Self::Macro(m) => m.id = id,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Snippet(_) => "snippet",
            Self::Macro(_) => "macro",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Snippet(s) => &s.name,
            Self::Macro(m) => &m.name,
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::Snippet(s) => s.enabled,
            Self::Macro(m) => m.enabled,
        }
    }

    pub fn set_enabled(&mut self, en: bool) {
        match self {
            Self::Snippet(s) => s.enabled = en,
            Self::Macro(m) => m.enabled = en,
        }
    }

    pub fn trigger_or_hotkey(&self) -> &str {
        match self {
            Self::Snippet(s) => &s.trigger,
            Self::Macro(m) => &m.hotkey,
        }
    }

    pub fn scope(&self) -> &Scope {
        match self {
            Self::Snippet(s) => &s.scope,
            Self::Macro(m) => &m.scope,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Snippet(s) => serde_json::to_value(s).unwrap_or(Value::Null),
            Self::Macro(m) => serde_json::to_value(m).unwrap_or(Value::Null),
        }
    }
}

impl Serialize for Rule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Snippet(s) => s.serialize(serializer),
            Self::Macro(m) => m.serialize(serializer),
        }
    }
}

/// Top-level Schema v1 rules document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RulesDocument {
    pub version: u32,
    pub rules: Vec<Rule>,
}

pub fn empty_document() -> RulesDocument {
    RulesDocument {
        version: SCHEMA_VERSION,
        rules: Vec::new(),
    }
}

/// Generate a clean unique rule identifier (`<prefix>-<8hex>`).
pub fn new_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let mixed = nanos ^ (seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)) ^ (pid << 16);
    format!("{prefix}-{:08x}", (mixed ^ (mixed >> 32)) as u32)
}

fn mod_alias(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "ctl" | "primary" => Some("ctrl"),
        "shift" => Some("shift"),
        "alt" | "mod1" => Some("alt"),
        "super" | "mod4" | "meta" | "hyper" => Some("super"),
        _ => None,
    }
}

fn mod_label(m: &str) -> &'static str {
    match m {
        "ctrl" => "Ctrl",
        "shift" => "Shift",
        "alt" => "Alt",
        "super" => "Super",
        _ => "",
    }
}

fn mod_xfce(m: &str) -> &'static str {
    match m {
        "ctrl" => "<Primary>",
        "shift" => "<Shift>",
        "alt" => "<Alt>",
        "super" => "<Super>",
        _ => "",
    }
}

fn is_mod_only_key(low: &str) -> bool {
    matches!(
        low,
        "control_l"
            | "control_r"
            | "ctrl"
            | "shift_l"
            | "shift_r"
            | "shift"
            | "alt_l"
            | "alt_r"
            | "alt"
            | "super_l"
            | "super_r"
            | "super"
            | "meta_l"
            | "meta_r"
            | "hyper_l"
            | "hyper_r"
            | "iso_level3_shift"
    )
}

fn key_alias(low: &str) -> Option<&'static str> {
    match low {
        "esc" | "escape" => Some("Escape"),
        "enter" | "return" => Some("Return"),
        "tab" => Some("Tab"),
        "space" => Some("space"),
        "bksp" | "backspace" => Some("BackSpace"),
        "del" | "delete" => Some("Delete"),
        "ins" | "insert" => Some("Insert"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pgup" | "pageup" | "page_up" | "prior" => Some("Prior"),
        "pgdn" | "pagedown" | "page_down" | "next" => Some("Next"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "print" => Some("Print"),
        "pause" => Some("Pause"),
        "menu" => Some("Menu"),
        "caps_lock" => Some("Caps_Lock"),
        "scroll_lock" => Some("Scroll_Lock"),
        "num_lock" => Some("Num_Lock"),
        "minus" => Some("minus"),
        "equal" => Some("equal"),
        "plus" => Some("plus"),
        "comma" => Some("comma"),
        "period" => Some("period"),
        "slash" => Some("slash"),
        "backslash" => Some("backslash"),
        "semicolon" => Some("semicolon"),
        "apostrophe" => Some("apostrophe"),
        "bracketleft" => Some("bracketleft"),
        "bracketright" => Some("bracketright"),
        "grave" => Some("grave"),
        _ => None,
    }
}

fn display_key(ks: &str) -> Option<&'static str> {
    match ks {
        "Escape" => Some("Esc"),
        "Return" => Some("Enter"),
        "BackSpace" => Some("Backspace"),
        "Prior" => Some("PageUp"),
        "Next" => Some("PageDown"),
        "space" => Some("Space"),
        "minus" => Some("-"),
        "equal" => Some("="),
        "plus" => Some("+"),
        "comma" => Some(","),
        "period" => Some("."),
        "slash" => Some("/"),
        "backslash" => Some("\\"),
        "semicolon" => Some(";"),
        "apostrophe" => Some("'"),
        "bracketleft" => Some("["),
        "bracketright" => Some("]"),
        "grave" => Some("`"),
        _ => None,
    }
}

fn char_to_keysym(ch: &str) -> Option<&'static str> {
    match ch {
        "-" => Some("minus"),
        "=" => Some("equal"),
        "+" => Some("plus"),
        "," => Some("comma"),
        "." => Some("period"),
        "/" => Some("slash"),
        "\\" => Some("backslash"),
        ";" => Some("semicolon"),
        "'" => Some("apostrophe"),
        "[" => Some("bracketleft"),
        "]" => Some("bracketright"),
        "`" => Some("grave"),
        _ => None,
    }
}

pub fn is_fn_key(key: &str) -> bool {
    let b = key.as_bytes();
    if b.len() < 2 || b.len() > 3 || !(b[0] == b'F' || b[0] == b'f') {
        return false;
    }
    if let Ok(n) = key[1..].parse::<u32>() {
        (1..=24).contains(&n) && !key[1..].starts_with('0')
    } else {
        false
    }
}

fn normalize_keysym(raw: &str) -> VResult<String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(ValidationError("missing key name".into()));
    }
    if let Some(ks) = char_to_keysym(key) {
        return Ok(ks.to_string());
    }
    let low = key.to_ascii_lowercase();
    if is_mod_only_key(&low) {
        return Err(ValidationError(format!(
            "hotkey cannot be a modifier key alone ({key})"
        )));
    }
    if low.starts_with("button") || low.starts_with("pointer") {
        return Err(ValidationError(format!(
            "mouse buttons are not allowed in hotkeys ({key})"
        )));
    }
    if let Some(ks) = key_alias(&low) {
        return Ok(ks.to_string());
    }
    if is_fn_key(key) {
        return Ok(format!("F{}", &key[1..]));
    }
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ch.is_alphanumeric() {
            return Ok(if ch.is_alphabetic() {
                ch.to_lowercase().to_string()
            } else {
                ch.to_string()
            });
        }
    }
    if key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Ok(key.to_string());
    }
    Err(ValidationError(format!("invalid key name {raw:?}")))
}

/// Parse `<Primary><Alt>m` or `Ctrl+Alt+M` into `(BTreeSet<mod>, keysym)`.
pub fn parse_combo(spec: &str, require_modifier: bool) -> VResult<(BTreeSet<String>, String)> {
    let text = spec.trim();
    if text.is_empty() {
        return Err(ValidationError("hotkey cannot be empty".into()));
    }
    let mut mods = BTreeSet::new();
    let key_part: String;

    if text.contains('<') && text.contains('>') {
        let mut pos = 0usize;
        let bytes = text.as_bytes();
        while pos < bytes.len() && bytes[pos] == b'<' {
            let Some(rel_end) = text[pos + 1..].find('>') else {
                return Err(ValidationError(format!(
                    "invalid accelerator syntax {spec:?}"
                )));
            };
            let end = pos + 1 + rel_end;
            let token = &text[pos + 1..end];
            if token.contains('<') || token.is_empty() {
                return Err(ValidationError(format!(
                    "invalid accelerator syntax {spec:?}"
                )));
            }
            let Some(alias) = mod_alias(token) else {
                return Err(ValidationError(format!("unknown modifier {token:?}")));
            };
            mods.insert(alias.to_string());
            pos = end + 1;
        }
        let rem = text[pos..].trim();
        if rem.contains('<') || rem.contains('>') {
            return Err(ValidationError(format!(
                "invalid accelerator syntax {spec:?}"
            )));
        }
        key_part = rem.to_string();
    } else {
        let parts: Vec<&str> = text
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(ValidationError("hotkey cannot be empty".into()));
        }
        for p in &parts[..parts.len() - 1] {
            let Some(alias) = mod_alias(p) else {
                return Err(ValidationError(format!(
                    "unknown modifier {p:?} in {spec:?}"
                )));
            };
            mods.insert(alias.to_string());
        }
        key_part = parts[parts.len() - 1].to_string();
        if mod_alias(&key_part).is_some() {
            return Err(ValidationError(format!(
                "hotkey needs a non-modifier key ({spec:?})"
            )));
        }
    }

    let keysym = normalize_keysym(&key_part)?;
    if require_modifier {
        if mods.is_empty() {
            return Err(ValidationError(format!(
                "macro hotkey {spec:?} must include a modifier (Ctrl, Alt, or Super)"
            )));
        }
        let has_non_shift = mods.iter().any(|m| m != "shift");
        if !has_non_shift && !is_fn_key(&keysym) {
            return Err(ValidationError(format!(
                "macro hotkey {spec:?} cannot use Shift alone on a regular key"
            )));
        }
    }
    Ok((mods, keysym))
}

/// Format `(mods, keysym)` into human-readable canonical form like `Ctrl+Alt+M`.
pub fn format_hotkey(mods: &BTreeSet<String>, keysym: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for m in MODS {
        if mods.contains(*m) {
            parts.push(mod_label(m).to_string());
        }
    }
    let ktext = if keysym.len() == 1 && keysym.chars().all(|c| c.is_alphabetic()) {
        keysym.to_uppercase()
    } else if let Some(d) = display_key(keysym) {
        d.to_string()
    } else {
        keysym.to_string()
    };
    parts.push(ktext);
    parts.join("+")
}

/// Validate and return canonical hotkey string.
pub fn normalize_hotkey(spec: &str, require_modifier: bool) -> VResult<String> {
    let (mods, keysym) = parse_combo(spec, require_modifier)?;
    Ok(format_hotkey(&mods, &keysym))
}

/// Canonical comparable tuple `(BTreeSet<mod>, keysym_lower)` for conflict matching.
pub fn combo_identity(spec: &str) -> VResult<(BTreeSet<String>, String)> {
    let (mods, keysym) = parse_combo(spec, false)?;
    Ok((mods, keysym.to_ascii_lowercase()))
}

/// Convert hotkey string to `<Primary><Alt>m` form.
#[allow(dead_code)]
pub fn to_xfce_accel(spec: &str) -> VResult<String> {
    let (mods, keysym) = parse_combo(spec, false)?;
    let mut out = String::new();
    for m in MODS {
        if mods.contains(*m) {
            out.push_str(mod_xfce(m));
        }
    }
    out.push_str(&keysym);
    Ok(out)
}

/// Validate and clamp a step delay in milliseconds to `10..=10000`.
pub fn clamp_delay_f64(ms: f64) -> VResult<u32> {
    if !ms.is_finite() || ms < 0.0 {
        return Err(ValidationError("delay ms cannot be negative".into()));
    }
    let val = ms.round() as i64;
    Ok(val.clamp(DELAY_MIN_MS as i64, DELAY_MAX_MS as i64) as u32)
}

pub fn clamp_delay(ms: i64) -> VResult<u32> {
    if ms < 0 {
        return Err(ValidationError("delay ms cannot be negative".into()));
    }
    Ok(ms.clamp(DELAY_MIN_MS as i64, DELAY_MAX_MS as i64) as u32)
}

/// POSIX shell-like word splitter matching Python `shlex.split`.
pub fn shlex_split(input: &str) -> VResult<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                match chars.peek().copied() {
                    Some(nc @ ('"' | '\\' | '$' | '`' | '\n')) => {
                        chars.next();
                        if nc != '\n' {
                            current.push(nc);
                        }
                    }
                    Some(_) => current.push('\\'),
                    None => {
                        return Err(ValidationError(
                            "invalid command syntax: No escaped character".into(),
                        ));
                    }
                }
            } else {
                current.push(c);
            }
        } else if c.is_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut current));
                in_token = false;
            }
        } else if c == '\'' {
            in_single = true;
            in_token = true;
        } else if c == '"' {
            in_double = true;
            in_token = true;
        } else if c == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some(nc) => {
                    current.push(nc);
                    in_token = true;
                }
                None => {
                    return Err(ValidationError(
                        "invalid command syntax: No escaped character".into(),
                    ));
                }
            }
        } else {
            current.push(c);
            in_token = true;
        }
    }

    if in_single || in_double {
        return Err(ValidationError(
            "invalid command syntax: No closing quotation".into(),
        ));
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn check_command(command: &str, required: bool) -> VResult<String> {
    let cmd = command.trim();
    if cmd.is_empty() {
        if required {
            return Err(ValidationError("command cannot be empty".into()));
        }
        return Ok(String::new());
    }
    let argv = shlex_split(cmd)?;
    if argv.is_empty() {
        return Err(ValidationError("command cannot be empty".into()));
    }
    Ok(cmd.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedCommandPreview {
    pub rule_id: String,
    pub rule_name: String,
    pub step_kind: &'static str,
    pub command: String,
}

pub fn sanitize_command_display(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_control()
                || ('\u{200B}'..='\u{200F}').contains(&c)
                || ('\u{202A}'..='\u{202E}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)
            {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Collect every `Run` and `FocusOrLaunch` command across a list of rules for explicit pre-use review.
pub fn collect_imported_commands(rules: &[Rule]) -> Vec<ImportedCommandPreview> {
    let mut out = Vec::new();
    for r in rules {
        if let Rule::Macro(m) = r {
            for step in &m.steps {
                match step {
                    MacroStep::Run { command, .. } if !command.trim().is_empty() => {
                        out.push(ImportedCommandPreview {
                            rule_id: m.id.clone(),
                            rule_name: sanitize_command_display(&m.name),
                            step_kind: "RUN",
                            command: sanitize_command_display(command),
                        });
                    }
                    MacroStep::FocusOrLaunch { command, .. } if !command.trim().is_empty() => {
                        out.push(ImportedCommandPreview {
                            rule_id: m.id.clone(),
                            rule_name: sanitize_command_display(&m.name),
                            step_kind: "FOCUS_OR_LAUNCH",
                            command: sanitize_command_display(command),
                        });
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

fn clean_patterns_str(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for part in raw.split(',') {
        let s = part.trim();
        if !s.is_empty() && seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    out
}

fn clean_patterns_value(val: Option<&Value>, label: &str) -> VResult<Vec<String>> {
    match val {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(clean_patterns_str(s)),
        Some(Value::Array(arr)) => {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(ValidationError(format!(
                        "{label} patterns must be strings"
                    )));
                };
                let t = s.trim();
                if !t.is_empty() && seen.insert(t.to_string()) {
                    out.push(t.to_string());
                }
            }
            Ok(out)
        }
        _ => Err(ValidationError(format!(
            "{label} patterns must be a list of strings"
        ))),
    }
}

pub fn normalize_scope_parts(mode: &str, wm_class_csv: &str, title_csv: &str) -> VResult<Scope> {
    let mode_norm = mode.trim().to_ascii_lowercase();
    if !matches!(mode_norm.as_str(), "global" | "include" | "exclude") {
        return Err(ValidationError(
            "scope mode must be one of: global, include, exclude".into(),
        ));
    }
    let wm_class = clean_patterns_str(wm_class_csv);
    let title = clean_patterns_str(title_csv);
    if mode_norm != "global" && wm_class.is_empty() && title.is_empty() {
        return Err(ValidationError(format!(
            "scope {mode_norm:?} requires at least one wm_class or title pattern"
        )));
    }
    Ok(Scope {
        mode: mode_norm,
        wm_class,
        title,
    })
}

pub fn normalize_scope_value(val: Option<&Value>) -> VResult<Scope> {
    let Some(v) = val else {
        return Ok(Scope::default());
    };
    if v.is_null() {
        return Ok(Scope::default());
    }
    let Some(obj) = v.as_object() else {
        return Err(ValidationError("scope must be an object".into()));
    };
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("global")
        .trim()
        .to_ascii_lowercase();
    if !matches!(mode.as_str(), "global" | "include" | "exclude") {
        return Err(ValidationError(
            "scope mode must be one of: global, include, exclude".into(),
        ));
    }
    let wm_class = clean_patterns_value(obj.get("wm_class"), "wm_class")?;
    let title = clean_patterns_value(obj.get("title"), "title")?;
    if mode != "global" && wm_class.is_empty() && title.is_empty() {
        return Err(ValidationError(format!(
            "scope {mode:?} requires at least one wm_class or title pattern"
        )));
    }
    Ok(Scope {
        mode,
        wm_class,
        title,
    })
}

pub fn normalize_step_value(v: &Value) -> VResult<MacroStep> {
    let Some(obj) = v.as_object() else {
        return Err(ValidationError("step must be an object".into()));
    };
    let stype = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match stype.as_str() {
        "paste" => {
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("");
            if text.is_empty() {
                return Err(ValidationError("paste step requires non-empty text".into()));
            }
            Ok(MacroStep::Paste {
                text: text.to_string(),
            })
        }
        "key" => {
            let combo = obj.get("combo").and_then(Value::as_str).unwrap_or("");
            let (mods, keysym) = parse_combo(combo, false)?;
            Ok(MacroStep::Key {
                combo: format_hotkey(&mods, &keysym),
            })
        }
        "delay" => {
            let default_ms = Value::Number(100.into());
            let ms_val = obj.get("ms").unwrap_or(&default_ms);
            let ms = match ms_val {
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        clamp_delay(i)?
                    } else if let Some(f) = n.as_f64() {
                        clamp_delay_f64(f)?
                    } else {
                        return Err(ValidationError("delay ms must be a number".into()));
                    }
                }
                _ => return Err(ValidationError("delay ms must be a number".into())),
            };
            Ok(MacroStep::Delay { ms })
        }
        "focus_or_launch" => {
            let wm_class = obj
                .get("wm_class")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let command = check_command(
                obj.get("command").and_then(Value::as_str).unwrap_or(""),
                false,
            )?;
            if wm_class.is_empty() && title.is_empty() && command.is_empty() {
                return Err(ValidationError(
                    "focus_or_launch requires wm_class, title, or command".into(),
                ));
            }
            Ok(MacroStep::FocusOrLaunch {
                wm_class,
                title,
                command,
            })
        }
        "run" => {
            let command = check_command(
                obj.get("command").and_then(Value::as_str).unwrap_or(""),
                true,
            )?;
            let to_clipboard = obj
                .get("to_clipboard")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let timeout_raw = match obj.get("timeout_s") {
                None | Some(Value::Null) => 5.0,
                Some(Value::Number(n)) => n
                    .as_f64()
                    .ok_or_else(|| ValidationError("run timeout_s must be a number".into()))?,
                _ => return Err(ValidationError("run timeout_s must be a number".into())),
            };
            let clamped = timeout_raw.clamp(RUN_TIMEOUT_MIN_S, RUN_TIMEOUT_MAX_S);
            let timeout_s = (clamped * 100.0).round() / 100.0;
            Ok(MacroStep::Run {
                command,
                to_clipboard,
                timeout_s,
            })
        }
        _ => Err(ValidationError(format!(
            "unknown step type {stype:?} (allowed: paste, key, delay, focus_or_launch, run)"
        ))),
    }
}

#[allow(dead_code)]
pub fn normalize_step(step: &MacroStep) -> VResult<MacroStep> {
    let val = serde_json::to_value(step)
        .map_err(|e| ValidationError(format!("invalid step: {e}")))?;
    normalize_step_value(&val)
}

pub fn validate_macro_safety(steps: &[MacroStep]) -> VResult<()> {
    if steps.is_empty() {
        return Err(ValidationError("macro must have at least one step".into()));
    }
    if steps.len() > MAX_MACRO_STEPS {
        return Err(ValidationError(format!(
            "macro has {} steps (max {MAX_MACRO_STEPS} allowed)",
            steps.len()
        )));
    }
    let key_steps = steps
        .iter()
        .filter(|s| matches!(s, MacroStep::Key { .. }))
        .count();
    if key_steps > MAX_KEY_STEPS {
        return Err(ValidationError(format!(
            "macro has {key_steps} key steps (max {MAX_KEY_STEPS} allowed to prevent rapid-fire abuse)"
        )));
    }
    if key_steps >= 8 {
        let total_delay: u32 = steps
            .iter()
            .filter_map(|s| match s {
                MacroStep::Delay { ms } => Some(*ms),
                _ => None,
            })
            .sum();
        if (total_delay as usize) < key_steps * 15 {
            return Err(ValidationError(
                "rapid-fire key sequence rejected: add safe delays between repeated key steps"
                    .into(),
            ));
        }
    }
    Ok(())
}

pub fn normalize_snippet_value(v: &Value) -> VResult<SnippetRule> {
    let Some(obj) = v.as_object() else {
        return Err(ValidationError("rule must be an object".into()));
    };
    let mut rid = obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if rid.is_empty() {
        rid = new_id("snip");
    }
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let trigger = match obj.get("trigger") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    if trigger.is_empty() || trigger != trigger.trim() {
        return Err(ValidationError(
            "snippet trigger must be a non-empty string without leading/trailing whitespace".into(),
        ));
    }
    if trigger.chars().count() > MAX_TRIGGER_LEN {
        return Err(ValidationError(format!(
            "snippet trigger exceeds {MAX_TRIGGER_LEN} characters"
        )));
    }
    if trigger.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return Err(ValidationError(
            "snippet trigger cannot contain control characters".into(),
        ));
    }
    if trigger.chars().any(char::is_whitespace) {
        return Err(ValidationError(
            "snippet trigger cannot contain whitespace".into(),
        ));
    }

    let boundary = obj
        .get("boundary")
        .and_then(Value::as_str)
        .unwrap_or("endchar")
        .trim()
        .to_ascii_lowercase();
    if !matches!(boundary.as_str(), "endchar" | "immediate") {
        return Err(ValidationError(
            "boundary must be 'endchar' or 'immediate'".into(),
        ));
    }
    let send_mode = obj
        .get("send_mode")
        .and_then(Value::as_str)
        .unwrap_or("paste")
        .trim()
        .to_ascii_lowercase();
    if !matches!(send_mode.as_str(), "paste" | "type") {
        return Err(ValidationError(
            "send_mode must be 'paste' or 'type'".into(),
        ));
    }
    let expansion_mode = obj
        .get("expansion_mode")
        .and_then(Value::as_str)
        .unwrap_or("text")
        .trim()
        .to_ascii_lowercase();
    if !matches!(expansion_mode.as_str(), "text" | "rotate") {
        return Err(ValidationError(
            "expansion_mode must be 'text' or 'rotate'".into(),
        ));
    }

    let template = match obj.get("template") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        _ => {
            return Err(ValidationError(
                "snippet template must be a string".into(),
            ));
        }
    };
    let phrases: Vec<String> = match obj.get("phrases") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(ValidationError(
                        "snippet phrases must be a list of strings".into(),
                    ));
                };
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            }
            out
        }
        _ => {
            return Err(ValidationError(
                "snippet phrases must be a list of strings".into(),
            ));
        }
    };

    if expansion_mode == "text" && template.is_empty() {
        return Err(ValidationError(
            "snippet template cannot be empty in text mode".into(),
        ));
    }
    if expansion_mode == "rotate" && phrases.is_empty() {
        return Err(ValidationError(
            "rotating snippet requires at least one non-empty phrase".into(),
        ));
    }

    let mut rotate_index = obj
        .get("rotate_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    if !phrases.is_empty() {
        rotate_index %= phrases.len();
    } else {
        rotate_index = 0;
    }

    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let case_sensitive = obj
        .get("case_sensitive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let delete_trigger = obj
        .get("delete_trigger")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let scope = normalize_scope_value(obj.get("scope"))?;

    Ok(SnippetRule {
        id: rid,
        kind: "snippet".to_string(),
        name: if name.is_empty() {
            trigger.clone()
        } else {
            name
        },
        enabled,
        trigger,
        boundary,
        case_sensitive,
        delete_trigger,
        send_mode,
        expansion_mode,
        template,
        phrases,
        rotate_index,
        scope,
    })
}

pub fn normalize_macro_value(v: &Value) -> VResult<MacroRule> {
    let Some(obj) = v.as_object() else {
        return Err(ValidationError("rule must be an object".into()));
    };
    let mut rid = obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if rid.is_empty() {
        rid = new_id("macro");
    }
    let hotkey = normalize_hotkey(
        obj.get("hotkey").and_then(Value::as_str).unwrap_or(""),
        true,
    )?;
    let name_raw = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let name = if name_raw.is_empty() {
        hotkey.clone()
    } else {
        name_raw.to_string()
    };
    let Some(steps_arr) = obj.get("steps").and_then(Value::as_array) else {
        return Err(ValidationError("macro steps must be a list".into()));
    };
    let mut steps = Vec::with_capacity(steps_arr.len());
    for s in steps_arr {
        steps.push(normalize_step_value(s)?);
    }
    validate_macro_safety(&steps)?;
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let scope = normalize_scope_value(obj.get("scope"))?;
    Ok(MacroRule {
        id: rid,
        kind: "macro".to_string(),
        name,
        enabled,
        hotkey,
        steps,
        scope,
    })
}

pub fn normalize_rule_value(v: &Value) -> VResult<Rule> {
    let Some(obj) = v.as_object() else {
        return Err(ValidationError("rule must be an object".into()));
    };
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match kind.as_str() {
        "snippet" => Ok(Rule::Snippet(normalize_snippet_value(v)?)),
        "macro" => Ok(Rule::Macro(normalize_macro_value(v)?)),
        _ => Err(ValidationError(format!(
            "rule kind must be 'snippet' or 'macro', not {kind:?}"
        ))),
    }
}

pub fn normalize_document_value(v: &Value) -> VResult<RulesDocument> {
    let Some(obj) = v.as_object() else {
        return Err(ValidationError("rules document must be a JSON object".into()));
    };
    let ver = match obj.get("version") {
        None => SCHEMA_VERSION as u64,
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(_) => 0,
    };
    if ver != SCHEMA_VERSION as u64 {
        return Err(ValidationError(format!(
            "unsupported schema version {ver} (expected {SCHEMA_VERSION})"
        )));
    }
    let rules_raw = match obj.get("rules") {
        None => &[][..],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return Err(ValidationError("'rules' must be a list".into())),
    };
    let mut rules = Vec::with_capacity(rules_raw.len());
    let mut seen_ids = HashSet::new();
    for (i, item) in rules_raw.iter().enumerate() {
        let mut norm = normalize_rule_value(item)
            .map_err(|e| ValidationError(format!("rule #{}: {}", i + 1, e)))?;
        if seen_ids.contains(norm.id()) {
            let pref = if norm.kind() == "snippet" {
                "snip"
            } else {
                "macro"
            };
            norm.set_id(new_id(pref));
        }
        seen_ids.insert(norm.id().to_string());
        rules.push(norm);
    }
    Ok(RulesDocument {
        version: SCHEMA_VERSION,
        rules,
    })
}

pub fn normalize_rules(rules: &[Rule]) -> VResult<RulesDocument> {
    let vals: Vec<Value> = rules.iter().map(Rule::to_value).collect();
    let doc = serde_json::json!({
        "version": SCHEMA_VERSION,
        "rules": vals,
    });
    normalize_document_value(&doc)
}

/// Human-readable one-line scope summary matching `app.py::_format_scope`.
pub fn format_scope(scope: &Scope) -> String {
    if scope.mode == "global" {
        return "Global".to_string();
    }
    let mut pats = Vec::new();
    pats.extend(scope.wm_class.iter().cloned());
    pats.extend(scope.title.iter().cloned());
    let prefix = if scope.mode == "include" {
        "Only: "
    } else {
        "Except: "
    };
    let mut text = pats.join(", ");
    if text.chars().count() > 32 {
        let cut: String = text.chars().take(29).collect();
        text = format!("{cut}...");
    }
    format!("{prefix}{text}")
}

/// Human-readable one-line step description matching `editor.py::_describe_step`.
pub fn describe_step(step: &MacroStep) -> String {
    match step {
        MacroStep::Paste { text } => {
            let mut t = text.replace('\n', "\\n");
            if t.chars().count() > 48 {
                let cut: String = t.chars().take(45).collect();
                t = format!("{cut}...");
            }
            format!("PASTE  '{t}'")
        }
        MacroStep::Key { combo } => format!("KEY    {combo}"),
        MacroStep::Delay { ms } => format!("DELAY  {ms} ms"),
        MacroStep::FocusOrLaunch {
            wm_class,
            title,
            command,
        } => {
            let mut parts = Vec::new();
            if !wm_class.is_empty() {
                parts.push(format!("class={wm_class}"));
            }
            if !title.is_empty() {
                parts.push(format!("title={title}"));
            }
            if !command.is_empty() {
                parts.push(format!("cmd={command}"));
            }
            format!("FOCUS  {}", parts.join(", "))
        }
        MacroStep::Run {
            command,
            to_clipboard,
            ..
        } => {
            let clip = if *to_clipboard { " -> clipboard" } else { "" };
            format!("RUN    {command}{clip}")
        }
    }
}
