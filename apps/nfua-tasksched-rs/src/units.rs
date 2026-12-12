//! Systemd unit file parsing, drop-in merging, and own-task pair rendering
//! (1:1 parity with `units.py`).

use crate::sched;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const APP: &str = "nfua-tasksched";
pub const FILES: &str = "tasksched";
pub const PREFIX: &str = "nfua-task-";
pub const MARKER: &str =
    "# nfua-tasksched: created by Task Scheduler (nfua-tasksched); edit or delete it there.";
pub const SPEC_TAG: &str = "# nfua-tasksched-task: ";

pub const KINDS: [&str; 6] = ["daily", "weekly", "monthly", "once", "boot", "logon"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TriggerSpec {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub days: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub months: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monthdays: Vec<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub last_day: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<f64>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Default for TriggerSpec {
    fn default() -> Self {
        Self {
            kind: "daily".to_string(),
            time: Some("03:00".to_string()),
            days: Vec::new(),
            months: Vec::new(),
            monthdays: Vec::new(),
            last_day: false,
            date: None,
            delay: None,
            repeat: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ActionSpec {
    #[serde(default)]
    pub program: String,
    #[serde(default)]
    pub arguments: String,
    #[serde(default)]
    pub start_in: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskSettings {
    #[serde(default = "default_true")]
    pub persistent: bool,
    #[serde(default)]
    pub random_delay: f64,
    #[serde(default = "default_timeout")]
    pub timeout: f64,
    #[serde(default)]
    pub ac_power: bool,
}

fn default_true() -> bool {
    true
}

fn default_timeout() -> f64 {
    72.0 * 3600.0
}

impl Default for TaskSettings {
    fn default() -> Self {
        Self {
            persistent: true,
            random_delay: 0.0,
            timeout: 72.0 * 3600.0,
            ac_power: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub created: Option<f64>,
    #[serde(default)]
    pub triggers: Vec<TriggerSpec>,
    #[serde(default)]
    pub actions: Vec<ActionSpec>,
    #[serde(default)]
    pub settings: TaskSettings,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for TaskSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            author: current_user_name(),
            created: None,
            triggers: Vec::new(),
            actions: Vec::new(),
            settings: TaskSettings::default(),
            enabled: true,
        }
    }
}

pub fn current_user_name() -> String {
    unsafe {
        let uid = libc::getuid();
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            let cs = std::ffi::CStr::from_ptr((*pw).pw_name);
            if let Ok(s) = cs.to_str() {
                return s.to_string();
            }
        }
        uid.to_string()
    }
}

pub fn is_marker(line: &str) -> bool {
    line.trim_end_matches('\n').trim() == MARKER
}

pub fn split_unit(unit: &str) -> Option<(&str, &str)> {
    let rest = unit.strip_prefix(PREFIX)?;
    if let Some(stem) = rest.strip_suffix(".timer") {
        Some((PREFIX, stem))
    } else if let Some(stem) = rest.strip_suffix(".service") {
        Some((PREFIX, stem))
    } else {
        None
    }
}

pub fn is_own_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !name.starts_with(PREFIX) {
        return false;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    text.lines().next().map(is_marker).unwrap_or(false)
}

pub fn read_spec(text: &str) -> Option<TaskSpec> {
    let mut lines = text.lines();
    let first = lines.next()?;
    if !is_marker(first) {
        return None;
    }
    for line in lines.take(5) {
        if let Some(rest) = line.strip_prefix(SPEC_TAG) {
            let val: Value = serde_json::from_str(rest).ok()?;
            if !val.is_object() {
                return None;
            }
            return serde_json::from_value(val).ok();
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Unit file parsing and drop-in merging
// ---------------------------------------------------------------------------

pub type UnitMap = BTreeMap<String, BTreeMap<String, Vec<String>>>;
pub type RawUnitMap = BTreeMap<String, BTreeMap<String, Vec<Option<String>>>>;

/// Parse a systemd unit file. When `keep_reset` is true (for drop-ins), empty assignments
/// are preserved as `None` so `merge_units` resets the base values at that point.
pub fn parse_raw(text: &str, keep_reset: bool) -> RawUnitMap {
    let mut out: RawUnitMap = BTreeMap::new();
    let mut cur_sec: Option<String> = None;
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let mut line = lines[i].trim().to_string();
        i += 1;
        while line.ends_with('\\') && i < lines.len() {
            line.pop();
            line.push(' ');
            line.push_str(lines[i].trim());
            i += 1;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
            let name = line[1..line.len() - 1].to_string();
            out.entry(name.clone()).or_default();
            cur_sec = Some(name);
            continue;
        }
        let Some(ref sec_name) = cur_sec else {
            continue;
        };
        let Some((k_raw, v_raw)) = line.split_once('=') else {
            continue;
        };
        let k = k_raw.trim().to_string();
        let v = v_raw.trim().to_string();
        let sec = out.entry(sec_name.clone()).or_default();
        if v.is_empty() {
            if keep_reset {
                sec.entry(k).or_default().push(None);
            } else {
                sec.insert(k, Vec::new());
            }
        } else {
            sec.entry(k).or_default().push(Some(v));
        }
    }
    out
}

pub fn parse_unit(text: &str) -> UnitMap {
    let raw = parse_raw(text, false);
    let mut out: UnitMap = BTreeMap::new();
    for (sec, kv) in raw {
        let mut map = BTreeMap::new();
        for (k, vals) in kv {
            let filtered: Vec<String> = vals.into_iter().flatten().collect();
            map.insert(k, filtered);
        }
        out.insert(sec, map);
    }
    out
}

pub fn merge_units(base: &UnitMap, dropins: &[RawUnitMap]) -> UnitMap {
    let mut out = base.clone();
    for d in dropins {
        for (sec, kv) in d {
            let tgt = out.entry(sec.clone()).or_default();
            for (k, vals) in kv {
                if vals.is_empty() {
                    tgt.insert(k.clone(), Vec::new());
                    continue;
                }
                let cur = tgt.entry(k.clone()).or_default();
                for item in vals {
                    match item {
                        None => cur.clear(),
                        Some(v) => cur.push(v.clone()),
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Names, quoting, validation, rendering
// ---------------------------------------------------------------------------

pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let cut = if trimmed.len() > 40 {
        trimmed[..40].trim_matches('-')
    } else {
        trimmed
    };
    if cut.is_empty() {
        "task".to_string()
    } else {
        cut.to_string()
    }
}

pub fn unit_names(slug_str: &str) -> (String, String) {
    (
        format!("{PREFIX}{slug_str}.timer"),
        format!("{PREFIX}{slug_str}.service"),
    )
}

pub fn free_slug(name: &str, unit_dir: &Path) -> String {
    let base = slug(name);
    let mut s = base.clone();
    let mut n = 2_u32;
    loop {
        let (t, sv) = unit_names(&s);
        if !unit_dir.join(&t).exists() && !unit_dir.join(&sv).exists() {
            return s;
        }
        s = format!("{base}-{n}");
        n += 1;
    }
}

fn reject_ctl_line(text: &str, label: &str) -> Result<(), String> {
    if text.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "{label} cannot contain newlines, carriage returns, or NUL bytes."
        ));
    }
    Ok(())
}

fn esc_spec(text: &str) -> String {
    text.replace('\0', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('%', "%%")
}

pub fn quote_word(word: &str) -> String {
    let cleaned = word.replace('\0', "");
    let w = cleaned.replace('%', "%%").replace('$', "$$");
    let safe = !w.is_empty()
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        w
    } else {
        format!(
            "\"{}\"",
            w.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
        )
    }
}

pub fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            return format!("{home}/{rest}");
        }
    } else if path == "~" {
        if let Ok(home) = env::var("HOME") {
            return home;
        }
    }
    path.to_string()
}

pub fn find_in_path(prog: &str) -> Option<PathBuf> {
    if prog.contains('/') {
        let p = PathBuf::from(prog);
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(prog);
        if cand.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&cand) {
                    if meta.permissions().mode() & 0o111 != 0 {
                        return Some(cand);
                    }
                }
            }
        }
    }
    None
}

/// POSIX-like shell word splitting (mirrors `shlex.split`).
pub fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push('\\');
                    }
                } else {
                    return Err("no escaped character".to_string());
                }
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\'' => {
                    in_single = true;
                    in_word = true;
                }
                '"' => {
                    in_double = true;
                    in_word = true;
                }
                '\\' => {
                    in_word = true;
                    if let Some(next) = chars.next() {
                        if next != '\n' {
                            cur.push(next);
                        }
                    } else {
                        return Err("no escaped character".to_string());
                    }
                }
                c if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                c => {
                    cur.push(c);
                    in_word = true;
                }
            }
        }
    }
    if in_single || in_double {
        return Err("no closing quotation".to_string());
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

pub fn shell_quote(w: &str) -> String {
    if !w.is_empty()
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c))
    {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\"'\"'"))
    }
}

