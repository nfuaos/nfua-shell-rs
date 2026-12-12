//! Icon slot catalog mirroring `nfua_studio/catalog.py`.
//!
//! Discovers app manifests (`<apps>/<app>/assets/slots.json`) plus shared slots,
//! groups them into areas, resolves each slot with the user layer first, and supports
//! filtering, searching, counts, and JSON listings.

use crate::userlayer::{self, ChoiceEntry};
use nfua_common_rs::{i18n, paths};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const SHARED_APP: &str = "shared";
pub const THIRD_PARTY: &str = "thirdparty";

pub const AREAS: &[(&str, &str, &[&str])] = &[
    (
        "taskbar",
        "Taskbar & tray",
        &[
            "taskbar",
            "tray",
            "clock",
            "osd",
            "network",
            "notifications",
            "actioncenter",
            "clipboard",
            "alttab",
            "dictate",
            "voice",
        ],
    ),
    (
        "start",
        "Start menu & search",
        &["startmenu", "search", "run", "keybinder"],
    ),
    (
        "explorer",
        "Explorer & desktop",
        &["explorer", "desktop", "filedialog", "commander", "fontmgr"],
    ),
    (
        "control",
        "Control Panel",
        &[
            "power", "sound", "firewall", "sharing", "accounts", "sysprop", "devices", "programs",
            "cleanup",
        ],
    ),
    ("settings", "Settings", &["settings", "studio"]),
    (
        "frames",
        "Window frames & sign-in",
        &["frames", "cad", "lockscreen", "greeter", "edge-grab"],
    ),
    (
        "admin",
        "Administrative tools",
        &[
            "services",
            "eventviewer",
            "tasksched",
            "compmgmt",
            "diskmgmt",
            "devmgr",
            "msinfo",
            "regedit",
            "resmon",
            "taskmgr",
            "startup",
        ],
    ),
    (
        "apps",
        "Apps",
        &["calc", "notepad", "paint", "photoviewer", "gamemode"],
    ),
    ("other", "Other apps", &[]),
    ("shared", "Shared symbols", &[SHARED_APP]),
];

pub const STATES: &[&str] = &["user", "assigned", "current", "thirdparty", "fallback", "none"];
pub const FILTERS: &[&str] = &["all", "unassigned", "fallback", "user", "thirdparty"];

pub fn area_title(area: &str) -> &'static str {
    for &(k, t, _) in AREAS {
        if k == area {
            return t;
        }
    }
    "Other apps"
}

pub fn tr_area_title(area: &str) -> &'static str {
    i18n::tr(area_title(area))
}

pub fn area_order(area: &str) -> usize {
    for (i, &(k, _, _)) in AREAS.iter().enumerate() {
        if k == area {
            return i;
        }
    }
    AREAS.len()
}

pub fn state_text(st: &str) -> &'static str {
    match st {
        "user" => "Chosen by you",
        "assigned" => "Assigned in the app",
        "current" => "The app's own picture",
        "thirdparty" => "Old third-party picture (to replace)",
        "fallback" => "Free stand-in (not assigned yet)",
        _ => "Nothing drawn (not assigned yet)",
    }
}

pub fn tr_state_text(st: &str) -> &'static str {
    i18n::tr(state_text(st))
}

pub fn filter_text(flt: &str) -> &'static str {
    match flt {
        "all" => "All icons",
        "unassigned" => "Not assigned yet",
        "fallback" => "Using a stand-in",
        "user" => "Chosen by you",
        "thirdparty" => "Old third-party pictures",
        _ => "All icons",
    }
}

pub fn tr_filter_text(flt: &str) -> &'static str {
    i18n::tr(filter_text(flt))
}

pub fn short_name(app: &str) -> String {
    app.strip_prefix("nfua-").unwrap_or(app).to_string()
}

pub fn area_of(app: &str) -> String {
    let a = short_name(app);
    for &(key, _, members) in AREAS {
        if members.contains(&a.as_str()) {
            return key.to_string();
        }
    }
    "other".to_string()
}

