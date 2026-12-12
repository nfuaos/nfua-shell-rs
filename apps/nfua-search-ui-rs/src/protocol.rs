//! Searchd Unix socket client (100% compatible with BOTH Python `searchd.py` AND Rust
//! `nfua-searchd-rs`) + fast inline calculator & offline catalog fallback.

use std::env;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::model::{
    fmt_calc_number, DaemonStatus, HomeResponse, SearchGroup, SearchItem, SearchResponse,
};
use crate::placement::UiConfig;

/// Resolve the flyout's own command Unix socket path matching `nfua-search/config.py` + `run.py`.
pub fn flyout_socket_path() -> PathBuf {
    for var in ["NFUA_SEARCH_FLYOUT_SOCKET", "NFUA_SEARCH_FLYOUT_SERVER"] {
        if let Ok(s) = env::var(var) {
            if !s.is_empty() {
                return if s.starts_with('/') {
                    PathBuf::from(s)
                } else {
                    runtime_dir().join(format!("{s}.sock"))
                };
            }
        }
    }
    let uid = paths::real_uid();
    runtime_dir().join(format!("nfua-search-flyout-{uid}.sock"))
}

/// Resolve `searchd`'s Unix socket path matching `nfua-search/config.py` and `nfua-searchd-rs`.
pub fn searchd_socket_path() -> PathBuf {
    for var in ["NFUA_SEARCH_SOCKET", "NFUA_SEARCH_SERVER"] {
        if let Ok(s) = env::var(var) {
            if !s.is_empty() {
                return if s.starts_with('/') {
                    PathBuf::from(s)
                } else {
                    runtime_dir().join(format!("{s}.sock"))
                };
            }
        }
    }
    let uid = paths::real_uid();
    let canonical = runtime_dir().join(format!("nfua-search-{uid}.sock"));
    if canonical.exists() {
        return canonical;
    }
    let alt = ipc::socket_path("nfua-search", false);
    if alt.exists() {
        return alt;
    }
    canonical
}

fn runtime_dir() -> PathBuf {
    if let Ok(s) = env::var("NFUA_SEARCH_RUNTIME_DIR") {
        if !s.is_empty() {
            return PathBuf::from(s);
        }
    }
    paths::runtime_dir()
}

/// Decoded message from `searchd` (or offline fallback).
#[derive(Debug)]
pub enum SearchReply {
    Search {
        id: u64,
        resp: Box<SearchResponse>,
    },
    Home {
        id: u64,
        resp: HomeResponse,
    },
    Status {
        status: DaemonStatus,
    },
    Snippet {
        id: u64,
        lines: Vec<String>,
    },
}

/// Persistent non-blocking Unix socket link to `searchd` (Python or Rust) with instant
/// offline fallback so keystrokes never block or show empty screens.
pub struct SearchdLink {
    stream: Option<UnixStream>,
    read_buf: Vec<u8>,
    next_id: u64,
    down_until: Option<Instant>,
    pub online: bool,
    pending_local: Vec<SearchReply>,
    local_apps: Option<Vec<SearchItem>>,
}

impl SearchdLink {
    pub fn new() -> Self {
        Self {
            stream: None,
            read_buf: Vec::with_capacity(8192),
            next_id: 0,
            down_until: None,
            online: false,
            pending_local: Vec::new(),
            local_apps: None,
        }
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.stream.as_ref().map(|s| s.as_raw_fd())
    }

    pub fn has_pending_local(&self) -> bool {
        !self.pending_local.is_empty()
    }

    fn ensure_connected(&mut self) -> bool {
        if self.stream.is_some() {
            return true;
        }
        if let Some(until) = self.down_until {
            if Instant::now() < until {
                return false;
            }
        }
        let sock = searchd_socket_path();
        match UnixStream::connect(&sock) {
            Ok(s) => {
                let _ = s.set_nonblocking(true);
                self.stream = Some(s);
                self.read_buf.clear();
                self.online = true;
                self.down_until = None;
                true
            }
            Err(_) => {
                self.online = false;
                self.down_until = Some(Instant::now() + Duration::from_secs(2));
                false
            }
        }
    }