pub fn exec_line(action: &ActionSpec) -> Result<String, String> {
    reject_ctl_line(&action.program, "Program")?;
    reject_ctl_line(&action.arguments, "Arguments")?;
    let mut prog = action.program.trim().to_string();
    if prog.is_empty() {
        return Err("the action needs a program".to_string());
    }
    if !Path::new(&prog).is_absolute() {
        let expanded = expand_tilde(&prog);
        reject_ctl_line(&expanded, "Program")?;
        if let Some(found) = find_in_path(&expanded) {
            prog = found.to_string_lossy().to_string();
        } else if prog.starts_with('~') {
            prog = expanded;
        }
    }
    reject_ctl_line(&prog, "Program")?;
    let args = split_shell_words(&action.arguments)
        .map_err(|e| format!("the arguments cannot be read: {e}"))?;
    let mut words = Vec::with_capacity(1 + args.len());
    words.push(quote_word(&prog));
    for a in args {
        reject_ctl_line(&a, "Arguments")?;
        words.push(quote_word(&a));
    }
    Ok(words.join(" "))
}

pub fn calendar_lines(t: &TriggerSpec) -> Result<Vec<String>, String> {
    let tm = t.time.as_deref().unwrap_or("00:00");
    let parts: Vec<&str> = tm.split(':').collect();
    let parse_hms = || -> Result<(u32, u32, u32), String> {
        let hh = parts
            .first()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| "Enter the time of day as HH:MM.".to_string())?;
        let mm = parts
            .get(1)
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| "Enter the time of day as HH:MM.".to_string())?;
        let ss = parts.get(2).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        if hh > 23 || mm > 59 || ss > 59 {
            return Err("Enter the time of day as HH:MM.".to_string());
        }
        Ok((hh, mm, ss))
    };
    match t.kind.as_str() {
        "once" => {
            let (hh, mm, ss) = parse_hms()?;
            let dstr = t.date.as_deref().unwrap_or("");
            let dp: Vec<&str> = dstr.split('-').collect();
            if dp.len() != 3 {
                return Err("Enter the date of the one-time trigger.".to_string());
            }
            let y: i32 = dp[0]
                .parse()
                .map_err(|_| "Enter the date of the one-time trigger.".to_string())?;
            let mo: u32 = dp[1]
                .parse()
                .map_err(|_| "Enter the date of the one-time trigger.".to_string())?;
            let d: u32 = dp[2]
                .parse()
                .map_err(|_| "Enter the date of the one-time trigger.".to_string())?;
            sched::build_calendar("once", hh, mm, ss, &[], &[], &[], false, Some((y, mo, d)))
        }
        "daily" => {
            let (hh, mm, ss) = parse_hms()?;
            sched::build_calendar("daily", hh, mm, ss, &[], &[], &[], false, None)
        }
        "weekly" => {
            let (hh, mm, ss) = parse_hms()?;
            sched::build_calendar("weekly", hh, mm, ss, &t.days, &[], &[], false, None)
        }
        "monthly" => {
            let (hh, mm, ss) = parse_hms()?;
            sched::build_calendar(
                "monthly",
                hh,
                mm,
                ss,
                &[],
                &t.months,
                &t.monthdays,
                t.last_day,
                None,
            )
        }
        _ => Ok(Vec::new()),
    }
}