pub fn app_title(app: &str) -> String {
    let a = short_name(app);
    let known = match a.as_str() {
        "taskbar" => Some("Taskbar"),
        "tray" => Some("Tray"),
        "clock" => Some("Clock"),
        "osd" => Some("Volume and brightness indicator"),
        "network" => Some("Network"),
        "actioncenter" | "notifications" => Some("Notification Center"),
        "clipboard" => Some("Clipboard history"),
        "alttab" => Some("Task switcher"),
        "dictate" => Some("Dictation"),
        "voice" => Some("Voice commands"),
        "startmenu" => Some("Start menu"),
        "search" => Some("Search"),
        "run" => Some("Run box"),
        "keybinder" => Some("Keyboard shortcuts"),
        "explorer" => Some("Explorer"),
        "desktop" => Some("Desktop"),
        "filedialog" => Some("Open and Save dialog"),
        "commander" => Some("NFUA Commander"),
        "fontmgr" => Some("Fonts"),
        "power" => Some("Power Options"),
        "sound" => Some("Sound"),
        "firewall" => Some("NFUA Firewall"),
        "sharing" => Some("Folder sharing"),
        "accounts" => Some("User Accounts"),
        "sysprop" => Some("System Properties"),
        "devices" => Some("Devices"),
        "programs" => Some("Installed Programs"),
        "cleanup" => Some("Disk Cleanup"),
        "settings" => Some("Settings"),
        "studio" => Some("NFUA Studio"),
        "frames" => Some("Window frames"),
        "cad" => Some("Security screen"),
        "lockscreen" => Some("Lock screen"),
        "greeter" => Some("Sign-in screen"),
        "services" => Some("Services"),
        "eventviewer" => Some("Event Viewer"),
        "tasksched" => Some("Task Scheduler"),
        "compmgmt" => Some("Computer Management"),
        "diskmgmt" => Some("Disk Management"),
        "devmgr" => Some("Device Manager"),
        "msinfo" => Some("System Information"),
        "regedit" => Some("Registry Editor"),
        "resmon" => Some("Resource Monitor"),
        "taskmgr" => Some("Task Manager"),
        "startup" => Some("NFUA Startup"),
        "calc" => Some("Calculator"),
        "notepad" => Some("Notepad"),
        "paint" => Some("Paint"),
        "photoviewer" => Some("Photo Viewer"),
        "gamemode" => Some("Game Mode"),
        SHARED_APP => Some("Shared symbols"),
        _ => None,
    };
    if let Some(t) = known {
        return t.to_string();
    }
    let clean = a.replace(['-', '_'], " ");
    let mut chars = clean.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

pub fn wanted(state: &str, flt: &str) -> bool {
    match flt {
        "" | "all" => true,
        "unassigned" => matches!(state, "current" | "thirdparty" | "fallback" | "none"),
        "fallback" => matches!(state, "fallback" | "none"),
        other => state == other,
    }
}

/// Resolve the apps directory: `$NFUA_APPS_DIR` (development trees set it themselves), else the
/// per-user install, else the system ones.
pub fn apps_dir() -> Option<PathBuf> {
    if let Ok(v) = env::var("NFUA_APPS_DIR") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    pick_apps_dir(&[
        paths::home_dir().join(".local/share/nfua"),
        PathBuf::from("/usr/share/nfua"),
        PathBuf::from("/usr/lib/nfua"),
    ])
}

/// First candidate that really holds app manifests (`<app>/assets/slots.json`); a folder with only
/// icons or per-app data must not hide the real one behind it. Else the first that exists.
fn pick_apps_dir(candidates: &[PathBuf]) -> Option<PathBuf> {
    let has_manifest = |dir: &Path| {
        fs::read_dir(dir).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.path().join("assets").join("slots.json").is_file())
        })
    };
    candidates
        .iter()
        .find(|c| has_manifest(c))
        .or_else(|| candidates.iter().find(|c| c.is_dir()))
        .cloned()
}

#[derive(Debug, Clone)]
pub struct ResolvedSlot {
    pub step: String, // "user" | "source" | "current" | "fallback" | "none"
    pub kind: String, // "file" | "glyph" | "theme" | "none"
    pub path: Option<PathBuf>,
    pub name: Option<String>,
    pub tint: bool,
}

