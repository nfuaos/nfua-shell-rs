//! Persistent notification history matching `nfua-actioncenter/store.py`.
//!
//! Stored at `~/.local/share/nfua/actioncenter/history.json` (mode 0700 dir, 0600 file),
//! atomic writes, `MAX_ENTRIES = 300`, undo trash batch, snooze reminders, HTML markup
//! stripping (`plain()`), URL extraction (`links()`), and app grouping.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

pub const MAX_ENTRIES: usize = 300;
pub const MAX_APP_CHARS: usize = 128;
pub const MAX_ICON_CHARS: usize = 512;
pub const MAX_SUMMARY_CHARS: usize = 500;
pub const MAX_BODY_CHARS: usize = 4000;
pub const MAX_ACTIONS: usize = 8;
pub const MAX_ACTION_CHARS: usize = 128;

fn is_unsafe_display_char(c: char, allow_newline: bool) -> bool {
    // Strip NUL, C0 controls (except \n/\t when allowed), DEL, C1 controls, and Unicode BiDi
    // override/isolate characters that spoof notification text direction.
    if c == '\0' {
        return true;
    }
    if c.is_control() {
        if allow_newline && (c == '\n' || c == '\t') {
            return false;
        }
        return true;
    }
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

pub fn trim_clean(s: &str, max_chars: usize, strip_outer_ws: bool) -> String {
    let base = if strip_outer_ws { s.trim() } else { s };
    let allow_nl = !strip_outer_ws;
    base.chars()
        .filter(|c| !is_unsafe_display_char(*c, allow_nl))
        .take(max_chars)
        .collect()
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn data_dir() -> PathBuf {
    if let Ok(p) = env::var("NFUA_AC_DATA") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::app_dir(XdgKind::Data, "actioncenter")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join("actioncenter"))
}

/// Strip HTML tags and decode common HTML entities into plain text (matching `store.plain()`).
pub fn plain(text: &str, markup: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let slice: String = text.chars().take(20_000).collect();
    let mut s = if markup && (slice.contains('<') || slice.contains('&')) {
        let with_br = replace_br_tags(&slice);
        let no_tags = strip_tags(&with_br);
        unescape_html(&no_tags)
    } else {
        slice
    };
    s.retain(|c| !is_unsafe_display_char(c, true));
    s.trim().to_string()
}

fn replace_br_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end_rel) = s[i..].find('>') {
                let tag = s[i + 1..i + end_rel].trim().trim_end_matches('/').trim();
                let lower = tag.to_ascii_lowercase();
                if lower == "br" || lower == "p" || lower == "/p" {
                    out.push('\n');
                    i += end_rel + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn unescape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi) = s[i..].find(';') {
                if semi <= 12 {
                    let ent = &s[i + 1..i + semi];
                    let rep = match ent {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "nbsp" => Some(' '),
                        _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                            u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                        }
                        _ if ent.starts_with('#') => {
                            ent[1..].parse::<u32>().ok().and_then(char::from_u32)
                        }
                        _ => None,
                    };
                    if let Some(c) = rep {
                        out.push(c);
                        i += semi + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extract up to 5 `http(s)://` URLs from `<a href>` and bare links (matching `store.links()`).
pub fn links(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    let slice: String = raw.chars().take(20_000).collect();
    let mut out = Vec::new();
    let mut push_url = |cand: &str| {
        let u = unescape_html(cand);
        let u = u.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        if (u.starts_with("http://") || u.starts_with("https://"))
            && u.len() < 2048
            && !out.iter().any(|x| x == u)
            && out.len() < 5
        {
            out.push(u.to_string());
        }
    };

    // 1. <a href="...">
    let lower = slice.to_ascii_lowercase();
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find("href=") {
        let start = idx + pos + 5;
        let rest = &slice[start..];
        if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
            if let Some(end) = rest[1..].find(q) {
                push_url(&rest[1..1 + end]);
                idx = start + 1 + end + 1;
                continue;
            }
        }
        idx = start;
    }

    // 2. Bare URLs in tag-stripped text
    let plain_txt = unescape_html(&strip_tags(&slice));
    for tok in plain_txt.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'')) {
        if tok.starts_with("http://") || tok.starts_with("https://") {
            push_url(tok);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub uid: u64,
    pub nid: u32,
    pub owner: String,
    pub key: String,
    pub app: String,
    pub desktop: String,
    pub icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<(String, String)>,
    pub time: f64,
    pub image: String,
    pub image_icon: String,
    pub urgency: u8,
    pub pid: u32,
    pub resident: bool,
    pub snooze_until: f64,
    pub reminded: bool,
    pub value: Option<i32>,
    pub links: Vec<String>,
}

impl Entry {
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("uid".into(), json!(self.uid));
        obj.insert("nid".into(), json!(self.nid));
        obj.insert("owner".into(), json!(self.owner));
        obj.insert("key".into(), json!(self.key));
        obj.insert("app".into(), json!(self.app));
        obj.insert("desktop".into(), json!(self.desktop));
        obj.insert("icon".into(), json!(self.icon));
        obj.insert("summary".into(), json!(self.summary));
        obj.insert("body".into(), json!(self.body));
        let acts: Vec<Value> = self.actions.iter().map(|(k, l)| json!([k, l])).collect();
        obj.insert("actions".into(), Value::Array(acts));
        obj.insert("time".into(), json!(self.time));
        obj.insert("image".into(), json!(self.image));
        obj.insert("image_icon".into(), json!(self.image_icon));
        obj.insert("urgency".into(), json!(self.urgency));
        obj.insert("pid".into(), json!(self.pid));
        obj.insert("resident".into(), json!(self.resident));
        obj.insert("snooze_until".into(), json!(self.snooze_until));
        if self.reminded {
            obj.insert("reminded".into(), json!(true));
        }
        obj.insert(
            "value".into(),
            self.value.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        obj.insert("links".into(), json!(self.links));
        Value::Object(obj)
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let uid = obj.get("uid")?.as_u64()?;
        let get_s = |k: &str, max_c: usize, trim_ws: bool| {
            let raw = obj.get(k).and_then(|x| x.as_str()).unwrap_or("");
            trim_clean(raw, max_c, trim_ws)
        };
        let app = get_s("app", MAX_APP_CHARS, true);
        let mut key = get_s("key", MAX_APP_CHARS, true);
        if key.is_empty() {
            key = if app.is_empty() {
                "Notifications".into()
            } else {
                app.clone()
            };
        }
        let mut image = get_s("image", MAX_APP_CHARS, true);
        if image.contains('/') || image.starts_with('.') {
            image.clear();
        }
        let actions = obj
            .get("actions")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let a = item.as_array()?;
                        if a.len() == 2 {
                            let k = trim_clean(a[0].as_str()?, MAX_ACTION_CHARS, true);
                            let lbl = trim_clean(a[1].as_str()?, MAX_ACTION_CHARS, true);
                            if k.is_empty() {
                                None
                            } else {
                                Some((k, lbl))
                            }
                        } else {
                            None
                        }
                    })
                    .take(MAX_ACTIONS)
                    .collect()
            })
            .unwrap_or_default();
        let links = obj
            .get("links")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    // Links are handed to `xdg-open`: a hand-edited or corrupt
                    // history must not smuggle in `file://`, option-like `-x`
                    // or other schemes that `links()` would never produce.
                    .filter(|u| {
                        (u.starts_with("http://") || u.starts_with("https://"))
                            && u.len() < 2048
                            && !u.chars().any(char::is_whitespace)
                    })
                    .map(String::from)
                    .take(5)
                    .collect()
            })
            .unwrap_or_default();
        let value = obj
            .get("value")
            .and_then(|x| x.as_i64())
            .map(|n| n.clamp(0, 100) as i32);

        Some(Self {
            uid,
            nid: obj.get("nid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
            owner: get_s("owner", MAX_APP_CHARS, true),
            key,
            app,
            desktop: get_s("desktop", MAX_APP_CHARS, true),
            icon: get_s("icon", MAX_ICON_CHARS, true),
            summary: get_s("summary", MAX_SUMMARY_CHARS, false),
            body: get_s("body", MAX_BODY_CHARS, false),
            actions,
            time: obj.get("time").and_then(|x| x.as_f64()).unwrap_or(0.0),
            image,
            image_icon: get_s("image_icon", MAX_ICON_CHARS, true),
            urgency: obj.get("urgency").and_then(|x| x.as_u64()).unwrap_or(1) as u8,
            pid: obj.get("pid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
            resident: obj.get("resident").and_then(|x| x.as_bool()).unwrap_or(false),
            snooze_until: obj.get("snooze_until").and_then(|x| x.as_f64()).unwrap_or(0.0),
            reminded: obj.get("reminded").and_then(|x| x.as_bool()).unwrap_or(false),
            value,
            links,
        })
    }

    pub fn non_default_buttons(&self) -> Vec<(String, String)> {
        self.actions
            .iter()
            .filter(|(k, l)| k != "default" && !l.is_empty())
            .take(3)
            .cloned()
            .collect()
    }
}