    fn disconnect(&mut self) {
        self.stream = None;
        self.read_buf.clear();
        self.online = false;
        self.down_until = Some(Instant::now() + Duration::from_secs(2));
    }

    fn send_json(&mut self, mut payload: Value) -> (u64, bool) {
        self.next_id += 1;
        let rid = self.next_id;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("id".into(), json!(rid));
        }
        if !self.ensure_connected() {
            return (rid, false);
        }
        let mut wire = match serde_json::to_string(&payload) {
            Ok(s) => s,
            Err(_) => return (rid, false),
        };
        wire.push('\n');
        if let Some(ref mut s) = self.stream {
            // Briefly write in blocking mode with short timeout so full frames never split
            let _ = s.set_nonblocking(false);
            let _ = s.set_write_timeout(Some(Duration::from_millis(120)));
            let ok = s.write_all(wire.as_bytes()).is_ok();
            let _ = s.set_nonblocking(true);
            if ok {
                return (rid, true);
            }
        }
        self.disconnect();
        (rid, false)
    }

    pub fn send_search(&mut self, q: &str, cat: &str, cfg: &UiConfig) -> u64 {
        let (rid, sent) = self.send_json(json!({
            "op": "search",
            "q": q,
            "cat": cat,
        }));
        if !sent {
            let resp = Box::new(self.local_search(q, cat, cfg));
            self.pending_local.push(SearchReply::Search { id: rid, resp });
        }
        rid
    }

    pub fn send_home(&mut self, cfg: &UiConfig) -> u64 {
        let (rid, sent) = self.send_json(json!({"op": "home"}));
        if !sent {
            let resp = self.local_home(cfg);
            self.pending_local.push(SearchReply::Home { id: rid, resp });
        }
        rid
    }

    pub fn send_status(&mut self) -> u64 {
        let (rid, sent) = self.send_json(json!({"op": "status"}));
        if !sent {
            self.pending_local.push(SearchReply::Status {
                status: DaemonStatus {
                    state: "offline".into(),
                    ..Default::default()
                },
            });
        }
        rid
    }

    pub fn send_snippet(&mut self, path: &str, q: &str) -> u64 {
        let (rid, sent) = self.send_json(json!({
            "op": "snippet",
            "path": path,
            "q": q,
        }));
        if !sent {
            self.pending_local.push(SearchReply::Snippet {
                id: rid,
                lines: Vec::new(),
            });
        }
        rid
    }

    pub fn send_opened(&mut self, key: &str, name: &str, q: &str) {
        let _ = self.send_json(json!({
            "op": "opened",
            "key": key,
            "name": name,
            "q": q,
        }));
    }

    pub fn send_forget(&mut self, query: &str) {
        let _ = self.send_json(json!({
            "op": "forget",
            "query": query,
        }));
    }

    pub fn send_pause(&mut self, on: bool) {
        let _ = self.send_json(json!({
            "op": "pause",
            "on": on,
        }));
    }

    pub fn send_clear_history(&mut self) {
        let _ = self.send_json(json!({"op": "clear_history"}));
    }

    /// Drain all available replies from both the non-blocking socket and offline queue.
    pub fn poll_replies(&mut self) -> Vec<SearchReply> {
        let mut out = std::mem::take(&mut self.pending_local);
        let mut disconnected = false;
        let mut raw_lines = Vec::new();

        if let Some(ref mut s) = self.stream {
            let mut chunk = [0u8; 65536];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) => {
                        disconnected = true;
                        break;
                    }
                    Ok(n) => {
                        self.read_buf.extend_from_slice(&chunk[..n]);
                        take_complete_lines(&mut self.read_buf, &mut raw_lines);
                        // Only an unterminated partial line counts against the cap, so a burst
                        // of many valid replies never drops a healthy connection.
                        if self.read_buf.len() > MAX_PARTIAL_LINE {
                            disconnected = true;
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.disconnect();
        }

        for line in raw_lines {
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if let Some(rep) = parse_wire_reply(&v) {
                out.push(rep);
            }
        }
        out
    }

    fn ensure_local_catalog(&mut self) {
        if self.local_apps.is_some() {
            return;
        }
        let mut items = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // Scan XDG desktop application dirs for real installed apps
        let mut dirs = vec![paths::xdg_base(XdgKind::Data).join("applications")];
        let data_dirs =
            env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        for d in data_dirs.split(':') {
            if !d.is_empty() {
                dirs.push(PathBuf::from(d).join("applications"));
            }
        }
        for dir in dirs {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) != Some("desktop") {
                    continue;
                }
                if let Some(item) = parse_desktop_file(&p) {
                    if seen.insert(item.name.to_lowercase()) {
                        items.push(item);
                    }
                }
            }
        }

        // Core NFUA apps & settings fallbacks if desktop dirs are empty (e.g. clean sandbox)
        let builtins = [
            ("app", "File Explorer", "nfua-explorer", "nfua-explorer"),
            ("app", "Settings", "preferences-system", "nfua-settings"),
            ("app", "Task Manager", "utilities-system-monitor", "nfua-taskmgr"),
            ("app", "Calculator", "accessories-calculator", "nfua-calc"),
            ("app", "Notepad", "accessories-text-editor", "nfua-notepad"),
            ("app", "Photo Viewer", "multimedia-photo-viewer", "nfua-photoviewer"),
            ("setting", "Display settings", "preferences-desktop-display", "nfua-settings --page display"),
            ("setting", "Personalisation", "preferences-desktop-theme", "nfua-settings --page personalisation"),
            ("setting", "Sound settings", "audio-volume-high", "nfua-sound"),
            ("setting", "Update & Security", "system-software-update", "nfua-settings --page update"),
        ];
        for (ty, name, icon, cmd) in builtins {
            if seen.insert(name.to_lowercase()) {
                let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
                items.push(SearchItem {
                    item_type: ty.into(),
                    key: format!("{ty}:{name}"),
                    name: name.into(),
                    sub: String::new(),
                    icon: icon.into(),
                    path: String::new(),
                    dir: String::new(),
                    kind: String::new(),
                    cat: if ty == "setting" { "settings" } else { "apps" }.into(),
                    size: 0,
                    mtime: 0,
                    match_how: "name".into(),
                    content: false,
                    network: false,
                    url: String::new(),
                    value: String::new(),
                    desktop: String::new(),
                    terminal: false,
                    install: false,
                    argv,
                    ..Default::default()
                });
            }
        }

        self.local_apps = Some(items);
    }

    fn local_home(&mut self, cfg: &UiConfig) -> HomeResponse {
        self.ensure_local_catalog();
        let apps: Vec<SearchItem> = self
            .local_apps
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter(|it| it.item_type == "app")
            .take(cfg.top_apps)
            .cloned()
            .collect();
        HomeResponse {
            apps,
            recent: Vec::new(),
            searches: Vec::new(),
        }
    }

    fn local_search(&mut self, raw_q: &str, cat: &str, cfg: &UiConfig) -> SearchResponse {
        let t0 = Instant::now();
        self.ensure_local_catalog();
        let q = raw_q.trim();
        let ql = q.to_lowercase();

        let mut scored: Vec<(i32, String, SearchItem)> = Vec::new();

        // 1. Power Command Palette + Inline calculator evaluation (always instant!)
        let palette_hits = crate::power_cmd::evaluate_power_palette(q, cat);
        let palette_has_calc = palette_hits.iter().any(|p| p.item_type == "calc");
        let palette_empty = palette_hits.is_empty();
        for p in palette_hits {
            scored.push((p.score.round() as i32, p.cat.clone(), SearchItem::from_palette(&p)));
        }
        if matches!(cat, "all") && !palette_has_calc && palette_empty {
            if let Some(calc) = eval_calc_item(q) {
                scored.push((200, "answers".into(), calc));
            }
        }

        // 2. Direct filesystem path (`/...` or `~/...`)
        if matches!(cat, "all" | "folders" | "documents")
            && (q.starts_with('/') || q.starts_with('~'))
            && q.len() > 1
        {
            let p = if let Some(rest) = q.strip_prefix("~/") {
                paths::home_dir().join(rest)
            } else {
                PathBuf::from(q)
            };
            if let Ok(meta) = fs::symlink_metadata(&p) {
                let is_dir = meta.is_dir();
                let pp = p.to_string_lossy().into_owned();
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&pp)
                    .to_string();
                let dir = p
                    .parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".into());
                let icat = if is_dir { "folders" } else { "documents" };
                scored.push((
                    140,
                    icat.into(),
                    SearchItem {
                        item_type: if is_dir { "folder" } else { "file" }.into(),
                        key: format!("file:{pp}"),
                        name,
                        sub: String::new(),
                        icon: String::new(),
                        path: pp,
                        dir,
                        kind: if is_dir { "folder" } else { "doc" }.into(),
                        cat: icat.into(),
                        size: if is_dir { 0 } else { meta.len() },
                        mtime: 0,
                        match_how: "path".into(),
                        content: false,
                        network: false,
                        url: String::new(),
                        value: String::new(),
                        desktop: String::new(),
                        terminal: false,
                        install: false,
                        argv: Vec::new(),
                        ..Default::default()
                    },
                ));
            }
        }

        // 3. Local apps & settings catalog
        if matches!(cat, "all" | "apps" | "settings") {
            for it in self.local_apps.as_deref().unwrap_or(&[]) {
                if cat == "apps" && it.item_type != "app" {
                    continue;
                }
                if cat == "settings" && it.item_type != "setting" {
                    continue;
                }
                let nl = it.name.to_lowercase();
                let score = if nl == ql {
                    120
                } else if nl.starts_with(&ql) {
                    100
                } else if nl.contains(&ql) {
                    70
                } else {
                    0
                };
                if score > 0 {
                    scored.push((score, it.cat.clone(), it.clone()));
                }
            }
        }

        // 4. URL detection
        if matches!(cat, "all" | "web") && looks_like_url(q) {
            let url = if ql.starts_with("http://") || ql.starts_with("https://") {
                q.to_string()
            } else {
                format!("https://{q}")
            };
            scored.push((
                96,
                "web".into(),
                SearchItem {
                    item_type: "url".into(),
                    key: format!("url:{url}"),
                    name: url.clone(),
                    sub: "Open in browser".into(),
                    icon: String::new(),
                    path: String::new(),
                    dir: String::new(),
                    kind: String::new(),
                    cat: "web".into(),
                    size: 0,
                    mtime: 0,
                    match_how: String::new(),
                    content: false,
                    network: false,
                    url,
                    value: String::new(),
                    desktop: String::new(),
                    terminal: false,
                    install: false,
                    argv: cfg.web_command.clone(),
                    ..Default::default()
                },
            ));
        }

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.name.cmp(&b.2.name)));

        let web_item = if cfg.web_enabled && matches!(cat, "all" | "web") && !q.is_empty() {
            Some(SearchItem {
                item_type: "web".into(),
                key: format!("web:{q}"),
                name: q.to_string(),
                sub: "See web results".into(),
                icon: String::new(),
                path: String::new(),
                dir: String::new(),
                kind: String::new(),
                cat: "web".into(),
                size: 0,
                mtime: 0,
                match_how: String::new(),
                content: false,
                network: false,
                url: cfg.web_url.replace("{q}", &url_encode_query(q)),
                value: String::new(),
                desktop: String::new(),
                terminal: false,
                install: false,
                argv: cfg.web_command.clone(),
                ..Default::default()
            })
        } else {
            None
        };

        let took_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
        if cat != "all" {
            let items: Vec<SearchItem> = if cat == "web" {
                web_item.into_iter().collect()
            } else {
                scored.into_iter().take(20).map(|(_, _, it)| it).collect()
            };
            return SearchResponse {
                best: items.first().cloned(),
                groups: Vec::new(),
                items,
                state: "offline".into(),
                pending_content: 0,
                offline: true,
                took_ms,
            };
        }

        let mut iter = scored.into_iter();
        let best = iter
            .next()
            .map(|(_, _, it)| it)
            .or_else(|| web_item.clone());
        let mut by_cat: Vec<(String, Vec<SearchItem>)> = Vec::new();
        for (_, c, it) in iter {
            if let Some((_, list)) = by_cat.iter_mut().find(|(k, _)| k == &c) {
                list.push(it);
            } else {
                by_cat.push((c, vec![it]));
            }
        }
        let mut groups = Vec::new();
        for (c, mut list) in by_cat {
            let more = list.len().saturating_sub(5);
            list.truncate(5);
            groups.push(SearchGroup {
                title: cat_title(&c).to_string(),
                cat: c,
                items: list,
                more,
            });
        }
        if let Some(w) = web_item {
            if best.as_ref().map(|b| b.key.as_str()) != Some(w.key.as_str()) {
                groups.push(SearchGroup {
                    cat: "web".into(),
                    title: "Search the web".into(),
                    items: vec![w],
                    more: 0,
                });
            }
        }

        SearchResponse {
            best,
            groups,
            items: Vec::new(),
            state: "offline".into(),
            pending_content: 0,
            offline: true,
            took_ms,
        }
    }
}