#[derive(Debug, Clone)]
pub struct Source {
    pub app: String,
    pub area: String,
    pub title: String,
    pub order: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Slot {
    pub id: String,
    pub app: String,
    pub app_title: String,
    pub area: String,
    pub folder: Option<PathBuf>,
    pub root: Option<PathBuf>,
    pub new_name: String,
    pub where_text: String,
    pub sizes: Vec<u32>,
    pub tint: bool,
    pub origin: Option<String>,
    pub current: Option<String>,
    pub source: Option<String>,
    pub fallback: Option<String>,
}

impl Slot {
    pub fn friendly_name(&self) -> String {
        let tail = self.id.split_once('.').map(|(_, t)| t).unwrap_or(&self.id);
        if tail == "app" {
            return self.app_title.clone();
        }
        let first = self
            .where_text
            .split(',')
            .next()
            .unwrap_or("")
            .split('(')
            .next()
            .unwrap_or("")
            .trim();
        if !first.is_empty() && first.chars().count() <= 32 {
            let mut ch = first.chars();
            if let Some(c) = ch.next() {
                return c.to_uppercase().collect::<String>() + ch.as_str();
            }
        }
        let clean = tail.replace(['-', '_'], " ");
        let mut ch = clean.chars();
        match ch.next() {
            Some(c) => c.to_uppercase().collect::<String>() + ch.as_str(),
            None => self.id.clone(),
        }
    }

    pub fn display_friendly_name(&self) -> String {
        i18n::tr_dyn(&self.friendly_name()).into_owned()
    }

    pub fn display_app_title(&self) -> String {
        i18n::tr_dyn(&self.app_title).into_owned()
    }

    pub fn matches(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return true;
        }
        let hay = format!(
            "{} {} {} {} {} {} {} {}",
            self.id,
            self.where_text,
            self.app_title,
            area_title(&self.area),
            i18n::tr_dyn(&self.where_text),
            i18n::tr_dyn(&self.app_title),
            tr_area_title(&self.area),
            self.display_friendly_name()
        )
        .to_lowercase();
        trimmed
            .to_lowercase()
            .split_whitespace()
            .all(|w| hay.contains(w))
    }

    pub fn resolve(
        &self,
        size_opt: Option<u32>,
        tint_opt: Option<bool>,
        choices: &BTreeMap<String, ChoiceEntry>,
    ) -> ResolvedSlot {
        let size = size_opt
            .unwrap_or_else(|| self.sizes.iter().copied().max().unwrap_or(16));

        // 1. User layer choice
        if let Some(ch) = choices.get(&self.id) {
            let eff_tint = tint_opt.or(ch.tint).unwrap_or(self.tint);
            for cand in userlayer::source_candidates(&ch.source) {
                if let Some(p) = userlayer::find_in_source(&cand, size, eff_tint) {
                    return ResolvedSlot {
                        step: "user".into(),
                        kind: "file".into(),
                        path: Some(p),
                        name: None,
                        tint: eff_tint,
                    };
                }
            }
        }

        let eff_tint = tint_opt.unwrap_or(self.tint);

        // 2. Manifest "source"
        if let Some(src) = &self.source {
            for cand in userlayer::source_candidates(src) {
                if let Some(p) = userlayer::find_in_source(&cand, size, eff_tint) {
                    return ResolvedSlot {
                        step: "source".into(),
                        kind: "file".into(),
                        path: Some(p),
                        name: None,
                        tint: eff_tint,
                    };
                }
            }
        }

        // 3. Manifest "current"
        if let Some(cur) = &self.current {
            if let Some(base) = self.root.as_ref().or(self.folder.as_ref()) {
                let p = if Path::new(cur).is_absolute() {
                    PathBuf::from(cur)
                } else {
                    base.join(cur)
                };
                if let Some(found) = userlayer::find_in_source(&p, size, eff_tint) {
                    return ResolvedSlot {
                        step: "current".into(),
                        kind: "file".into(),
                        path: Some(found),
                        name: None,
                        tint: eff_tint,
                    };
                }
                if p.is_file() {
                    return ResolvedSlot {
                        step: "current".into(),
                        kind: "file".into(),
                        path: Some(p),
                        name: None,
                        tint: eff_tint,
                    };
                }
            }
        }

        // 4. Manifest "fallback"
        if let Some(fb) = &self.fallback {
            if let Some(rest) = fb.strip_prefix("fluent:") {
                return ResolvedSlot {
                    step: "fallback".into(),
                    kind: "glyph".into(),
                    path: None,
                    name: Some(rest.to_string()),
                    tint: eff_tint,
                };
            }
            if let Some(rest) = fb.strip_prefix("theme:") {
                let resolved_path = nfua_common_rs::icon_loader::resolve_icon_path(rest, size);
                return ResolvedSlot {
                    step: "fallback".into(),
                    kind: "theme".into(),
                    path: resolved_path,
                    name: Some(rest.to_string()),
                    tint: eff_tint,
                };
            }
            if let Some(rest) = fb.strip_prefix("glyph:") {
                return ResolvedSlot {
                    step: "fallback".into(),
                    kind: "glyph".into(),
                    path: None,
                    name: Some(rest.to_string()),
                    tint: eff_tint,
                };
            }
            return ResolvedSlot {
                step: "fallback".into(),
                kind: "theme".into(),
                path: nfua_common_rs::icon_loader::resolve_icon_path(fb, size),
                name: Some(fb.clone()),
                tint: eff_tint,
            };
        }

        ResolvedSlot {
            step: "none".into(),
            kind: "none".into(),
            path: None,
            name: None,
            tint: eff_tint,
        }
    }

