//! Hotstring matcher, template expansion, window scoping, dry-run planner, and injectable executor.
//!
//! 1:1 parity with `nfua_macros/engine.py`.

use crate::gate;
use crate::guard::{self, GuardAtoms};
use crate::model::{self, MacroRule, MacroStep, Rule, Scope, SnippetRule};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt as XprotoExt, EventMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

pub const ENDCHARS: &str = " \t\n.,!?;:()[]{}/-\"'";
const MAX_CLIPBOARD_LEN: usize = 65_536;

/// Local date-time snapshot for deterministic template expansion & unit tests.
#[derive(Debug, Clone, Copy)]
pub struct LocalNow {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub weekday: u32, // 0 = Sunday .. 6 = Saturday
}

impl LocalNow {
    pub fn now() -> Self {
        // SAFETY: POSIX `time` + `localtime_r` on stack `libc::tm`.
        unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            Self {
                year: tm.tm_year + 1900,
                month: (tm.tm_mon + 1).max(1) as u32,
                day: tm.tm_mday.max(1) as u32,
                hour: tm.tm_hour.clamp(0, 23) as u32,
                minute: tm.tm_min.clamp(0, 59) as u32,
                weekday: tm.tm_wday.clamp(0, 6) as u32,
            }
        }
    }

    pub fn iso_date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn time_hm(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    pub fn datetime(&self) -> String {
        format!("{} {}", self.iso_date(), self.time_hm())
    }

    pub fn weekday_name(&self) -> &'static str {
        match self.weekday {
            0 => "Sunday",
            1 => "Monday",
            2 => "Tuesday",
            3 => "Wednesday",
            4 => "Thursday",
            5 => "Friday",
            6 => "Saturday",
            _ => "Monday",
        }
    }
}

/// Result of [`run_bounded`].
#[derive(Debug)]
pub(crate) struct BoundedOutput {
    /// Exit code (`None` = killed by a signal).
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Failure of [`run_bounded`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BoundedError {
    Spawn(String),
    TimedOut,
}

/// Read up to `max` bytes from `r`, then keep draining (and dropping) the rest so the child can
/// never block on a full pipe.
fn drain_capped<R: Read>(mut r: R, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = max.saturating_sub(out.len());
                out.extend_from_slice(&buf[..n.min(room)]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    out
}

/// Run `cmd` with stdin closed, capture at most `max_bytes` of stdout/stderr each, and kill +
/// reap it after `timeout`. Both pipes are drained on their own threads while waiting, so a
/// chatty child (more than one 64 KiB pipe buffer) can't deadlock until the timeout. The child
/// is always reaped (no zombies), also on timeout and on `try_wait` errors.
pub(crate) fn run_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_bytes: usize,
) -> Result<BoundedOutput, BoundedError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| BoundedError::Spawn(e.to_string()))?;
    let out_t = child
        .stdout
        .take()
        .map(|o| std::thread::spawn(move || drain_capped(o, max_bytes)));
    let err_t = child
        .stderr
        .take()
        .map(|e| std::thread::spawn(move || drain_capped(e, max_bytes)));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    // A grandchild that inherited the pipes could keep them open: only join the readers when
    // the child exited normally (on timeout they finish on their own once the pipes close).
    let Some(status) = status else {
        return Err(BoundedError::TimedOut);
    };
    let stdout = out_t.and_then(|t| t.join().ok()).unwrap_or_default();
    let stderr = err_t.and_then(|t| t.join().ok()).unwrap_or_default();
    Ok(BoundedOutput {
        code: status.code(),
        stdout,
        stderr,
    })
}