fn cat_title(cat: &str) -> &'static str {
    match cat {
        "apps" => "Apps",
        "settings" => "Settings",
        "documents" => "Documents",
        "folders" => "Folders",
        "pictures" => "Photos",
        "videos" => "Videos",
        "music" => "Music",
        "files" => "Other files",
        "web" => "Search the web",
        "answers" => "Answers",
        "commands" => "Commands",
        _ => "Results",
    }
}

fn parse_wire_reply(v: &Value) -> Option<SearchReply> {
    let obj = v.as_object()?;
    if obj.get("superseded").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if obj.get("ok").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let rid = obj.get("id").and_then(Value::as_u64).unwrap_or(0);

    if obj.contains_key("q") {
        let best = obj.get("best").and_then(SearchItem::from_json);
        let groups = obj
            .get("groups")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| {
                        let go = g.as_object()?;
                        let items: Vec<SearchItem> = go
                            .get("items")?
                            .as_array()?
                            .iter()
                            .filter_map(SearchItem::from_json)
                            .collect();
                        if items.is_empty() {
                            return None;
                        }
                        Some(SearchGroup {
                            cat: go
                                .get("cat")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            title: go
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("Results")
                                .to_string(),
                            items,
                            more: go.get("more").and_then(Value::as_u64).unwrap_or(0) as usize,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let items = obj
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(SearchItem::from_json).collect())
            .unwrap_or_default();
        return Some(SearchReply::Search {
            id: rid,
            resp: Box::new(SearchResponse {
                best,
                groups,
                items,
                state: obj
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                pending_content: obj
                    .get("pending_content")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                offline: obj
                    .get("offline")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                took_ms: obj.get("took_ms").and_then(Value::as_f64).unwrap_or(0.0),
            }),
        });
    }

    if obj.contains_key("apps") {
        let apps = obj
            .get("apps")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(SearchItem::from_json).collect())
            .unwrap_or_default();
        let recent = obj
            .get("recent")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(SearchItem::from_json).collect())
            .unwrap_or_default();
        let searches = obj
            .get("searches")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        return Some(SearchReply::Home {
            id: rid,
            resp: HomeResponse {
                apps,
                recent,
                searches,
            },
        });
    }

    if let Some(lines_arr) = obj.get("lines").and_then(Value::as_array) {
        let lines = lines_arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        return Some(SearchReply::Snippet { id: rid, lines });
    }

    if let Some(ix) = obj.get("indexer").and_then(Value::as_object) {
        let entries = obj
            .get("stats")
            .and_then(|s| s.get("entries"))
            .and_then(Value::as_u64)
            .or_else(|| ix.get("entries").and_then(Value::as_u64))
            .unwrap_or(0);
        let jobs_left = ix
            .get("jobs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|j| j.get("left").and_then(Value::as_u64))
                    .sum()
            })
            .unwrap_or(0);
        let memory_cap_on = obj
            .get("memory_cap")
            .and_then(|m| m.get("on"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Some(SearchReply::Status {
            status: DaemonStatus {
                state: ix
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                entries,
                manual_pause: ix
                    .get("manual_pause")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                paused_reason: ix
                    .get("paused")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                pending_content: ix
                    .get("pending_content")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                jobs_left,
                memory_cap_on,
            },
        });
    }

    None
}

fn parse_desktop_file(path: &Path) -> Option<SearchItem> {
    let raw = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = String::new();
    let mut icon = String::new();
    let mut exec = String::new();
    let mut terminal = false;
    let mut no_display = false;
    let mut hidden = false;
    let mut is_app = false;

    for line in raw.lines() {
        let l = line.trim();
        if l.starts_with('[') && l.ends_with(']') {
            in_entry = l == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(v) = l.strip_prefix("Type=") {
            is_app = v.trim() == "Application";
        } else if let Some(v) = l.strip_prefix("Name=") {
            if name.is_empty() {
                name = v.trim().to_string();
            }
        } else if let Some(v) = l.strip_prefix("Icon=") {
            icon = v.trim().to_string();
        } else if let Some(v) = l.strip_prefix("Exec=") {
            exec = v.trim().to_string();
        } else if let Some(v) = l.strip_prefix("Terminal=") {
            terminal = v.trim().eq_ignore_ascii_case("true");
        } else if let Some(v) = l.strip_prefix("NoDisplay=") {
            no_display = v.trim().eq_ignore_ascii_case("true");
        } else if let Some(v) = l.strip_prefix("Hidden=") {
            hidden = v.trim().eq_ignore_ascii_case("true");
        }
    }
    if !is_app || no_display || hidden || name.is_empty() || exec.is_empty() {
        return None;
    }
    let argv: Vec<String> = exec
        .split_whitespace()
        .filter(|tok| !tok.starts_with('%'))
        .map(|tok| tok.trim_matches('"').to_string())
        .filter(|tok| !tok.is_empty())
        .collect();
    if argv.is_empty() {
        return None;
    }
    let dp = path.to_string_lossy().into_owned();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&name);
    Some(SearchItem {
        item_type: "app".into(),
        key: format!("app:{stem}"),
        name,
        sub: String::new(),
        icon,
        path: String::new(),
        dir: String::new(),
        kind: String::new(),
        cat: "apps".into(),
        size: 0,
        mtime: 0,
        match_how: "name".into(),
        content: false,
        network: false,
        url: String::new(),
        value: String::new(),
        desktop: dp,
        terminal,
        install: false,
        argv,
        ..Default::default()
    })
}

fn looks_like_url(q: &str) -> bool {
    if q.contains(' ') {
        return false;
    }
    let low = q.to_ascii_lowercase();
    if low.starts_with("http://") || low.starts_with("https://") || low.starts_with("www.") {
        return low.len() > 6;
    }
    let host = low.split('/').next().unwrap_or("");
    if let Some((_, tld)) = host.rsplit_once('.') {
        matches!(
            tld,
            "com" | "org" | "net" | "io" | "dev" | "ua" | "de" | "uk" | "tv" | "me" | "ai"
                | "app" | "gg" | "xyz" | "info" | "co" | "edu" | "gov"
        ) && host.len() > tld.len() + 2
    } else {
        false
    }
}

fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Safe recursive-descent math evaluator (`+`, `-`, `*`, `/`, `%`, `^`/`**`, `()`, `sqrt`, `abs`, `pi`, `e`).
pub fn eval_math_expr(q: &str) -> Option<String> {
    let trimmed = q.trim().trim_start_matches('=').trim();
    if trimmed.is_empty() {
        return None;
    }
    let norm = trimmed.replace("**", "^").replace(['×', '·'], "*").replace('÷', "/");
    let has_op = norm
        .chars()
        .any(|c| matches!(c, '+' | '-' | '*' | '/' | '^' | '%'))
        || norm.contains("sqrt(")
        || norm.contains("abs(");
    if !has_op {
        return None;
    }
    let toks = tokenize_math(&norm)?;
    if toks.len() < 2 {
        return None;
    }
    let mut pos = 0usize;
    let val = parse_add(&toks, &mut pos)?;
    if pos != toks.len() || !val.is_finite() {
        return None;
    }
    Some(fmt_calc_number(val))
}

fn eval_calc_item(q: &str) -> Option<SearchItem> {
    let val = eval_math_expr(q)?;
    Some(SearchItem {
        item_type: "calc".into(),
        key: format!("calc:{q}"),
        name: format!("= {val}"),
        sub: q.to_string(),
        icon: String::new(),
        path: String::new(),
        dir: String::new(),
        kind: String::new(),
        cat: "answers".into(),
        size: 0,
        mtime: 0,
        match_how: String::new(),
        content: false,
        network: false,
        url: String::new(),
        value: val,
        desktop: String::new(),
        terminal: false,
        install: false,
        argv: vec!["nfua-calc".into(), "--expr".into(), q.to_string()],
        ..Default::default()
    })
}

#[derive(Debug, Clone)]
enum MathTok {
    Num(f64),
    Plus,
    Minus,
    Mul,
    Div,
    Mod,
    Pow,
    LParen,
    RParen,
    Ident(String),
}

fn tokenize_math(s: &str) -> Option<Vec<MathTok>> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                out.push(MathTok::Plus);
                i += 1;
            }
            b'-' => {
                out.push(MathTok::Minus);
                i += 1;
            }
            b'*' => {
                out.push(MathTok::Mul);
                i += 1;
            }
            b'/' => {
                out.push(MathTok::Div);
                i += 1;
            }
            b'%' => {
                out.push(MathTok::Mod);
                i += 1;
            }
            b'^' => {
                out.push(MathTok::Pow);
                i += 1;
            }
            b'(' => {
                out.push(MathTok::LParen);
                i += 1;
            }
            b')' => {
                out.push(MathTok::RParen);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                let num: f64 = std::str::from_utf8(&bytes[start..i]).ok()?.parse().ok()?;
                out.push(MathTok::Num(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let id = std::str::from_utf8(&bytes[start..i])
                    .ok()?
                    .to_ascii_lowercase();
                out.push(MathTok::Ident(id));
            }
            _ => return None,
        }
    }
    Some(out)
}