    pub fn state(&self, choices: &BTreeMap<String, ChoiceEntry>) -> &'static str {
        let r = self.resolve(None, None, choices);
        match r.step.as_str() {
            "user" => "user",
            "source" => "assigned",
            "current" => {
                if self.origin.as_deref() == Some(THIRD_PARTY) {
                    "thirdparty"
                } else {
                    "current"
                }
            }
            "fallback" => "fallback",
            _ => "none",
        }
    }

    pub fn as_dict(&self, choices: &BTreeMap<String, ChoiceEntry>) -> Value {
        let r = self.resolve(None, None, choices);
        let ch = choices.get(&self.id).map(ChoiceEntry::to_json);
        let dev_200: Vec<u32> = self.sizes.iter().map(|z| z * 2).collect();
        let st = match r.step.as_str() {
            "user" => "user",
            "source" => "assigned",
            "current" => {
                if self.origin.as_deref() == Some(THIRD_PARTY) {
                    "thirdparty"
                } else {
                    "current"
                }
            }
            "fallback" => "fallback",
            _ => "none",
        };
        json!({
            "id": self.id,
            "app": self.app,
            "app_title": self.app_title,
            "area": self.area,
            "area_title": area_title(&self.area),
            "where": self.where_text,
            "sizes": self.sizes,
            "device_sizes_200": dev_200,
            "tint": self.tint,
            "origin": self.origin,
            "current": self.current,
            "source": self.source,
            "fallback": self.fallback,
            "user": ch,
            "state": st,
            "draws": {
                "step": r.step,
                "kind": r.kind,
                "path": r.path.map(|p| p.to_string_lossy().to_string()),
                "name": r.name,
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub sources: Vec<Source>,
    pub slots: Vec<Slot>,
    pub by_id: HashMap<String, usize>,
    pub problems: Vec<String>,
}

impl Catalog {
    pub fn load(override_apps_dir: Option<&Path>, include_shared: bool) -> Self {
        let mut sources = Vec::new();
        let mut slots: Vec<Slot> = Vec::new();
        let mut by_id: HashMap<String, usize> = HashMap::new();
        let mut problems = Vec::new();
        let mut slot_order_pos: HashMap<String, usize> = HashMap::new();

        let base_opt = override_apps_dir
            .map(PathBuf::from)
            .or_else(apps_dir);

        if let Some(base) = &base_opt {
            for (folder, new_name) in manifest_folders(base) {
                let p = folder.join("assets").join("slots.json");
                match parse_manifest(&p, Some(&folder), Some(&new_name)) {
                    Ok((src, src_slots)) => {
                        for (idx, s) in src_slots.into_iter().enumerate() {
                            if let Some(&prev_idx) = by_id.get(&s.id) {
                                let prev_title = &slots[prev_idx].app_title;
                                problems.push(format!(
                                    "{}: slot id also in {} (first one kept)",
                                    s.id, prev_title
                                ));
                                continue;
                            }
                            let pos = slots.len();
                            slot_order_pos.insert(s.id.clone(), idx);
                            by_id.insert(s.id.clone(), pos);
                            slots.push(s);
                        }
                        sources.push(src);
                    }
                    Err(err) => {
                        problems.push(format!("{new_name}: {err}"));
                    }
                }
            }
        }

        if include_shared {
            if let Some(shared_path) = find_shared_manifest(base_opt.as_deref()) {
                match parse_manifest(&shared_path, None, None) {
                    Ok((src, src_slots)) => {
                        for (idx, s) in src_slots.into_iter().enumerate() {
                            if by_id.contains_key(&s.id) {
                                continue;
                            }
                            let pos = slots.len();
                            slot_order_pos.insert(s.id.clone(), idx);
                            by_id.insert(s.id.clone(), pos);
                            slots.push(s);
                        }
                        sources.push(src);
                    }
                    Err(err) => {
                        problems.push(format!("shared slots: {err}"));
                    }
                }
            }
        }

        slots.sort_by(|a, b| {
            let oa = area_order(&a.area);
            let ob = area_order(&b.area);
            oa.cmp(&ob)
                .then_with(|| a.app_title.to_lowercase().cmp(&b.app_title.to_lowercase()))
                .then_with(|| {
                    slot_order_pos
                        .get(&a.id)
                        .copied()
                        .unwrap_or(0)
                        .cmp(&slot_order_pos.get(&b.id).copied().unwrap_or(0))
                })
        });
        by_id.clear();
        for (i, s) in slots.iter().enumerate() {
            by_id.insert(s.id.clone(), i);
        }

        Self {
            sources,
            slots,
            by_id,
            problems,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn get(&self, sid: &str) -> Option<&Slot> {
        self.by_id.get(sid).map(|&i| &self.slots[i])
    }

    pub fn areas(&self) -> Vec<(&'static str, &'static str, Vec<&Source>)> {
        let mut out = Vec::new();
        for &(key, title, _) in AREAS {
            let mut srcs: Vec<&Source> = self
                .sources
                .iter()
                .filter(|s| s.area == key && !s.order.is_empty())
                .collect();
            srcs.sort_by_key(|a| a.title.to_lowercase());
            if !srcs.is_empty() {
                out.push((key, title, srcs));
            }
        }
        out
    }

    pub fn select<'a>(
        &'a self,
        query: &str,
        flt: &str,
        area: Option<&str>,
        app: Option<&str>,
        choices: &BTreeMap<String, ChoiceEntry>,
    ) -> Vec<&'a Slot> {
        let mut out = Vec::new();
        for s in &self.slots {
            if let Some(a) = area {
                if s.area != a {
                    continue;
                }
            }
            if let Some(ap) = app {
                if s.app != ap {
                    continue;
                }
            }
            if !s.matches(query) {
                continue;
            }
            if !flt.is_empty() && flt != "all" && !wanted(s.state(choices), flt) {
                continue;
            }
            out.push(s);
        }
        out
    }

    pub fn chosen_in(
        &self,
        area: Option<&str>,
        app: Option<&str>,
        choices: &BTreeMap<String, ChoiceEntry>,
    ) -> Vec<String> {
        self.select("", "all", area, app, choices)
            .into_iter()
            .filter(|s| choices.contains_key(&s.id))
            .map(|s| s.id.clone())
            .collect()
    }

    pub fn counts(&self, choices: &BTreeMap<String, ChoiceEntry>) -> BTreeMap<String, usize> {
        let mut c = BTreeMap::new();
        for &st in STATES {
            c.insert(st.to_string(), 0);
        }
        for s in &self.slots {
            *c.entry(s.state(choices).to_string()).or_insert(0) += 1;
        }
        c.insert("slots".into(), self.slots.len());
        c.insert("manifests".into(), self.sources.len());
        c
    }

    pub fn listing(&self, flt: &str, app: Option<&str>) -> Value {
        let choices = userlayer::user_choices();
        let rows: Vec<Value> = self
            .select("", flt, None, app, &choices)
            .into_iter()
            .map(|s| s.as_dict(&choices))
            .collect();
        let mut probs = self.problems.clone();
        probs.extend(userlayer::user_problems());
        json!({
            "file": userlayer::user_file().to_string_lossy(),
            "library_reads_it": true,
            "problems": probs,
            "counts": self.counts(&choices),
            "slots": rows,
        })
    }
}

fn manifest_folders(base: &Path) -> Vec<(PathBuf, String)> {
    let Ok(rd) = fs::read_dir(base) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();

    // Prefer nfua-* over legacy symlinks pointing to the same realpath
    let mut out = Vec::new();
    let mut seen_real: HashSet<PathBuf> = HashSet::new();
    let mut seen_app: HashSet<String> = HashSet::new();

    // Pass 1: nfua-* directories first, Pass 2: everything else
    let mut ordered: Vec<String> = Vec::with_capacity(names.len());
    for n in &names {
        if n.starts_with("nfua-") {
            ordered.push(n.clone());
        }
    }
    for n in &names {
        if !n.starts_with("nfua-") {
            ordered.push(n.clone());
        }
    }

    for n in ordered {
        if n.starts_with('.') || n.ends_with("-dev") {
            continue;
        }
        let d = base.join(&n);
        let slots_p = d.join("assets").join("slots.json");
        if !slots_p.is_file() {
            continue;
        }
        // Skip git worktrees (.git is a file rather than a directory)
        if d.join(".git").is_file() {
            continue;
        }
        let real = fs::canonicalize(&d).unwrap_or_else(|_| d.clone());
        if !seen_real.insert(real) {
            continue;
        }
        let app_id = fs::read_to_string(&slots_p)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("app").and_then(Value::as_str).map(short_name))
            .unwrap_or_else(|| short_name(&n));
        if !seen_app.insert(app_id) {
            continue;
        }
        out.push((d, n));
    }
    out
}

fn find_shared_manifest(apps_base: Option<&Path>) -> Option<PathBuf> {
    if let Ok(v) = env::var("NFUA_SHARED_SLOTS") {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates = Vec::new();
    if let Some(b) = apps_base {
        candidates.push(b.join("nfua-common").join("nfua_common").join("data").join("slots.json"));
    }
    candidates.push(PathBuf::from("/usr/lib/nfua/nfua-common/nfua_common/data/slots.json"));
    candidates.push(PathBuf::from("/usr/share/nfua/slots.json"));
    candidates.into_iter().find(|p| p.is_file())
}

fn parse_manifest(
    path: &Path,
    folder: Option<&Path>,
    new_name: Option<&str>,
) -> Result<(Source, Vec<Slot>), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("assets/slots.json: {e}"))?;
    let val: Value =
        serde_json::from_str(&text).map_err(|e| format!("assets/slots.json: not JSON ({e})"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "assets/slots.json: must be an object".to_string())?;
    let app_raw = obj
        .get("app")
        .and_then(Value::as_str)
        .unwrap_or(SHARED_APP);
    let app = if folder.is_none() {
        SHARED_APP.to_string()
    } else {
        short_name(app_raw)
    };
    let area = area_of(&app);
    let title = app_title(&app);
    let root_rel = obj.get("root").and_then(Value::as_str);
    let manifest_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let root = root_rel
        .map(|r| manifest_dir.join(r))
        .or_else(|| folder.map(PathBuf::from));

    let slots_arr = obj
        .get("slots")
        .and_then(Value::as_array)
        .ok_or_else(|| "assets/slots.json: missing \"slots\" array".to_string())?;

    let mut order = Vec::new();
    let mut out_slots = Vec::new();
    let new_str = new_name.unwrap_or(SHARED_APP).to_string();

    for item in slots_arr {
        let Some(so) = item.as_object() else {
            continue;
        };
        let Some(sid) = so.get("id").and_then(Value::as_str) else {
            continue;
        };
        if sid.is_empty() {
            continue;
        }
        let mut sizes: Vec<u32> = so
            .get("sizes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_u64().map(|n| n as u32))
                    .collect()
            })
            .unwrap_or_else(|| vec![16]);
        if sizes.is_empty() {
            sizes.push(16);
        }
        sizes.sort_unstable();
        sizes.dedup();

        order.push(sid.to_string());
        out_slots.push(Slot {
            id: sid.to_string(),
            app: app.clone(),
            app_title: title.clone(),
            area: area.clone(),
            folder: folder.map(PathBuf::from),
            root: root.clone(),
            new_name: new_str.clone(),
            where_text: so
                .get("where")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            sizes,
            tint: so.get("tint").and_then(Value::as_bool).unwrap_or(false),
            origin: so.get("origin").and_then(Value::as_str).map(String::from),
            current: so.get("current").and_then(Value::as_str).map(String::from),
            source: so.get("source").and_then(Value::as_str).map(String::from),
            fallback: so.get("fallback").and_then(Value::as_str).map(String::from),
        });
    }

    let src = Source {
        app,
        area,
        title,
        order,
    };
    Ok((src, out_slots))
}