pub fn validate_start_in(start_in: &str) -> Result<&str, String> {
    if start_in.is_empty() {
        return Ok("");
    }
    if start_in.contains('\n') || start_in.contains('\r') || start_in.contains('\0') {
        return Err("Start in folder cannot contain newlines or NUL bytes.".to_string());
    }
    if start_in.ends_with('\\') {
        return Err("Start in folder cannot end with a backslash.".to_string());
    }
    Ok(start_in)
}

pub fn check_spec(spec: &TaskSpec) -> Result<(), String> {
    reject_ctl_line(&spec.name, "Task name")?;
    reject_ctl_line(&spec.author, "Author")?;
    if spec.description.contains('\0') {
        return Err("Description cannot contain NUL bytes.".to_string());
    }
    if spec.name.trim().is_empty() {
        return Err("Enter a name for the task.".to_string());
    }
    if spec.triggers.is_empty() {
        return Err("A task needs at least one trigger.".to_string());
    }
    for t in &spec.triggers {
        reject_ctl_line(&t.kind, "Trigger kind")?;
        if let Some(ref tm) = t.time {
            reject_ctl_line(tm, "Trigger time")?;
        }
        if let Some(ref d) = t.date {
            reject_ctl_line(d, "Trigger date")?;
        }
        if !KINDS.contains(&t.kind.as_str()) {
            return Err(format!("Unknown trigger {:?}.", t.kind));
        }
        if matches!(t.kind.as_str(), "daily" | "weekly" | "monthly" | "once") {
            let tm = t.time.as_deref().unwrap_or("");
            let parts: Vec<&str> = tm.split(':').collect();
            if !(parts.len() == 2 || parts.len() == 3)
                || parts.iter().any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
                || parts[1].len() != 2
            {
                return Err("Enter the time of day as HH:MM.".to_string());
            }
            let hh: u32 = parts[0].parse().unwrap_or(99);
            let mm: u32 = parts[1].parse().unwrap_or(99);
            if hh > 23 || mm > 59 {
                return Err("Enter the time of day as HH:MM.".to_string());
            }
        }
        if t.kind == "once" {
            let d = t.date.as_deref().unwrap_or("");
            let dp: Vec<&str> = d.split('-').collect();
            if dp.len() != 3 || dp[0].len() != 4 || dp[1].len() != 2 || dp[2].len() != 2 {
                return Err("Enter the date of the one-time trigger.".to_string());
            }
        }
        calendar_lines(t)?;
    }
    if spec.actions.is_empty() {
        return Err("A task needs at least one action.".to_string());
    }
    for a in &spec.actions {
        exec_line(a)?;
        validate_start_in(&a.start_in)?;
    }
    Ok(())
}