pub struct Store {
    pub path: PathBuf,
    pub file: PathBuf,
    pub img_dir: PathBuf,
    pub entries: Vec<Entry>, // oldest first
    pub next_uid: u64,
    pub dirty: bool,
    pub trash: Vec<Entry>,
}

impl Store {
    pub fn new(dir: Option<PathBuf>) -> Self {
        let path = dir.unwrap_or_else(data_dir);
        let file = path.join("history.json");
        let img_dir = path.join("img");
        Self {
            path,
            file,
            img_dir,
            entries: Vec::new(),
            next_uid: 1,
            dirty: false,
            trash: Vec::new(),
        }
    }

    pub fn load(&mut self) {
        let _ = fs::create_dir_all(&self.img_dir);
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&self.img_dir, fs::Permissions::from_mode(0o700));
        if let Ok(txt) = fs::read_to_string(&self.file) {
            if let Ok(data) = serde_json::from_str::<Value>(&txt) {
                if let Some(arr) = data.get("entries").and_then(|x| x.as_array()) {
                    let mut ents: Vec<Entry> = arr.iter().filter_map(Entry::from_json).collect();
                    if ents.len() > MAX_ENTRIES {
                        let drop_n = ents.len() - MAX_ENTRIES;
                        ents.drain(0..drop_n);
                    }
                    let max_uid = ents.iter().map(|e| e.uid.saturating_add(1)).max().unwrap_or(1);
                    let disk_next = data.get("next_uid").and_then(|x| x.as_u64()).unwrap_or(1);
                    self.next_uid = disk_next.max(max_uid);
                    self.entries = ents;
                }
            } else {
                let mut corrupt = self.file.clone();
                corrupt.set_extension("json.corrupt");
                let _ = fs::rename(&self.file, corrupt);
            }
        }
        self.clean_images();
    }

    pub fn save(&mut self) -> Result<(), String> {
        let _ = fs::create_dir_all(&self.path);
        let entries_val: Vec<Value> = self.entries.iter().map(Entry::to_json).collect();
        let data = json!({
            "version": 1,
            "next_uid": self.next_uid,
            "entries": entries_val,
        });
        let tmp = self.path.join(format!(".history.{}.tmp", std::process::id()));
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec(&data).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        let _ = f.sync_all();
        drop(f);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, &self.file).map_err(|e| e.to_string())?;
        self.dirty = false;
        Ok(())
    }

    pub fn image_path(&self, e: &Entry) -> Option<PathBuf> {
        if e.image.is_empty() {
            None
        } else {
            Some(self.img_dir.join(&e.image))
        }
    }

    fn clean_images(&self) {
        let keep: HashSet<&str> = self
            .entries
            .iter()
            .filter(|e| !e.image.is_empty())
            .map(|e| e.image.as_str())
            .collect();
        if let Ok(rd) = fs::read_dir(&self.img_dir) {
            for ent in rd.flatten() {
                if let Some(name) = ent.file_name().to_str() {
                    if !keep.contains(name) {
                        let _ = fs::remove_file(ent.path());
                    }
                }
            }
        }
    }

    fn drop_image(&self, e: &Entry) {
        if let Some(p) = self.image_path(e) {
            let _ = fs::remove_file(p);
        }
    }

    pub fn new_uid(&mut self) -> u64 {
        let u = self.next_uid;
        self.next_uid = self.next_uid.saturating_add(1);
        u
    }

    pub fn add(&mut self, mut e: Entry, replaces_nid: u32) -> Entry {
        e.owner = trim_clean(&e.owner, MAX_APP_CHARS, true);
        e.app = trim_clean(&e.app, MAX_APP_CHARS, true);
        e.key = trim_clean(&e.key, MAX_APP_CHARS, true);
        e.desktop = trim_clean(&e.desktop, MAX_APP_CHARS, true);
        e.icon = trim_clean(&e.icon, MAX_ICON_CHARS, true);
        e.summary = trim_clean(&e.summary, MAX_SUMMARY_CHARS, false);
        e.body = trim_clean(&e.body, MAX_BODY_CHARS, false);
        e.image_icon = trim_clean(&e.image_icon, MAX_ICON_CHARS, true);
        e.actions.truncate(MAX_ACTIONS);
        if e.key.is_empty() {
            e.key = if e.app.is_empty() {
                "Notifications".into()
            } else {
                e.app.clone()
            };
        }
        if replaces_nid != 0 {
            if let Some(pos) = self
                .entries
                .iter()
                .rposition(|x| x.nid == replaces_nid && x.owner == e.owner)
            {
                let old = self.entries.remove(pos);
                self.drop_image(&old);
            }
        }
        if e.time <= 0.0 {
            e.time = now_unix();
        }
        self.entries.push(e.clone());
        while self.entries.len() > MAX_ENTRIES {
            let old = self.entries.remove(0);
            self.drop_image(&old);
        }
        self.dirty = true;
        e
    }

    pub fn get(&self, uid: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.uid == uid)
    }

    pub fn find_nid(&self, owner: &str, nid: u32) -> Option<&Entry> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.nid == nid && (owner.is_empty() || e.owner == owner))
    }

    pub fn remove(&mut self, uid: u64, keep: bool) -> Option<Entry> {
        let pos = self.entries.iter().position(|e| e.uid == uid)?;
        let e = self.entries.remove(pos);
        if keep {
            self.trash.push(e.clone());
        } else {
            self.drop_image(&e);
        }
        self.dirty = true;
        Some(e)
    }

    pub fn remove_group(&mut self, key: &str, keep: bool) -> Vec<Entry> {
        let mut gone = Vec::new();
        let old = std::mem::take(&mut self.entries);
        let mut kept = Vec::with_capacity(old.len());
        for e in old {
            if e.key == key {
                if keep {
                    self.trash.push(e.clone());
                } else {
                    self.drop_image(&e);
                }
                gone.push(e);
            } else {
                kept.push(e);
            }
        }
        self.entries = kept;
        if !gone.is_empty() {
            self.dirty = true;
        }
        gone
    }

    pub fn purge_trash(&mut self) {
        let trash = std::mem::take(&mut self.trash);
        for e in trash {
            self.drop_image(&e);
        }
    }

    pub fn undo(&mut self) -> Vec<Entry> {
        let back = std::mem::take(&mut self.trash);
        if back.is_empty() {
            return Vec::new();
        }
        self.entries.extend(back.iter().cloned());
        self.entries.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.uid.cmp(&b.uid))
        });
        self.dirty = true;
        back
    }

    pub fn snooze(&mut self, uid: u64, until: f64) -> bool {
        if let Some(e) = self.entries.iter_mut().find(|e| e.uid == uid) {
            e.snooze_until = until;
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn snoozed_count(&self, now: f64) -> usize {
        self.entries.iter().filter(|e| e.snooze_until > now).count()
    }

    pub fn next_snooze_time(&self) -> Option<f64> {
        self.entries
            .iter()
            .filter(|e| e.snooze_until > 0.0)
            .map(|e| e.snooze_until)
            .fold(None, |acc, t| Some(acc.map_or(t, |a: f64| a.min(t))))
    }

    pub fn wake_due(&mut self, now: f64) -> Vec<Entry> {
        let mut due = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for mut e in self.entries.drain(..) {
            if e.snooze_until > 0.0 && e.snooze_until <= now {
                e.snooze_until = 0.0;
                e.time = now;
                e.reminded = true;
                e.uid = self.next_uid;
                self.next_uid += 1;
                due.push(e);
            } else {
                kept.push(e);
            }
        }
        self.entries = kept;
        for e in &due {
            self.entries.push(e.clone());
            self.dirty = true;
        }
        due
    }

    pub fn wake_all(&mut self, now: f64) -> Vec<Entry> {
        for e in &mut self.entries {
            if e.snooze_until > now {
                e.snooze_until = now - 1.0;
            }
        }
        self.wake_due(now)
    }

    /// `[(group_key, [entries newest first])]`, groups ordered newest-group first.
    pub fn groups(&self, now: f64) -> Vec<(String, Vec<Entry>)> {
        let mut by: HashMap<String, Vec<Entry>> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        for e in self.entries.iter().rev() {
            if e.snooze_until > now {
                continue;
            }
            let k = if !e.key.is_empty() {
                e.key.clone()
            } else if !e.app.is_empty() {
                e.app.clone()
            } else {
                "?".into()
            };
            if !by.contains_key(&k) {
                order.push(k.clone());
            }
            by.entry(k).or_default().push(e.clone());
        }
        order
            .into_iter()
            .filter_map(|k| by.remove(&k).map(|v| (k, v)))
            .collect()
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn visible_count(&self, now: f64) -> usize {
        self.entries.iter().filter(|e| e.snooze_until <= now).count()
    }

    pub fn unseen(&self, seen_uid: u64, now: f64) -> usize {
        self.entries
            .iter()
            .filter(|e| e.uid > seen_uid && e.snooze_until <= now)
            .count()
    }

    /// Prune notifications older than `max_age_days` days relative to `now` (unix seconds).
    /// Active future snoozes (`snooze_until > now`) are preserved. Passing `0` disables pruning.
    pub fn prune_older_than(&mut self, max_age_days: u32, now: f64) -> usize {
        if max_age_days == 0 || self.entries.is_empty() {
            return 0;
        }
        let cutoff = now - (max_age_days as f64) * 86_400.0;
        let old = std::mem::take(&mut self.entries);
        let mut kept = Vec::with_capacity(old.len());
        let mut removed = 0usize;
        for e in old {
            if e.time > 0.0 && e.time < cutoff && e.snooze_until <= now {
                self.drop_image(&e);
                removed += 1;
            } else {
                kept.push(e);
            }
        }
        self.entries = kept;
        if removed > 0 {
            self.dirty = true;
        }
        removed
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NotifyrcPruneReport {
    pub dropped: Vec<String>,
    pub marked: Vec<String>,
    pub unmarked: Vec<String>,
    pub kept_gone: Vec<String>,
}

/// Prune stale `[Applications][<app>]` sections in a `notifyrc` config file
/// (1:1 parity with `nfua-actioncenter/notifyprune.py`).
pub fn prune_notifyrc_text<F>(text: &str, exists: F) -> (String, NotifyrcPruneReport)
where
    F: Fn(&str) -> bool,
{
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut rep = NotifyrcPruneReport::default();

    let starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, ln)| ln.trim().starts_with('[').then_some(i))
        .collect();

    let mut drop_idx: HashSet<usize> = HashSet::new();
    let mut insert_after: HashMap<usize, &'static str> = HashMap::new();

    for (n, &i) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(lines.len());
        let h = lines[i].trim();
        let Some(rest) = h.strip_prefix("[Applications][") else {
            continue;
        };
        let Some(app) = rest.strip_suffix(']') else {
            continue;
        };

        let mut keys: HashMap<String, Vec<usize>> = HashMap::new();
        for (j, line) in lines.iter().enumerate().take(end).skip(i + 1) {
            let s = line.trim();
            if s.starts_with('#') || s.starts_with(';') {
                continue;
            }
            if let Some((k, _)) = s.split_once('=') {
                keys.entry(k.trim().to_ascii_lowercase()).or_default().push(j);
            }
        }
        let has_choice = keys
            .keys()
            .any(|k| k != "seen" && k != "installed");
        let present = exists(app);
        let marked = keys.get("installed").is_some_and(|idxs| {
            idxs.iter().any(|&j| {
                lines[j]
                    .split_once('=')
                    .is_some_and(|(_, v)| v.trim().eq_ignore_ascii_case("false"))
            })
        });

        if present {
            if let Some(idxs) = keys.get("installed") {
                for &j in idxs {
                    drop_idx.insert(j);
                }
                rep.unmarked.push(app.to_string());
            }
            continue;
        }
        if !has_choice {
            for j in i..end {
                drop_idx.insert(j);
            }
            rep.dropped.push(app.to_string());
            continue;
        }
        rep.kept_gone.push(app.to_string());
        if !marked {
            if let Some(idxs) = keys.get("installed") {
                for &j in idxs {
                    drop_idx.insert(j);
                }
            }
            let last = ((i + 1)..end)
                .rev()
                .find(|&j| !lines[j].trim().is_empty())
                .unwrap_or(i);
            insert_after.insert(last, "Installed=false\n");
            rep.marked.push(app.to_string());
        }
    }

    if drop_idx.is_empty() && insert_after.is_empty() {
        return (text.to_string(), rep);
    }

    let mut out = String::with_capacity(text.len() + 64);
    for (j, ln) in lines.iter().enumerate() {
        if !drop_idx.contains(&j) {
            out.push_str(ln);
            if insert_after.contains_key(&j) && !ln.ends_with('\n') {
                out.push('\n');
            }
        }
        if let Some(ins) = insert_after.get(&j) {
            out.push_str(ins);
        }
    }
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    (out.trim_start_matches('\n').to_string(), rep)
}

/// Prune stale `[Applications][<app>]` sections in `notifyrc` on disk (atomic write + one-time backup).
pub fn prune_notifyrc_file(path: &std::path::Path) -> Option<NotifyrcPruneReport> {
    let text = fs::read_to_string(path).ok()?;
    let (new_text, rep) = prune_notifyrc_text(&text, desktop_or_bin_exists);
    if new_text == text {
        return Some(rep);
    }
    let bak = path.with_extension("bak-before-prune");
    if !bak.exists() {
        let _ = fs::copy(path, &bak);
    }
    let tmp = path.with_extension("prune.tmp");
    let wrote = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(new_text.as_bytes()))
        .is_ok();
    if wrote && fs::rename(&tmp, path).is_ok() {
        Some(rep)
    } else {
        let _ = fs::remove_file(&tmp);
        None
    }
}