fn parse_add(toks: &[MathTok], pos: &mut usize) -> Option<f64> {
    let mut lhs = parse_mul(toks, pos)?;
    while *pos < toks.len() {
        match toks[*pos] {
            MathTok::Plus => {
                *pos += 1;
                lhs += parse_mul(toks, pos)?;
            }
            MathTok::Minus => {
                *pos += 1;
                lhs -= parse_mul(toks, pos)?;
            }
            _ => break,
        }
    }
    Some(lhs)
}

fn parse_mul(toks: &[MathTok], pos: &mut usize) -> Option<f64> {
    let mut lhs = parse_pow(toks, pos)?;
    while *pos < toks.len() {
        match toks[*pos] {
            MathTok::Mul => {
                *pos += 1;
                lhs *= parse_pow(toks, pos)?;
            }
            MathTok::Div => {
                *pos += 1;
                let rhs = parse_pow(toks, pos)?;
                if rhs.abs() < 1e-15 {
                    return None;
                }
                lhs /= rhs;
            }
            MathTok::Mod => {
                *pos += 1;
                let rhs = parse_pow(toks, pos)?;
                if rhs.abs() < 1e-15 {
                    return None;
                }
                lhs %= rhs;
            }
            _ => break,
        }
    }
    Some(lhs)
}