/// Render `(timer_name, timer_text, service_name, service_text)` for an own task.
pub fn render_unit_pair(spec: &TaskSpec, slug_str: &str) -> Result<(String, String, String, String), String> {
    check_spec(spec)?;
    let (timer_name, service_name) = unit_names(slug_str);
    let json_line = serde_json::to_string(spec).map_err(|e| e.to_string())?;
    let name = esc_spec(&spec.name);

    let mut tl = vec![
        MARKER.to_string(),
        format!("{SPEC_TAG}{json_line}"),
        "[Unit]".to_string(),
        format!("Description={name}"),
        String::new(),
        "[Timer]".to_string(),
    ];

    let mut has_calendar = false;
    let mut repeat: Option<f64> = None;
    for t in &spec.triggers {
        for c in calendar_lines(t)? {
            tl.push(format!("OnCalendar={c}"));
            has_calendar = true;
        }
        if t.kind == "boot" {
            tl.push(format!("OnBootSec={}", sched::span_text(t.delay.unwrap_or(0.0))));
        }
        if t.kind == "logon" {
            tl.push(format!(
                "OnStartupSec={}",
                sched::span_text(t.delay.unwrap_or(0.0))
            ));
        }
        if let Some(r) = t.repeat {
            if r > 0.0 && repeat.is_none() {
                repeat = Some(r);
            }
        }
    }
    if let Some(r) = repeat {
        tl.push(format!("OnUnitActiveSec={}", sched::span_text(r)));
    }
    if has_calendar && spec.settings.persistent {
        tl.push("Persistent=true".to_string());
    }
    if spec.settings.random_delay > 0.0 {
        tl.push(format!(
            "RandomizedDelaySec={}",
            sched::span_text(spec.settings.random_delay)
        ));
    }
    tl.push(format!("Unit={service_name}"));
    tl.push(String::new());
    tl.push("[Install]".to_string());
    tl.push("WantedBy=timers.target".to_string());
    tl.push(String::new());

    let mut sl = vec![
        MARKER.to_string(),
        "[Unit]".to_string(),
        format!("Description={name}"),
    ];
    if spec.settings.ac_power {
        sl.push("ConditionACPower=true".to_string());
    }
    sl.push(String::new());
    sl.push("[Service]".to_string());
    sl.push("Type=oneshot".to_string());
    for a in &spec.actions {
        sl.push(format!("ExecStart={}", exec_line(a)?));
    }
    let start_in = spec
        .actions
        .iter()
        .find(|a| !a.start_in.is_empty())
        .map(|a| a.start_in.as_str())
        .unwrap_or("");
    let start_in = validate_start_in(start_in)?;
    if !start_in.is_empty() {
        sl.push(format!(
            "WorkingDirectory={}",
            expand_tilde(start_in).replace('%', "%%")
        ));
    } else {
        sl.push("WorkingDirectory=%h".to_string());
    }
    let to_str = if spec.settings.timeout > 0.0 {
        sched::span_text(spec.settings.timeout)
    } else {
        "infinity".to_string()
    };
    sl.push(format!("TimeoutStartSec={to_str}"));
    sl.push(String::new());

    Ok((timer_name, tl.join("\n"), service_name, sl.join("\n")))
}