fn desktop_or_bin_exists(key: &str) -> bool {
    let k = key.trim();
    if k.is_empty() {
        return false;
    }
    if k.contains('/') {
        return std::path::Path::new(k).exists();
    }
    let low = k.to_ascii_lowercase();
    let tail = low.rsplit('.').next().unwrap_or(&low);
    let data_home = env::var("XDG_DATA_HOME").unwrap_or_else(|_| {
        env::var("HOME")
            .map(|h| format!("{h}/.local/share"))
            .unwrap_or_default()
    });
    let data_dirs = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for dir in std::iter::once(data_home.as_str()).chain(data_dirs.split(':')) {
        if dir.is_empty() {
            continue;
        }
        let app_dir = PathBuf::from(dir).join("applications");
        if app_dir.join(format!("{low}.desktop")).is_file()
            || app_dir.join(format!("{tail}.desktop")).is_file()
        {
            return true;
        }
    }
    if let Ok(path_env) = env::var("PATH") {
        for dir in path_env.split(':') {
            let d = std::path::Path::new(dir);
            if d.join(k).is_file() || d.join(&low).is_file() || d.join(tail).is_file() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_entry_drops_unsafe_links_and_image_names() {
        let v = json!({
            "uid": 7,
            "app": "Mail",
            "image": "../../escape.png",
            "links": [
                "https://ok.example/a",
                "file:///etc/passwd",
                "--help",
                "javascript:alert(1)",
                "http://bad example/with space",
                42,
                "http://ok.example/b"
            ]
        });
        let e = Entry::from_json(&v).expect("entry");
        assert_eq!(e.links, vec!["https://ok.example/a", "http://ok.example/b"]);
        assert!(e.image.is_empty());
        assert!(Entry::from_json(&json!({"app": "no uid"})).is_none());
        assert!(Entry::from_json(&json!([1, 2])).is_none());
    }

    #[test]
    fn markup_helpers_survive_truncated_and_multibyte_input() {
        for s in ["&", "&#", "&#x;", "&#xFFFFFFFF;", "<", "<b", "а&amp", "ґ<br", "&#55296;", "<a href=\"", "<a href='http://x"] {
            let _ = unescape_html(s);
            let _ = strip_tags(s);
            let _ = links(s);
        }
        assert_eq!(unescape_html("&lt;ї&gt;"), "<ї>");
    }

    #[test]
    fn trim_clean_and_plain_strip_bidi_and_control_chars() {
        let hostile = "hello\u{202E}fdp.exe\x1b[31m\u{0085}\u{2066}world\x07\nline2";
        let cleaned_inline = trim_clean(hostile, 256, true);
        assert!(!cleaned_inline.contains('\u{202E}'));
        assert!(!cleaned_inline.contains('\u{2066}'));
        assert!(!cleaned_inline.contains('\x1b'));
        assert!(!cleaned_inline.contains('\u{0085}'));
        assert!(!cleaned_inline.contains('\x07'));
        assert!(!cleaned_inline.contains('\n'));

        let cleaned_body = plain("<b>safe</b>\u{202E}spoof\x1b[1m\nnext", true);
        assert_eq!(cleaned_body, "safespoof[1m\nnext");
    }
}