pub fn safe_clipboard_get() -> String {
    // Bounded: an unresponsive clipboard owner must never hang the expansion daemon.
    let mut cmd = Command::new("xclip");
    cmd.args(["-o", "-selection", "clipboard"]);
    let Ok(out) = run_bounded(&mut cmd, Duration::from_secs(2), MAX_CLIPBOARD_LEN * 4) else {
        return String::new();
    };
    if out.code != Some(0) {
        return String::new();
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.chars().take(MAX_CLIPBOARD_LEN).collect()
}

pub fn safe_clipboard_set(text: &str) -> bool {
    let Ok(mut child) = Command::new("xclip")
        .args(["-i", "-selection", "clipboard"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// Expand supported `{var}` template variables safely, preserving unknown `{foo}` untouched.
pub fn expand_template<F>(
    template: &str,
    now: Option<LocalNow>,
    mut clipboard_getter: Option<F>,
    variables: Option<&HashMap<String, String>>,
) -> String
where
    F: FnMut() -> String,
{
    if template.is_empty() {
        return String::new();
    }
    let dt = now.unwrap_or_else(LocalNow::now);
    let mut values: HashMap<&str, String> = HashMap::new();
    values.insert("date", dt.iso_date());
    values.insert("time", dt.time_hm());
    values.insert("datetime", dt.datetime());
    values.insert("iso_date", dt.iso_date());
    values.insert("weekday", dt.weekday_name().to_string());

    let mut clip_loaded = false;
    let mut clip_val = String::new();

    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(rel_end) = template[i + 1..].find('}') {
                let end = i + 1 + rel_end;
                let name = &template[i + 1..end];
                let valid_ident = !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'_');
                if valid_ident {
                    if let Some(ov) = variables.and_then(|m| m.get(name)) {
                        out.push_str(ov);
                        i = end + 1;
                        continue;
                    }
                    if name == "clipboard" {
                        if !clip_loaded {
                            clip_val = match clipboard_getter.as_mut() {
                                Some(f) => f().chars().take(MAX_CLIPBOARD_LEN).collect(),
                                None => safe_clipboard_get(),
                            };
                            clip_loaded = true;
                        }
                        out.push_str(&clip_val);
                        i = end + 1;
                        continue;
                    }
                    if let Some(val) = values.get(name) {
                        out.push_str(val);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Glob matching (`*`, `?`, `[seq]`/`[!seq]`) matching Python `fnmatch.fnmatchcase`.
pub fn fnmatch_case(text: &str, pat: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    fn rec(t: &[char], p: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            '*' => {
                let mut rest_p = &p[1..];
                while rest_p.first() == Some(&'*') {
                    rest_p = &rest_p[1..];
                }
                if rest_p.is_empty() {
                    return true;
                }
                for i in 0..=t.len() {
                    if rec(&t[i..], rest_p) {
                        return true;
                    }
                }
                false
            }
            '?' => !t.is_empty() && rec(&t[1..], &p[1..]),
            '[' => {
                if t.is_empty() {
                    return false;
                }
                if let Some(close) = p[1..].iter().position(|&c| c == ']') {
                    let inner = &p[1..1 + close];
                    let (neg, set) = if inner.first() == Some(&'!') || inner.first() == Some(&'^') {
                        (true, &inner[1..])
                    } else {
                        (false, inner)
                    };
                    let mut matched = false;
                    let mut k = 0;
                    while k < set.len() {
                        if k + 2 < set.len() && set[k + 1] == '-' {
                            if t[0] >= set[k] && t[0] <= set[k + 2] {
                                matched = true;
                            }
                            k += 3;
                        } else {
                            if t[0] == set[k] {
                                matched = true;
                            }
                            k += 1;
                        }
                    }
                    let ok = if neg { !matched } else { matched };
                    ok && rec(&t[1..], &p[2 + close..])
                } else {
                    t[0] == '[' && rec(&t[1..], &p[1..])
                }
            }
            ch => !t.is_empty() && t[0] == ch && rec(&t[1..], &p[1..]),
        }
    }
    rec(&t, &p)
}

pub fn match_patterns(patterns: &[String], text: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let mut candidates: Vec<String> = text
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let joined = candidates.join(" ");
    if !joined.is_empty() && !candidates.contains(&joined) {
        candidates.push(joined);
    }
    if candidates.is_empty() {
        candidates.push(String::new());
    }
    for pat in patterns {
        let low_pat = pat.to_lowercase();
        let is_glob = low_pat.contains('*') || low_pat.contains('?') || low_pat.contains('[');
        for cand in &candidates {
            let low_cand = cand.to_lowercase();
            if is_glob {
                if fnmatch_case(&low_cand, &low_pat) {
                    return true;
                }
            } else if low_cand.contains(&low_pat) {
                return true;
            }
        }
    }
    false
}

/// Return `true` if `(wm_class, title)` satisfies `scope`.
pub fn scope_matches(scope: &Scope, wm_class: &str, title: &str) -> bool {
    match scope.mode.as_str() {
        "global" => true,
        "include" => {
            match_patterns(&scope.wm_class, wm_class) || match_patterns(&scope.title, title)
        }
        "exclude" => {
            !(match_patterns(&scope.wm_class, wm_class) || match_patterns(&scope.title, title))
        }
        _ => true,
    }
}

/// Return `(expanded_text, next_rotate_index)` for a snippet rule.
pub fn select_snippet_text<F>(
    rule: &SnippetRule,
    now: Option<LocalNow>,
    clipboard_getter: Option<F>,
    variables: Option<&HashMap<String, String>>,
) -> (String, Option<usize>)
where
    F: FnMut() -> String,
{
    let (raw, nxt) = if rule.expansion_mode == "rotate" && !rule.phrases.is_empty() {
        let idx = rule.rotate_index % rule.phrases.len();
        (rule.phrases[idx].as_str(), Some((idx + 1) % rule.phrases.len()))
    } else {
        (rule.template.as_str(), None)
    };
    (expand_template(raw, now, clipboard_getter, variables), nxt)
}

#[derive(Debug, Clone)]
pub struct HotstringMatch {
    pub rule: SnippetRule,
    pub endchar: String,
    #[allow(dead_code)]
    pub backspaces: usize,
}

/// Bounded ring-buffer matcher for text expansion snippets.
#[derive(Debug, Clone)]
pub struct HotstringMatcher {
    buf: VecDeque<char>,
    maxlen: usize,
    snippets: Vec<SnippetRule>,
}

impl HotstringMatcher {
    pub fn new(rules: &[Rule], maxlen: usize) -> Self {
        let mut m = Self {
            buf: VecDeque::with_capacity(maxlen),
            maxlen: maxlen.max(16),
            snippets: Vec::new(),
        };
        m.set_rules(rules);
        m
    }

    pub fn set_rules(&mut self, rules: &[Rule]) {
        let mut snips: Vec<SnippetRule> = rules
            .iter()
            .filter_map(|r| match r {
                Rule::Snippet(s) if s.enabled => Some(s.clone()),
                _ => None,
            })
            .collect();
        snips.sort_by(|a, b| {
            b.trigger
                .chars()
                .count()
                .cmp(&a.trigger.chars().count())
                .then_with(|| a.id.cmp(&b.id))
        });
        self.snippets = snips;
    }

    pub fn buffer_text(&self) -> String {
        self.buf.iter().collect()
    }

    pub fn reset(&mut self) {
        for slot in &mut self.buf {
            // SAFETY: volatile write ensures sensitive keystrokes are zeroed before clearing.
            unsafe {
                std::ptr::write_volatile(slot, '\0');
            }
        }
        self.buf.clear();
    }

    pub fn feed_backspace(&mut self) {
        self.buf.pop_back();
    }

    fn find_match(
        &self,
        text: &str,
        boundary: &str,
        wm_class: &str,
        title: &str,
        check_scope: bool,
    ) -> Option<SnippetRule> {
        let text_chars: Vec<char> = text.chars().collect();
        for rule in &self.snippets {
            if rule.boundary != boundary {
                continue;
            }
            let trig_len = rule.trigger.chars().count();
            if trig_len == 0 || text_chars.len() < trig_len {
                continue;
            }
            let tail: String = text_chars[text_chars.len() - trig_len..].iter().collect();
            let ok = if rule.case_sensitive {
                tail == rule.trigger
            } else {
                tail.to_lowercase() == rule.trigger.to_lowercase()
            };
            if !ok {
                continue;
            }
            if check_scope && !scope_matches(&rule.scope, wm_class, title) {
                continue;
            }
            return Some(rule.clone());
        }
        None
    }

    /// Feed one typed character `ch` and return `Some(HotstringMatch)` if triggered.
    pub fn feed_char(
        &mut self,
        ch: char,
        wm_class: &str,
        title: &str,
        check_scope: bool,
    ) -> Option<HotstringMatch> {
        // 1. Check endchar-delimited rules BEFORE appending the endchar itself.
        if ENDCHARS.contains(ch) {
            let before = self.buffer_text();
            if let Some(rule) = self.find_match(&before, "endchar", wm_class, title, check_scope) {
                self.reset();
                let bs = if rule.delete_trigger {
                    rule.trigger.chars().count() + 1
                } else {
                    0
                };
                return Some(HotstringMatch {
                    rule,
                    endchar: ch.to_string(),
                    backspaces: bs,
                });
            }
        }

        // 2. Append character and check immediate rules.
        if self.buf.len() >= self.maxlen {
            self.buf.pop_front();
        }
        self.buf.push_back(ch);
        let current = self.buffer_text();
        if let Some(rule) = self.find_match(&current, "immediate", wm_class, title, check_scope) {
            self.reset();
            let bs = if rule.delete_trigger {
                rule.trigger.chars().count()
            } else {
                0
            };
            return Some(HotstringMatch {
                rule,
                endchar: String::new(),
                backspaces: bs,
            });
        }
        None
    }
}

/// Build a dry-run execution plan JSON dict for a single rule without modifying anything.
pub fn plan_rule(
    rule: &Rule,
    wm_class: &str,
    title: &str,
    now: Option<LocalNow>,
    clipboard_text: &str,
    endchar: &str,
) -> Value {
    let scoped = scope_matches(rule.scope(), wm_class, title);
    let mut vars = HashMap::new();
    vars.insert("clipboard".to_string(), clipboard_text.to_string());
    let clip_owned = clipboard_text.to_string();

    match rule {
        Rule::Snippet(s) => {
            let (expanded, nxt) = select_snippet_text(
                s,
                now,
                Some(|| clip_owned.clone()),
                Some(&vars),
            );
            let ec = if s.boundary == "endchar" && !endchar.is_empty() {
                endchar.to_string()
            } else if s.boundary == "endchar" {
                " ".to_string()
            } else {
                String::new()
            };
            let bs = if s.delete_trigger {
                s.trigger.chars().count() + usize::from(!ec.is_empty())
            } else {
                0
            };
            let final_text = if s.delete_trigger {
                format!("{expanded}{ec}")
            } else {
                expanded.clone()
            };
            let mut actions = Vec::new();
            if bs > 0 {
                actions.push(json!({"op": "backspace", "count": bs}));
            }
            actions.push(json!({"op": s.send_mode, "text": final_text}));
            json!({
                "matched": true,
                "kind": "snippet",
                "rule_id": s.id,
                "rule_name": s.name,
                "enabled": s.enabled,
                "trigger": s.trigger,
                "boundary": s.boundary,
                "scope_matched": scoped,
                "backspaces": bs,
                "endchar": ec,
                "expanded_text": expanded,
                "final_text": final_text,
                "next_rotate_index": nxt,
                "actions": actions,
                "reason": if scoped { "" } else { "active window does not match rule scope" },
            })
        }
        Rule::Macro(m) => {
            let mut actions = Vec::new();
            for step in &m.steps {
                match step {
                    MacroStep::Paste { text } => {
                        let txt = expand_template(
                            text,
                            now,
                            Some(|| clip_owned.clone()),
                            Some(&vars),
                        );
                        actions.push(json!({"op": "paste", "text": txt}));
                    }
                    MacroStep::Key { combo } => {
                        actions.push(json!({"op": "key", "combo": combo}));
                    }
                    MacroStep::Delay { ms } => {
                        actions.push(json!({"op": "delay", "ms": ms}));
                    }
                    MacroStep::FocusOrLaunch {
                        wm_class,
                        title,
                        command,
                    } => {
                        let argv = if command.is_empty() {
                            Vec::new()
                        } else {
                            model::shlex_split(command).unwrap_or_default()
                        };
                        actions.push(json!({
                            "op": "focus_or_launch",
                            "wm_class": wm_class,
                            "title": title,
                            "argv": argv,
                        }));
                    }
                    MacroStep::Run {
                        command,
                        to_clipboard,
                        timeout_s,
                    } => {
                        let argv = model::shlex_split(command).unwrap_or_default();
                        actions.push(json!({
                            "op": "run",
                            "argv": argv,
                            "to_clipboard": to_clipboard,
                            "timeout_s": timeout_s,
                        }));
                    }
                }
            }
            json!({
                "matched": true,
                "kind": "macro",
                "rule_id": m.id,
                "rule_name": m.name,
                "enabled": m.enabled,
                "hotkey": m.hotkey,
                "scope_matched": scoped,
                "actions": actions,
                "reason": if scoped { "" } else { "active window does not match rule scope" },
            })
        }
    }
}

/// Simulate `query` (a hotkey string or typed text) against `rules` without executing.
pub fn plan_trigger(
    rules: &[Rule],
    query: &str,
    wm_class: &str,
    title: &str,
    now: Option<LocalNow>,
    clipboard_text: &str,
) -> Value {
    // 1. Check macro hotkey match first
    if let Ok(q_ident) = model::combo_identity(query) {
        for rule in rules {
            if let Rule::Macro(m) = rule {
                if !m.enabled {
                    continue;
                }
                if let Ok(m_ident) = model::combo_identity(&m.hotkey) {
                    if m_ident == q_ident {
                        return plan_rule(rule, wm_class, title, now, clipboard_text, "");
                    }
                }
            }
        }
    }

    // 2. Simulate typing query into HotstringMatcher
    let mut matcher = HotstringMatcher::new(rules, 128);
    let mut matched: Option<HotstringMatch> = None;
    for ch in query.chars() {
        if let Some(m) = matcher.feed_char(ch, wm_class, title, false) {
            matched = Some(m);
            break;
        }
    }
    if matched.is_none() && !query.is_empty() {
        if let Some(m) = matcher.feed_char(' ', wm_class, title, false) {
            matched = Some(m);
        }
    }

    if let Some(m) = matched {
        let r = Rule::Snippet(m.rule);
        return plan_rule(&r, wm_class, title, now, clipboard_text, &m.endchar);
    }

    json!({
        "query": query,
        "matched": false,
        "kind": Value::Null,
        "rule_id": Value::Null,
        "rule_name": Value::Null,
        "scope_matched": false,
        "actions": [],
        "reason": format!("no enabled snippet or macro matched query '{query}'"),
    })
}

/// Execution backend abstraction (injectable for pure unit tests, XTest/X11 in production).
pub trait ExecBackend {
    fn paste_key(&mut self);
    fn type_text(&mut self, text: &str);
    fn send_key_combo(&mut self, combo: &str);
    fn send_backspaces(&mut self, count: usize);
    fn sleep(&mut self, dur: Duration);
    fn clipboard_get(&mut self) -> String;
    fn clipboard_set(&mut self, text: &str);
    fn focus_or_launch(&mut self, wm_class: &str, title: &str, command: &str) -> bool;
    fn run_command(&mut self, command: &str, timeout_s: f64) -> (i32, String);
    fn on_rotate(&mut self, _rule_id: &str, _next_index: usize) {}
}

/// Injectable step & snippet executor matching `MacroExecutor`.
pub struct MacroExecutor<B: ExecBackend> {
    pub restore_clipboard: bool,
    pub backend: B,
}

impl<B: ExecBackend> MacroExecutor<B> {
    pub fn new(backend: B, restore_clipboard: bool) -> Self {
        Self {
            restore_clipboard,
            backend,
        }
    }

    fn paste_text(&mut self, text: &str) {
        let prev = if self.restore_clipboard {
            Some(self.backend.clipboard_get())
        } else {
            None
        };
        self.backend.clipboard_set(text);
        self.backend.sleep(Duration::from_millis(20));
        self.backend.paste_key();
        if let Some(old) = prev {
            self.backend.sleep(Duration::from_millis(80));
            self.backend.clipboard_set(&old);
        }
    }

    pub fn execute_snippet(
        &mut self,
        rule: &mut SnippetRule,
        endchar: &str,
        now: Option<LocalNow>,
    ) -> String {
        let clip_now = self.backend.clipboard_get();
        let (expanded, nxt) = select_snippet_text(rule, now, Some(|| clip_now.clone()), None);
        let out_text = if rule.delete_trigger {
            let bs = rule.trigger.chars().count() + usize::from(!endchar.is_empty());
            if bs > 0 {
                self.backend.send_backspaces(bs);
            }
            format!("{expanded}{endchar}")
        } else {
            expanded
        };

        if rule.send_mode == "type" {
            self.backend.type_text(&out_text);
        } else {
            self.paste_text(&out_text);
        }

        if let Some(next_idx) = nxt {
            rule.rotate_index = next_idx;
            self.backend.on_rotate(&rule.id, next_idx);
        }
        out_text
    }

    pub fn execute_macro(&mut self, rule: &MacroRule, now: Option<LocalNow>) -> Vec<Value> {
        let mut results = Vec::new();
        for step in &rule.steps {
            match step {
                MacroStep::Paste { text } => {
                    let clip_now = self.backend.clipboard_get();
                    let txt = expand_template(text, now, Some(|| clip_now.clone()), None);
                    self.paste_text(&txt);
                    results.push(json!({"type": "paste", "text": txt}));
                }
                MacroStep::Key { combo } => {
                    self.backend.send_key_combo(combo);
                    results.push(json!({"type": "key", "combo": combo}));
                }
                MacroStep::Delay { ms } => {
                    let clamped = model::clamp_delay(*ms as i64).unwrap_or(model::DELAY_MIN_MS);
                    self.backend.sleep(Duration::from_millis(clamped as u64));
                    results.push(json!({"type": "delay", "ms": clamped}));
                }
                MacroStep::FocusOrLaunch {
                    wm_class,
                    title,
                    command,
                } => {
                    let ok = self.backend.focus_or_launch(wm_class, title, command);
                    results.push(json!({"type": "focus_or_launch", "ok": ok}));
                }
                MacroStep::Run {
                    command,
                    to_clipboard,
                    timeout_s,
                } => {
                    let (rc, stdout) = self.backend.run_command(command, *timeout_s);
                    if *to_clipboard && !stdout.is_empty() {
                        let cleaned = if stdout.ends_with('\n')
                            && stdout.matches('\n').count() == 1
                        {
                            stdout.trim_end_matches('\n')
                        } else {
                            stdout.as_str()
                        };
                        self.backend.clipboard_set(cleaned);
                    }
                    results.push(json!({"type": "run", "returncode": rc, "stdout": stdout}));
                }
            }
        }
        results
    }
}

/// Callback invoked when a rotating snippet advances `(rule_id, next_index)`.
pub type RotateCallback = Box<dyn FnMut(&str, usize)>;

/// Real X11/XTest execution backend used by the resident watcher daemon.
pub struct X11ExecBackend {
    pub display: Option<String>,
    pub on_rotate_cb: Option<RotateCallback>,
}

impl X11ExecBackend {
    pub fn new(display: Option<String>, on_rotate_cb: Option<RotateCallback>) -> Self {
        Self {
            display,
            on_rotate_cb,
        }
    }

    fn connect(&self) -> Option<(RustConnection, usize)> {
        if gate::require_write(None, true).is_err() {
            return None;
        }
        RustConnection::connect(self.display.as_deref()).ok()
    }

    fn keysym_for_name(name: &str) -> Option<u32> {
        let mut chars = name.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            let cp = ch as u32;
            if (0x20..=0x7e).contains(&cp) {
                return Some(cp);
            }
            return Some(0x0100_0000 | cp);
        }
        match name {
            "BackSpace" => Some(0xff08),
            "Tab" => Some(0xff09),
            "Return" => Some(0xff0d),
            "Pause" => Some(0xff13),
            "Scroll_Lock" => Some(0xff14),
            "Escape" => Some(0xff1b),
            "Delete" => Some(0xffff),
            "Home" => Some(0xff50),
            "Left" => Some(0xff51),
            "Up" => Some(0xff52),
            "Right" => Some(0xff53),
            "Down" => Some(0xff54),
            "Prior" => Some(0xff55),
            "Next" => Some(0xff56),
            "End" => Some(0xff57),
            "Print" => Some(0xff61),
            "Insert" => Some(0xff63),
            "Menu" => Some(0xff67),
            "Num_Lock" => Some(0xff7f),
            "Caps_Lock" => Some(0xffe5),
            "Control_L" => Some(0xffe3),
            "Shift_L" => Some(0xffe1),
            "Alt_L" => Some(0xffe9),
            "Super_L" => Some(0xffeb),
            "space" => Some(0x0020),
            "minus" => Some(0x002d),
            "equal" => Some(0x003d),
            "plus" => Some(0x002b),
            "comma" => Some(0x002c),
            "period" => Some(0x002e),
            "slash" => Some(0x002f),
            "backslash" => Some(0x005c),
            "semicolon" => Some(0x003b),
            "apostrophe" => Some(0x0027),
            "bracketleft" => Some(0x005b),
            "bracketright" => Some(0x005d),
            "grave" => Some(0x0060),
            _ => {
                if model::is_fn_key(name) {
                    let n: u32 = name[1..].parse().ok()?;
                    Some(0xffbd + n)
                } else {
                    None
                }
            }
        }
    }

    fn find_keycode(conn: &RustConnection, target_ks: u32) -> Option<(u8, bool)> {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = conn.get_keyboard_mapping(min_kc, count).ok()?.reply().ok()?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        // Prefer unshifted (level 0) match first, then shifted (level 1).
        for want_shift in [false, true] {
            let lv = usize::from(want_shift);
            if lv >= per {
                continue;
            }
            for i in 0..(count as usize) {
                let row = i * per;
                if row + lv < reply.keysyms.len() && reply.keysyms[row + lv] == target_ks {
                    return Some((min_kc.saturating_add(i as u8), want_shift));
                }
            }
        }
        None
    }

    fn release_common_mods(conn: &RustConnection) {
        let mod_syms = [
            0xffe1, 0xffe2, // Shift L/R
            0xffe3, 0xffe4, // Ctrl L/R
            0xffe9, 0xffea, // Alt L/R
            0xffeb, 0xffec, // Super L/R
        ];
        for ks in mod_syms {
            if let Some((kc, _)) = Self::find_keycode(conn, ks) {
                let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
            }
        }
        let _ = conn.flush();
    }
}

impl ExecBackend for X11ExecBackend {
    fn paste_key(&mut self) {
        self.send_key_combo("Ctrl+V");
    }

    fn type_text(&mut self, text: &str) {
        let Some((conn, _)) = self.connect() else {
            return;
        };
        Self::release_common_mods(&conn);
        let shift_kc = Self::find_keycode(&conn, 0xffe1).map(|(kc, _)| kc);
        for ch in text.chars() {
            let ks = match ch {
                '\n' => 0xff0d,
                '\t' => 0xff09,
                c if (c as u32) >= 0x20 && (c as u32) <= 0x7e => c as u32,
                c => 0x0100_0000 | (c as u32),
            };
            if let Some((kc, needs_shift)) = Self::find_keycode(&conn, ks) {
                if needs_shift {
                    if let Some(skc) = shift_kc {
                        let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, skc, 0, x11rb::NONE, 0, 0, 0);
                    }
                }
                let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
                let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
                if needs_shift {
                    if let Some(skc) = shift_kc {
                        let _ =
                            conn.xtest_fake_input(KEY_RELEASE_EVENT, skc, 0, x11rb::NONE, 0, 0, 0);
                    }
                }
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(4));
            }
        }
    }

    fn send_key_combo(&mut self, combo: &str) {
        let Ok((mods, keysym)) = model::parse_combo(combo, false) else {
            return;
        };
        let Some((conn, _)) = self.connect() else {
            return;
        };
        let Some(ks) = Self::keysym_for_name(&keysym) else {
            return;
        };
        let Some((key_kc, _)) = Self::find_keycode(&conn, ks) else {
            return;
        };
        Self::release_common_mods(&conn);
        let mut mod_kcs = Vec::new();
        for m in model::MODS {
            if mods.contains(*m) {
                let m_ks = match *m {
                    "ctrl" => 0xffe3,
                    "shift" => 0xffe1,
                    "alt" => 0xffe9,
                    "super" => 0xffeb,
                    _ => continue,
                };
                if let Some((mkc, _)) = Self::find_keycode(&conn, m_ks) {
                    mod_kcs.push(mkc);
                }
            }
        }
        for &mkc in &mod_kcs {
            let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, mkc, 0, x11rb::NONE, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(8));
        }
        let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, key_kc, 0, x11rb::NONE, 0, 0, 0);
        let _ = conn.flush();
        std::thread::sleep(Duration::from_millis(8));
        let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, key_kc, 0, x11rb::NONE, 0, 0, 0);
        let _ = conn.flush();
        for &mkc in mod_kcs.iter().rev() {
            std::thread::sleep(Duration::from_millis(8));
            let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, mkc, 0, x11rb::NONE, 0, 0, 0);
            let _ = conn.flush();
        }
    }

    fn send_backspaces(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let Some((conn, _)) = self.connect() else {
            return;
        };
        Self::release_common_mods(&conn);
        let Some((kc, _)) = Self::find_keycode(&conn, 0xff08) else {
            return;
        };
        for _ in 0..count {
            let _ = conn.xtest_fake_input(KEY_PRESS_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(4));
            let _ = conn.xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    fn sleep(&mut self, dur: Duration) {
        std::thread::sleep(dur);
    }

    fn clipboard_get(&mut self) -> String {
        safe_clipboard_get()
    }

    fn clipboard_set(&mut self, text: &str) {
        let _ = safe_clipboard_set(text);
    }

    fn focus_or_launch(&mut self, wm_class: &str, title: &str, command: &str) -> bool {
        if !wm_class.is_empty() || !title.is_empty() {
            if let Some((conn, screen_num)) = self.connect() {
                let root = conn.setup().roots[screen_num].root;
                if let Ok(atoms) = GuardAtoms::intern(&conn) {
                    let clients = guard::read_cardinals(&conn, root, atoms.net_client_list);
                    let cls_pats = if wm_class.is_empty() {
                        Vec::new()
                    } else {
                        vec![wm_class.to_string()]
                    };
                    let ttl_pats = if title.is_empty() {
                        Vec::new()
                    } else {
                        vec![title.to_string()]
                    };
                    for xid in clients {
                        let wcls = guard::read_text_prop(&conn, xid, atoms.wm_class);
                        let mut wtitle = guard::read_text_prop(&conn, xid, atoms.net_wm_name);
                        if wtitle.is_empty() {
                            wtitle = guard::read_text_prop(&conn, xid, atoms.wm_name);
                        }
                        let cls_ok = cls_pats.is_empty() || match_patterns(&cls_pats, &wcls);
                        let ttl_ok = ttl_pats.is_empty() || match_patterns(&ttl_pats, &wtitle);
                        if cls_ok && ttl_ok {
                            let ev = ClientMessageEvent::new(
                                32,
                                xid,
                                atoms.net_active_window,
                                [1u32, 0, 0, 0, 0],
                            );
                            let _ = conn.send_event(
                                false,
                                root,
                                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                                ev,
                            );
                            let _ = conn.flush();
                            return true;
                        }
                    }
                }
            }
        }
        if !command.is_empty() {
            if let Ok(argv) = model::shlex_split(command) {
                if let Some((prog, args)) = argv.split_first() {
                    let mut cmd = Command::new(prog);
                    cmd.args(args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    if nfua_common_rs::paths::spawn_reaped(&mut cmd).is_ok() {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn run_command(&mut self, command: &str, timeout_s: f64) -> (i32, String) {
        let Ok(argv) = model::shlex_split(command) else {
            return (1, String::new());
        };
        let Some((prog, args)) = argv.split_first() else {
            return (1, String::new());
        };
        let mut cmd = Command::new(prog);
        cmd.args(args);
        let secs = if timeout_s.is_finite() {
            timeout_s.clamp(0.5, 30.0)
        } else {
            5.0
        };
        match run_bounded(&mut cmd, Duration::from_secs_f64(secs), MAX_CLIPBOARD_LEN * 4) {
            Ok(out) => (
                out.code.unwrap_or(1),
                String::from_utf8_lossy(&out.stdout).into_owned(),
            ),
            Err(BoundedError::TimedOut) => (124, String::new()),
            Err(BoundedError::Spawn(_)) => (1, String::new()),
        }
    }

    fn on_rotate(&mut self, rule_id: &str, next_index: usize) {
        if let Some(cb) = self.on_rotate_cb.as_mut() {
            cb(rule_id, next_index);
        }
    }
}

#[cfg(test)]
mod bounded_run_tests {
    use super::*;

    #[test]
    fn chatty_child_does_not_deadlock_on_a_full_pipe() {
        // Regression: stdout was only read after exit, so >64 KiB of output blocked the child
        // until the timeout killed it and every byte was lost.
        let mut cmd = Command::new("head");
        cmd.args(["-c", "300000", "/dev/zero"]);
        let t0 = Instant::now();
        let out = run_bounded(&mut cmd, Duration::from_secs(10), 1000).expect("head runs");
        assert_eq!(out.code, Some(0));
        assert_eq!(out.stdout.len(), 1000, "output is capped");
        assert!(t0.elapsed() < Duration::from_secs(5), "no pipe deadlock");
    }

    #[test]
    fn hung_child_is_killed_and_reaped_at_the_deadline() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let t0 = Instant::now();
        let res = run_bounded(&mut cmd, Duration::from_millis(150), 1024);
        assert_eq!(res.unwrap_err(), BoundedError::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn missing_program_is_a_spawn_error_not_a_panic() {
        let mut cmd = Command::new("/nonexistent/nfua-macros-test-binary");
        assert!(matches!(
            run_bounded(&mut cmd, Duration::from_secs(1), 16),
            Err(BoundedError::Spawn(_))
        ));
    }

    #[test]
    fn run_step_survives_non_finite_timeouts_and_bad_commands() {
        let mut be = X11ExecBackend::new(None, None);
        // NaN / infinite timeouts used to reach Duration::from_secs_f64 (panic on NaN).
        assert_eq!(be.run_command("true", f64::NAN).0, 0);
        assert_eq!(be.run_command("true", f64::INFINITY).0, 0);
        let (rc, out) = be.run_command("echo hi", 2.0);
        assert_eq!((rc, out.as_str()), (0, "hi\n"));
        assert_eq!(be.run_command("", 1.0).0, 1);
        assert_eq!(be.run_command("'unterminated", 1.0).0, 1);
        assert_eq!(be.run_command("/nonexistent/prog", 1.0).0, 1);
    }
}