/// Plain-wording summary of a `TriggerSpec` (mirrors `dialogs.trigger_text`).
pub fn trigger_spec_text(t: &TriggerSpec) -> String {
    let mut txt = match t.kind.as_str() {
        "daily" | "weekly" | "monthly" | "once" => match calendar_lines(t) {
            Ok(lines) => lines
                .iter()
                .map(|c| sched::calendar_text(c))
                .collect::<Vec<_>>()
                .join(" and "),
            Err(_) => t.kind.clone(),
        },
        "boot" => {
            let mut s = "At system startup".to_string();
            if let Some(d) = t.delay {
                if d > 0.0 {
                    s.push_str(&format!(" (delay {})", sched::span_words(Some(d))));
                }
            }
            s
        }
        "logon" => {
            let mut s = format!("At log on of {}", current_user_name());
            if let Some(d) = t.delay {
                if d > 0.0 {
                    s.push_str(&format!(" (delay {})", sched::span_words(Some(d))));
                }
            }
            s
        }
        other => other.to_string(),
    };
    if let Some(r) = t.repeat {
        if r > 0.0 {
            txt.push_str(&format!(
                " - After triggered, repeat every {} indefinitely.",
                sched::span_words(Some(r))
            ));
        }
    }
    txt
}

pub fn action_text(a: &ActionSpec) -> String {
    if a.arguments.trim().is_empty() {
        a.program.trim().to_string()
    } else {
        format!("{} {}", a.program.trim(), a.arguments.trim())
    }
}