fn parse_pow(toks: &[MathTok], pos: &mut usize) -> Option<f64> {
    let base = parse_unary(toks, pos)?;
    if *pos < toks.len() && matches!(toks[*pos], MathTok::Pow) {
        *pos += 1;
        let exp = parse_pow(toks, pos)?;
        return Some(base.powf(exp));
    }
    Some(base)
}

fn parse_unary(toks: &[MathTok], pos: &mut usize) -> Option<f64> {
    if *pos >= toks.len() {
        return None;
    }
    match &toks[*pos] {
        MathTok::Minus => {
            *pos += 1;
            Some(-parse_unary(toks, pos)?)
        }
        MathTok::Plus => {
            *pos += 1;
            parse_unary(toks, pos)
        }
        MathTok::Num(n) => {
            let v = *n;
            *pos += 1;
            Some(v)
        }
        MathTok::LParen => {
            *pos += 1;
            let v = parse_add(toks, pos)?;
            if *pos < toks.len() && matches!(toks[*pos], MathTok::RParen) {
                *pos += 1;
                Some(v)
            } else {
                None
            }
        }
        MathTok::Ident(id) => {
            let name = id.clone();
            *pos += 1;
            match name.as_str() {
                "pi" => Some(std::f64::consts::PI),
                "e" => Some(std::f64::consts::E),
                "sqrt" | "abs" | "sin" | "cos" | "tan" => {
                    if *pos < toks.len() && matches!(toks[*pos], MathTok::LParen) {
                        *pos += 1;
                        let arg = parse_add(toks, pos)?;
                        if *pos < toks.len() && matches!(toks[*pos], MathTok::RParen) {
                            *pos += 1;
                            return match name.as_str() {
                                "sqrt" if arg >= 0.0 => Some(arg.sqrt()),
                                "abs" => Some(arg.abs()),
                                "sin" => Some(arg.sin()),
                                "cos" => Some(arg.cos()),
                                "tan" => Some(arg.tan()),
                                _ => None,
                            };
                        }
                    }
                    None
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Largest unterminated reply line kept from the backend before the link is dropped.
const MAX_PARTIAL_LINE: usize = 2 * 1024 * 1024;

/// Move every complete `\n`-terminated line out of `buf` into `out` (partial tail stays).
fn take_complete_lines(buf: &mut Vec<u8>, out: &mut Vec<Vec<u8>>) {
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return;
    };
    let rest = buf.split_off(last_nl + 1);
    let done = std::mem::replace(buf, rest);
    out.extend(done.split(|&b| b == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_take_complete_lines_keeps_partial_tail_and_handles_garbage() {
        let mut buf = b"{\"a\":1}\n\n{\"b\":2}\n{\"c\"".to_vec();
        let mut out = Vec::new();
        take_complete_lines(&mut buf, &mut out);
        assert_eq!(out, vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        assert_eq!(buf, b"{\"c\"".to_vec(), "partial line stays buffered");
        // No newline: nothing taken
        take_complete_lines(&mut buf, &mut out);
        assert_eq!(out.len(), 2);
        // Invalid UTF-8 / truncated JSON lines are passed through and later skipped by serde
        let mut buf = vec![0xff, 0xfe, b'\n', b'{', b'\n'];
        let mut out = Vec::new();
        take_complete_lines(&mut buf, &mut out);
        assert_eq!(out.len(), 2);
        assert!(buf.is_empty());
        assert!(out.iter().all(|l| serde_json::from_slice::<Value>(l).is_err()));
        // Many complete lines larger in total than the cap leave nothing behind
        let line = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(1024));
        let mut buf = line.repeat(MAX_PARTIAL_LINE / 1024 + 8).into_bytes();
        let mut out = Vec::new();
        take_complete_lines(&mut buf, &mut out);
        assert!(buf.is_empty() && out.len() > MAX_PARTIAL_LINE / 1100);
    }

    #[test]
    fn test_eval_math_expr_comprehensive() {
        assert_eq!(eval_math_expr("160 * 24"), Some("3840".into()));
        assert_eq!(eval_math_expr("(1920 + 1920) / 2"), Some("1920".into()));
        assert_eq!(eval_math_expr("2^10"), Some("1024".into()));
        assert_eq!(eval_math_expr("sqrt(144)"), Some("12".into()));
        assert_eq!(eval_math_expr("10 % 3"), Some("1".into()));
        assert_eq!(eval_math_expr("not math"), None);
        assert_eq!(eval_math_expr("1 / 0"), None);
    }

    #[test]
    fn test_parse_wire_reply_search_and_home() {
        let v = json!({
            "id": 7, "ok": true, "q": "plan", "cat": "all",
            "best": {"type": "file", "key": "file:/tmp/a.txt", "name": "a.txt", "path": "/tmp/a.txt", "dir": "/tmp", "size": 12},
            "groups": [{"cat": "apps", "title": "Apps", "items": [{"type": "app", "key": "app:x", "name": "X"}], "more": 2}],
            "items": [], "state": "idle", "took_ms": 0.42
        });
        let Some(SearchReply::Search { id, resp }) = parse_wire_reply(&v) else {
            panic!("expected Search reply");
        };
        assert_eq!(id, 7);
        assert_eq!(resp.best.as_ref().unwrap().name, "a.txt");
        assert_eq!(resp.groups.len(), 1);
        assert_eq!(resp.groups[0].more, 2);
    }
}