/// Parse `--create` CLI options into a validated `TaskSpec` (mirrors `units.spec_from_args`).
pub fn spec_from_args(opts: &BTreeMap<String, String>) -> Result<TaskSpec, String> {
    let kind = opts
        .get("trigger")
        .cloned()
        .unwrap_or_else(|| "daily".to_string());
    let mut t = TriggerSpec {
        kind: kind.clone(),
        time: Some(
            opts.get("time")
                .cloned()
                .unwrap_or_else(|| "03:00".to_string()),
        ),
        ..Default::default()
    };
    if kind == "weekly" {
        let mut days = Vec::new();
        for raw in opts.get("days").map(String::as_str).unwrap_or("").split(',') {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let pref: String = trimmed.chars().take(3).collect();
            let cap = if let Some(first) = pref.chars().next() {
                format!("{}{}", first.to_ascii_uppercase(), pref.chars().skip(1).collect::<String>().to_ascii_lowercase())
            } else {
                String::new()
            };
            let idx = sched::DAY_ABBR
                .iter()
                .position(|&d| d == cap)
                .ok_or_else(|| format!("unknown day {cap:?} (Mon..Sun)"))?;
            days.push(idx);
        }
        t.days = days;
    } else if kind == "monthly" {
        let md = opts.get("monthdays").map(String::as_str).unwrap_or("1");
        t.monthdays = md
            .split(',')
            .filter_map(|x| x.trim().parse::<u32>().ok())
            .collect();
        t.last_day = md.to_ascii_lowercase().contains("last");
        t.months = opts
            .get("months")
            .map(String::as_str)
            .unwrap_or("")
            .split(',')
            .filter_map(|x| x.trim().parse::<u32>().ok())
            .collect();
    } else if kind == "once" {
        t.date = Some(opts.get("date").cloned().unwrap_or_default());
    } else if kind == "boot" || kind == "logon" {
        t.time = None;
        let d = opts
            .get("delay")
            .and_then(|s| sched::parse_span(s))
            .unwrap_or(0.0);
        t.delay = Some(d);
    }
    if let Some(rep) = opts.get("repeat") {
        let r = sched::parse_span(rep)
            .filter(|&v| v > 0.0)
            .ok_or_else(|| "--repeat needs a time span such as 15min".to_string())?;
        t.repeat = Some(r);
    }

    let mut st = TaskSettings::default();
    if let Some(rd) = opts.get("random-delay") {
        st.random_delay = sched::parse_span(rd).unwrap_or(0.0);
    }
    if let Some(to) = opts.get("timeout") {
        st.timeout = sched::parse_span(to).unwrap_or(0.0);
    }
    if opts.contains_key("no-persistent") {
        st.persistent = false;
    }
    if opts.contains_key("ac-power") {
        st.ac_power = true;
    }

    let spec = TaskSpec {
        name: opts.get("name").cloned().unwrap_or_default(),
        description: opts.get("description").cloned().unwrap_or_default(),
        author: opts
            .get("author")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(current_user_name),
        created: None,
        triggers: vec![t],
        actions: vec![ActionSpec {
            program: opts.get("program").cloned().unwrap_or_default(),
            arguments: opts.get("arguments").cloned().unwrap_or_default(),
            start_in: opts.get("start-in").cloned().unwrap_or_default(),
        }],
        settings: st,
        enabled: !opts.contains_key("disabled"),
    };
    check_spec(&spec)?;
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_and_read_spec_roundtrip() {
        let mut opts = BTreeMap::new();
        opts.insert("name".into(), "Nightly Backup".into());
        opts.insert("program".into(), "/usr/bin/true".into());
        opts.insert("arguments".into(), "--flag 'a b'".into());
        opts.insert("trigger".into(), "daily".into());
        opts.insert("time".into(), "03:40".into());
        opts.insert("random-delay".into(), "10min".into());
        opts.insert("timeout".into(), "2h".into());
        let spec = spec_from_args(&opts).unwrap();
        let (tname, ttext, sname, stext) = render_unit_pair(&spec, &slug(&spec.name)).unwrap();
        assert_eq!(tname, "nfua-task-nightly-backup.timer");
        assert_eq!(sname, "nfua-task-nightly-backup.service");
        assert!(ttext.contains("OnCalendar=*-*-* 03:40:00"));
        assert!(ttext.contains("Persistent=true"));
        assert!(ttext.contains("RandomizedDelaySec=10min"));
        assert!(stext.contains("TimeoutStartSec=2h"));
        assert!(stext.contains("ExecStart=/usr/bin/true --flag \"a b\""));
        let parsed = read_spec(&ttext).unwrap();
        assert_eq!(parsed.name, "Nightly Backup");
        assert_eq!(parsed.triggers.len(), 1);
    }

    #[test]
    fn merge_dropins_resets_previous_values() {
        let base = parse_unit("[Timer]\nOnCalendar=daily\nPersistent=true\n");
        let dropin = parse_raw("[Timer]\nOnCalendar=\nOnCalendar=weekly\n", true);
        let merged = merge_units(&base, &[dropin]);
        assert_eq!(
            merged["Timer"]["OnCalendar"],
            vec!["weekly".to_string()]
        );
        assert_eq!(
            merged["Timer"]["Persistent"],
            vec!["true".to_string()]
        );
    }

    #[test]
    fn non_ascii_weekly_days_are_rejected_not_panicking() {
        let mut opts = BTreeMap::new();
        opts.insert("name".into(), "Weekly".into());
        opts.insert("program".into(), "/usr/bin/true".into());
        opts.insert("trigger".into(), "weekly".into());
        for days in ["Пн", "Пн,Вт", "ñ", "Mon,Ср", "\u{1F600}"] {
            opts.insert("days".into(), days.into());
            let _ = spec_from_args(&opts); // an error is fine, a panic is not
        }
        opts.insert("days".into(), "mon,FRI".into());
        assert!(spec_from_args(&opts).is_ok());
    }

    #[test]
    fn unit_fields_reject_newlines_cr_and_nul() {
        assert_eq!(quote_word("a\nb\rc\0d"), "\"a\\nb\\rcd\"");

        for bad in ["/bin/true\nExecStart=/bin/sh", "/bin/true\r[Service]", "/bin/true\0arg"] {
            let a = ActionSpec {
                program: bad.into(),
                arguments: String::new(),
                start_in: String::new(),
            };
            assert!(exec_line(&a).is_err(), "expected program rejection for {bad:?}");

            let a_arg = ActionSpec {
                program: "/usr/bin/true".into(),
                arguments: format!("'--flag={bad}'"),
                start_in: String::new(),
            };
            assert!(exec_line(&a_arg).is_err(), "expected arg rejection for {bad:?}");

            let spec = TaskSpec {
                name: format!("Bad{bad}"),
                triggers: vec![TriggerSpec::default()],
                actions: vec![ActionSpec {
                    program: "/usr/bin/true".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            assert!(check_spec(&spec).is_err(), "expected name rejection for {bad:?}");
        }
    }
}
