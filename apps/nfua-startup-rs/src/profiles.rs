//! Session profiles: Full / Balanced / Low-RAM / Headless server.
//!
//! Matches `profiles.py` 1:1: hardware recommendations, read-only PSS footprints,
//! target/changes/outdated calculation, backup stack (`profile_backups`), apply, and undo.

use crate::engine::{self, Engine, ItemStatus};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

pub const LOW_RAM_KB: u64 = (4.5 * 1024.0 * 1024.0) as u64;
pub const STREAM_HOST_PACKAGES: &[&str] = &["sunshine"];
pub const BACKUPS_KEPT: usize = 20;

pub const ORDER: &[&str] = &["full", "balanced", "low-ram", "headless"];

pub struct ProfileDef {
    pub id: &'static str,
    pub title: &'static str,
    pub pill_label: &'static str,
    pub desc: &'static str,
    pub off: &'static [&'static str],
    pub was_off: &'static [&'static str],
    pub keep: &'static [&'static str],
    pub notes: &'static [&'static str],
    pub target_mb: Option<u64>,
}

pub const PROFILES: &[ProfileDef] = &[
    ProfileDef {
        id: "full",
        title: "Full",
        pill_label: "Full",
        desc: "Everything as the projects installed it: today's default, for desktops and laptops with 8 GB of memory or more.",
        off: &[],
        was_off: &[],
        keep: &[],
        notes: &[],
        target_mb: None,
    },
    ProfileDef {
        id: "balanced",
        title: "Balanced",
        pill_label: "Balanced",
        desc: "Trim heavy standby preloaders (Photo Viewer, Search flyout, Sticky Notes, Presets, Steam watch) while keeping Start menu, Explorer, Task Manager, Snip and OSD warm.",
        off: &[
            "photoviewer",
            "searchflyout",
            "nfua-presets",
            "nfua-sticky",
            "nfua-games-steam-watch",
        ],
        was_off: &[],
        keep: &[],
        notes: &[],
        target_mb: None,
    },
    ProfileDef {
        id: "low-ram",
        title: "Low-RAM",
        pill_label: "Lite",
        desc: "For computers with 4 GB of memory or less: the warm-standby helpers are not loaded at login; each one still starts on demand the first time it is used (a little slower once).",
        off: &[
            "startmenu",
            "explorer",
            "photoviewer",
            "searchflyout",
            "taskmgr",
            "snipdaemon",
            "nfua-osd",
            "nfua-cad",
            "nfua-presets",
            "nfua-sticky",
            "nfua-games-steam-watch",
        ],
        was_off: &["snipwatch"],
        keep: &["nfua-phonelink", "snipwatch", "nfua-overlay"],
        notes: &[
            "Phone Link is left alone: with no paired phone it exits right after login.",
            "The Snip Print watcher stays on (about 3 MB): without it Print does nothing while a menu, game or VM holds the keyboard. Only the pre-loaded screenshot tool is off; Print starts it.",
            "Overlay hotkeys stay on (~1.5 MB helper); the capture daemon only starts on demand.",
            "Search index memory cap: not set. NFUA Search has no setting for its memory or index size and no --set command; a follow-up for the search project.",
            "Target: an idle shell under 600 MB. The estimate is measured on this computer as it runs now (at its own screen scale); a 4 GB laptop at 100 % should need less, but that is not measured.",
        ],
        target_mb: Some(600),
    },
    ProfileDef {
        id: "headless",
        title: "Headless server",
        pill_label: "Headless",
        desc: "For a streaming or closet server without a monitor: the desktop-only residents do not start; the taskbar, the power-button handler and the lock screen stay.",
        off: &[
            "searchd",
            "searchflyout",
            "nfua-desktop",
            "photoviewer",
            "nfua-phonelink",
            "eventwatcher",
            "nfua-presets",
            "nfua-sticky",
            "nfua-games-steam-watch",
            "nfua-overlay",
        ],
        was_off: &[],
        keep: &["nfua-taskbar", "nfua-power", "nfua-lockscreen"],
        notes: &[],
        target_mb: None,
    },
];

pub fn get(id: &str) -> Option<&'static ProfileDef> {
    PROFILES.iter().find(|p| p.id == id)
}

pub fn title(name: &str) -> &str {
    get(name).map(|p| p.title).unwrap_or(name)
}

pub fn pill_label(name: &str) -> &str {
    get(name).map(|p| p.pill_label).unwrap_or(name)
}

pub fn resolve(name: &str) -> Result<&'static str, String> {
    let k = name
        .trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-");
    let mapped = match k.as_str() {
        "lowram" | "low" | "lite" => "low-ram",
        "headless-server" | "server" | "minimal" => "headless",
        other => other,
    };
    if let Some(p) = get(mapped) {
        return Ok(p.id);
    }
    Err(format!("unknown profile '{name}' (known: {})", ORDER.join(", ")))
}

// ---------------------------------------------------------------------------
// Managed state & target calculation
// ---------------------------------------------------------------------------

pub fn managed(e: &mut Engine) -> Vec<String> {
    let mut want: HashSet<&str> = HashSet::new();
    for p in PROFILES {
        for &id in p.off {
            want.insert(id);
        }
        for &id in p.was_off {
            want.insert(id);
        }
    }
    let items = e.items.clone();
    let mut out = Vec::new();
    for it in &items {
        if want.contains(it.id.as_str()) && e.installed(it) {
            out.push(it.id.clone());
        }
    }
    out
}

pub fn default_of(e: &Engine, iid: &str) -> bool {
    e.cfg
        .get("defaults")
        .and_then(|v| v.get(iid))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

pub fn target(e: &mut Engine, name: &str) -> BTreeMap<String, bool> {
    let off: HashSet<&str> = get(name)
        .map(|p| p.off.iter().copied().collect())
        .unwrap_or_default();
    let ids = managed(e);
    let mut out = BTreeMap::new();
    for iid in ids {
        let on = if off.contains(iid.as_str()) {
            false
        } else {
            default_of(e, &iid)
        };
        out.insert(iid, on);
    }
    out
}

pub fn disk_state(e: &mut Engine) -> BTreeMap<String, bool> {
    let ids = managed(e);
    let mut out = BTreeMap::new();
    for iid in ids {
        if let Ok(it) = e.item(&iid).cloned() {
            let on = e.enabled_on_disk(&it);
            out.insert(iid, on);
        }
    }
    out
}

pub fn changes_for(
    e: &mut Engine,
    name: &str,
    disk_opt: Option<&BTreeMap<String, bool>>,
) -> Vec<(String, bool)> {
    let disk_owned;
    let disk = match disk_opt {
        Some(d) => d,
        None => {
            disk_owned = disk_state(e);
            &disk_owned
        }
    };
    let tgt = target(e, name);
    let mut out = Vec::new();
    for (iid, on) in tgt {
        if disk.get(&iid).copied() != Some(on) {
            out.push((iid, on));
        }
    }
    out
}

pub fn current(e: &mut Engine, disk_opt: Option<&BTreeMap<String, bool>>) -> String {
    let disk_owned;
    let disk = match disk_opt {
        Some(d) => d,
        None => {
            disk_owned = disk_state(e);
            &disk_owned
        }
    };
    let applied = e.cfg.get("profile").and_then(|v| v.as_str()).map(String::from);
    let mut cands: Vec<&str> = Vec::new();
    if let Some(ref ap) = applied {
        if let Some(p) = get(ap) {
            cands.push(p.id);
        }
    }
    for &n in ORDER {
        if !cands.contains(&n) {
            cands.push(n);
        }
    }
    for n in cands {
        let tgt = target(e, n);
        if tgt.iter().all(|(i, &on)| disk.get(i).copied() == Some(on)) {
            return n.to_string();
        }
    }
    "custom".into()
}

#[derive(Debug, Clone)]
pub struct OutdatedInfo {
    pub profile: String,
    pub items: Vec<String>,
}

pub fn outdated(e: &mut Engine, disk_opt: Option<&BTreeMap<String, bool>>) -> Option<OutdatedInfo> {
    let disk_owned;
    let disk = match disk_opt {
        Some(d) => d,
        None => {
            disk_owned = disk_state(e);
            &disk_owned
        }
    };
    let applied = e.cfg.get("profile").and_then(|v| v.as_str())?.to_string();
    let pdef = get(&applied)?;
    let ch = changes_for(e, &applied, Some(disk));
    if ch.is_empty() {
        return None;
    }
    let was: HashSet<&str> = pdef.was_off.iter().copied().collect();
    let off: HashSet<&str> = pdef.off.iter().copied().collect();
    let choices = e.cfg.get("choices").and_then(|v| v.as_object());
    let prev_tgt = e.cfg.get("profile_target").and_then(|v| v.as_object());

    let mut items = Vec::new();
    for (iid, want_on) in ch {
        let prev = prev_tgt.and_then(|m| m.get(&iid)).and_then(|v| v.as_bool());
        if want_on {
            if !was.contains(iid.as_str()) || prev == Some(true) {
                return None;
            }
        } else {
            let in_choices = choices.map(|m| m.contains_key(&iid)).unwrap_or(false);
            if !off.contains(iid.as_str()) || prev == Some(false) || in_choices {
                return None;
            }
        }
        items.push(iid);
    }
    items.sort();
    Some(OutdatedInfo {
        profile: applied,
        items,
    })
}

pub fn reconcile(e: &mut Engine, live: bool) -> Vec<String> {
    let Some(od) = outdated(e, None) else {
        return Vec::new();
    };
    let name = od.profile;
    let tgt = target(e, &name);
    let ch: Vec<(String, bool)> = od
        .items
        .iter()
        .filter_map(|iid| tgt.get(iid).map(|&on| (iid.clone(), on)))
        .collect();
    let disk = disk_state(e);
    let mut pre: HashMap<String, Value> = HashMap::new();
    for (iid, _) in &ch {
        let had = e
            .cfg
            .get("choices")
            .and_then(|v| v.as_object())
            .map(|m| m.contains_key(iid))
            .unwrap_or(false);
        let choice = e
            .cfg
            .get("choices")
            .and_then(|v| v.get(iid))
            .cloned()
            .unwrap_or(Value::Null);
        pre.insert(
            iid.clone(),
            json!({
                "on": disk.get(iid).copied().unwrap_or(false),
                "choice": choice,
                "had_choice": had,
            }),
        );
    }

    let report = e.apply_unlocked(&ch, live);
    let failed: HashSet<String> = report
        .iter()
        .filter(|(_, m)| m.starts_with("failed"))
        .map(|(i, _)| i.clone())
        .collect();
    let done: Vec<String> = ch
        .iter()
        .map(|(i, _)| i.clone())
        .filter(|i| !failed.contains(i))
        .collect();
    if !done.is_empty() {
        if let Some(arr) = e.cfg.get_mut("profile_backups").and_then(|v| v.as_array_mut()) {
            if let Some(last) = arr.last_mut().and_then(|v| v.as_object_mut()) {
                let items_obj = last
                    .entry("items")
                    .or_insert_with(|| json!({}))
                    .as_object_mut();
                if let Some(io) = items_obj {
                    for iid in &done {
                        if let Some(rec) = pre.get(iid) {
                            io.entry(iid.clone()).or_insert_with(|| rec.clone());
                        }
                    }
                }
            }
        }
        let mut prev_tgt = e
            .cfg
            .get("profile_target")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        for iid in &done {
            if let Some(&v) = tgt.get(iid) {
                prev_tgt.insert(iid.clone(), json!(v));
            }
        }
        if let Some(obj) = e.cfg.as_object_mut() {
            obj.insert("profile_target".into(), Value::Object(prev_tgt));
        }
        e.note(&format!(
            "Session profile {} reconciled ({} item(s): {})",
            title(&name),
            done.len(),
            done.join(", ")
        ));
        let _ = e.save_config();
    }
    done
}

pub fn asks(e: &Engine, changes: &[(String, bool)]) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for (iid, on) in changes {
        if let Ok(it) = e.item(iid) {
            let lines = engine::asks_first(it, *on, false);
            if !lines.is_empty() {
                out.push((iid.clone(), lines));
            }
        }
    }
    out
}

pub fn backups(e: &Engine) -> Vec<Value> {
    e.cfg
        .get("profile_backups")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Hardware recommendation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Recommend {
    pub profile: &'static str,
    pub reasons: Vec<String>,
}

pub fn mem_total_kb(sysroot: &Path) -> Option<u64> {
    let txt = fs::read_to_string(sysroot.join("proc/meminfo")).ok()?;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

pub fn outputs(sysroot: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let drm = sysroot.join("sys/class/drm");
    let Ok(entries) = fs::read_dir(&drm) else {
        return out;
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || !name.contains('-') {
            continue;
        }
        let status_p = ent.path().join("status");
        if status_p.is_file() {
            let s = fs::read_to_string(&status_p)
                .unwrap_or_default()
                .trim()
                .to_string();
            out.insert(name, s);
        }
    }
    out
}

pub fn stream_host(sysroot: &Path) -> Option<&'static str> {
    for &name in STREAM_HOST_PACKAGES {
        for rel in [
            format!("var/lib/dpkg/info/{name}.list"),
            format!("usr/bin/{name}"),
            format!("usr/local/bin/{name}"),
        ] {
            if sysroot.join(&rel).exists() {
                return Some(name);
            }
        }
    }
    None
}

pub fn recommend(sysroot: &Path) -> Recommend {
    let kb = mem_total_kb(sysroot);
    let outs = outputs(sysroot);
    let host = stream_host(sysroot);
    let mut reasons = Vec::new();
    let mut headless = false;

    if !outs.is_empty() && !outs.values().any(|v| v == "connected") {
        headless = true;
        reasons.push(format!(
            "no display connected ({} outputs, none connected)",
            outs.len()
        ));
    }
    if host.is_some() {
        headless = true;
        reasons.push("a game-streaming host is installed".into());
    }
    let low = kb.map(|k| k <= LOW_RAM_KB).unwrap_or(false);
    if let Some(k) = kb {
        let gb = k as f64 / 1024.0 / 1024.0;
        reasons.push(format!(
            "{gb:.1} GB of memory{}",
            if low { " (4.5 GB or less)" } else { "" }
        ));
    }
    if !headless && !outs.is_empty() {
        reasons.push("a display is connected".into());
    }
    let profile = if headless {
        "headless"
    } else if low {
        "low-ram"
    } else {
        "full"
    };
    Recommend { profile, reasons }
}

// ---------------------------------------------------------------------------
// Footprints & estimates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Footprint {
    pub mem: Option<u64>,
    pub how: &'static str,
}

fn children_of(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = fs::read_dir(&task_dir) else {
        return out;
    };
    for ent in entries.flatten() {
        if let Ok(txt) = fs::read_to_string(ent.path().join("children")) {
            for tok in txt.split_whitespace() {
                if let Ok(c) = tok.parse::<u32>() {
                    out.push(c);
                }
            }
        }
    }
    out
}

pub fn proc_mem(pid: u32) -> u64 {
    if let Ok(txt) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        let mut kb = 0u64;
        let mut found = false;
        for line in txt.lines() {
            if let Some(rest) = line
                .strip_prefix("Pss:")
                .or_else(|| line.strip_prefix("SwapPss:"))
            {
                if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    kb += n;
                    found = true;
                }
            }
        }
        if found {
            return kb * 1024;
        }
    }
    if let Ok(txt) = fs::read_to_string(format!("/proc/{pid}/status")) {
        for line in txt.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    return n * 1024;
                }
            }
        }
    }
    if let Ok(txt) = fs::read_to_string(format!("/proc/{pid}/statm")) {
        let parts: Vec<&str> = txt.split_whitespace().collect();
        if parts.len() >= 2 {
            if let Ok(pages) = parts[1].parse::<u64>() {
                // SAFETY: `sysconf(_SC_PAGESIZE)` is safe.
                let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
                return pages * ps;
            }
        }
    }
    0
}

pub fn footprints(
    e: &mut Engine,
    status_opt: Option<&BTreeMap<String, ItemStatus>>,
) -> HashMap<String, Footprint> {
    let st_owned;
    let st = match status_opt {
        Some(s) => s,
        None => {
            st_owned = e.status();
            &st_owned
        }
    };
    let (_, costs) = e.load_costs();
    let mut seen: HashSet<u32> = HashSet::new();
    let mut out = HashMap::new();
    for it in &e.items {
        let mut todo: Vec<u32> = st
            .get(&it.id)
            .map(|s| s.pids.iter().map(|p| p.pid).collect())
            .unwrap_or_default();
        let mut mine = Vec::new();
        while let Some(p) = todo.pop() {
            if !seen.insert(p) {
                continue;
            }
            mine.push(p);
            todo.extend(children_of(p));
        }
        if !mine.is_empty() {
            let mem: u64 = mine.iter().map(|&p| proc_mem(p)).sum();
            out.insert(
                it.id.clone(),
                Footprint {
                    mem: Some(mem),
                    how: "measured",
                },
            );
        } else if !it.oneshot {
            if let Some(m) = costs.get(&it.id).and_then(|c| c.mem) {
                out.insert(
                    it.id.clone(),
                    Footprint {
                        mem: Some(m),
                        how: "login record",
                    },
                );
                continue;
            }
            out.insert(
                it.id.clone(),
                Footprint {
                    mem: None,
                    how: "not running",
                },
            );
        } else {
            out.insert(
                it.id.clone(),
                Footprint {
                    mem: None,
                    how: "not running",
                },
            );
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Estimate {
    pub mb: i64,
    pub now_mb: i64,
    pub saved_mb: i64,
    pub unmeasured: Vec<String>,
    pub target_mb: Option<u64>,
}

impl Estimate {
    pub fn to_json(&self) -> Value {
        json!({
            "mb": self.mb,
            "now_mb": self.now_mb,
            "saved_mb": self.saved_mb,
            "unmeasured": self.unmeasured,
            "target_mb": self.target_mb,
        })
    }
}

pub fn estimate(
    e: &mut Engine,
    name: &str,
    fp_opt: Option<&HashMap<String, Footprint>>,
    disk_opt: Option<&BTreeMap<String, bool>>,
) -> Estimate {
    let fp_owned;
    let fp = match fp_opt {
        Some(f) => f,
        None => {
            fp_owned = footprints(e, None);
            &fp_owned
        }
    };
    let tgt = target(e, name);
    let items: Vec<_> = e
        .items
        .iter()
        .filter(|it| !it.user && !it.id.starts_with("other:"))
        .cloned()
        .collect();
    let mut total: i64 = 0;
    let mut now: i64 = 0;
    let mut unmeasured = Vec::new();
    for it in &items {
        let on_now = disk_opt
            .and_then(|d| d.get(&it.id).copied())
            .unwrap_or_else(|| e.enabled_on_disk(it));
        let on = tgt.get(&it.id).copied().unwrap_or(on_now);
        let m = fp.get(&it.id).and_then(|f| f.mem).map(|v| v as i64);
        if on_now {
            if let Some(mv) = m {
                now += mv;
            }
        }
        if on {
            if m.is_none() && !it.oneshot {
                unmeasured.push(it.id.clone());
            }
            total += m.unwrap_or(0);
        }
    }
    let to_mb = |b: i64| (b as f64 / 1048576.0).round() as i64;
    Estimate {
        mb: to_mb(total),
        now_mb: to_mb(now),
        saved_mb: to_mb(now - total),
        unmeasured,
        target_mb: get(name).and_then(|p| p.target_mb),
    }
}

// ---------------------------------------------------------------------------
// Describe & status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UndoInfo {
    pub to: String,
    pub time: String,
    pub profile: String,
}

#[derive(Debug, Clone)]
pub struct ProfileStatus {
    pub current: String,
    pub applied: Option<String>,
    pub recommended: &'static str,
    pub reasons: Vec<String>,
    pub undo: Option<UndoInfo>,
    pub backups: usize,
    pub outdated: Option<OutdatedInfo>,
    pub estimates: Option<BTreeMap<String, Estimate>>,
}

impl ProfileStatus {
    pub fn to_json(&self) -> Value {
        let undo_v = self.undo.as_ref().map(|u| {
            json!({
                "to": u.to,
                "time": u.time,
                "profile": u.profile,
            })
        });
        let od_v = self.outdated.as_ref().map(|o| {
            json!({
                "profile": o.profile,
                "items": o.items,
            })
        });
        let mut obj = Map::new();
        obj.insert("current".into(), json!(self.current));
        obj.insert("applied".into(), json!(self.applied));
        obj.insert("recommended".into(), json!(self.recommended));
        obj.insert("reasons".into(), json!(self.reasons));
        obj.insert("undo".into(), undo_v.unwrap_or(Value::Null));
        obj.insert("backups".into(), json!(self.backups));
        obj.insert("outdated".into(), od_v.unwrap_or(Value::Null));
        if let Some(ref ests) = self.estimates {
            let mut em = Map::new();
            for (k, v) in ests {
                em.insert(k.clone(), v.to_json());
            }
            obj.insert("estimates".into(), Value::Object(em));
        }
        Value::Object(obj)
    }

    pub fn summary_json(&self) -> Value {
        let undo_v = self.undo.as_ref().map(|u| {
            json!({
                "to": u.to,
                "time": u.time,
                "profile": u.profile,
            })
        });
        let od_v = self.outdated.as_ref().map(|o| {
            json!({
                "profile": o.profile,
                "items": o.items,
            })
        });
        json!({
            "current": self.current,
            "applied": self.applied,
            "recommended": self.recommended,
            "reasons": self.reasons,
            "undo": undo_v,
            "outdated": od_v,
        })
    }
}

pub fn status(
    e: &mut Engine,
    fp_opt: Option<&HashMap<String, Footprint>>,
) -> ProfileStatus {
    let disk = disk_state(e);
    let rec = recommend(&e.p.sysroot);
    let b = backups(e);
    let undo = b.last().map(|last| UndoInfo {
        to: last
            .get("from")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        time: last
            .get("time")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        profile: last
            .get("profile")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    });
    let cur = current(e, Some(&disk));
    let od = outdated(e, Some(&disk));
    let applied = e.cfg.get("profile").and_then(|v| v.as_str()).map(String::from);
    let estimates = fp_opt.map(|fp| {
        let mut m = BTreeMap::new();
        for &n in ORDER {
            m.insert(n.to_string(), estimate(e, n, Some(fp), Some(&disk)));
        }
        m
    });
    ProfileStatus {
        current: cur,
        applied,
        recommended: rec.profile,
        reasons: rec.reasons,
        undo,
        backups: b.len(),
        outdated: od,
        estimates,
    }
}

pub fn describe_json(e: &mut Engine, name: &str) -> Value {
    let p = get(name).unwrap();
    let disk = disk_state(e);
    let fp = footprints(e, None);
    let tgt = target(e, name);
    let ids = managed(e);
    let mut rows = Vec::new();
    for iid in ids {
        let Ok(it) = e.item(&iid).cloned() else {
            continue;
        };
        let now_on = disk.get(&iid).copied().unwrap_or(false);
        let prof_on = tgt.get(&iid).copied().unwrap_or(true);
        let f = fp.get(&iid);
        let ask = if prof_on != now_on {
            engine::asks_first(&it, prof_on, false)
        } else {
            Vec::new()
        };
        rows.push(json!({
            "id": iid,
            "name": it.name,
            "now": now_on,
            "profile": prof_on,
            "essential": it.essential,
            "mem": f.and_then(|x| x.mem),
            "how": f.map(|x| x.how).unwrap_or("not running"),
            "asks": ask,
        }));
    }
    let present: HashSet<String> = e.items.iter().map(|i| i.id.clone()).collect();
    let not_here: Vec<&str> = p
        .off
        .iter()
        .copied()
        .filter(|i| !present.contains(*i))
        .collect();
    let keep: Vec<Value> = p
        .keep
        .iter()
        .copied()
        .filter(|i| present.contains(*i))
        .map(|i| json!({ "id": i, "name": e.name_of(i) }))
        .collect();
    let ch = changes_for(e, name, Some(&disk));
    let mut ch_map = Map::new();
    for (k, v) in &ch {
        ch_map.insert(k.clone(), json!(*v));
    }
    let est = estimate(e, name, Some(&fp), Some(&disk));
    json!({
        "id": name,
        "title": p.title,
        "desc": p.desc,
        "items": rows,
        "not_here": not_here,
        "keep": keep,
        "notes": p.notes,
        "changes": Value::Object(ch_map),
        "estimate": est.to_json(),
    })
}

// ---------------------------------------------------------------------------
// Apply & Undo
// ---------------------------------------------------------------------------

pub fn plan_undo(e: &mut Engine) -> Result<(Value, Vec<(String, bool)>), String> {
    let b = backups(e);
    let Some(last) = b.last().cloned() else {
        return Err("no profile backup: nothing to undo".into());
    };
    let disk = disk_state(e);
    let present: HashSet<String> = e.items.iter().map(|i| i.id.clone()).collect();
    let mut ch = Vec::new();
    if let Some(items) = last.get("items").and_then(|v| v.as_object()) {
        for (iid, rec) in items {
            if !present.contains(iid) {
                continue;
            }
            let Some(want) = rec.get("on").and_then(|v| v.as_bool()) else {
                continue;
            };
            let cur_on = if let Some(&d) = disk.get(iid) {
                d
            } else if let Ok(it) = e.item(iid).cloned() {
                e.enabled_on_disk(&it)
            } else {
                continue;
            };
            if cur_on != want {
                ch.push((iid.clone(), want));
            }
        }
    }
    Ok((last, ch))
}

pub type ProfileApplyResult = (Vec<(String, String)>, Vec<(String, bool)>);
pub type ProfileUndoResult = (Vec<(String, String)>, Vec<(String, bool)>, Value);

pub fn apply(
    e: &mut Engine,
    name: &str,
    live: bool,
) -> Result<ProfileApplyResult, String> {
    if let Some(why) = e.agent_readonly_guard() {
        return Err(why);
    }
    let resolved = resolve(name)?;
    e.with_lock(|eng| {
        let disk = disk_state(eng);
        let tgt = target(eng, resolved);
        let ch: Vec<(String, bool)> = tgt
            .iter()
            .filter(|(iid, &on)| disk.get(*iid).copied() != Some(on))
            .map(|(iid, &on)| (iid.clone(), on))
            .collect();
        let tgt_val: Map<String, Value> = tgt.iter().map(|(k, &v)| (k.clone(), json!(v))).collect();
        if ch.is_empty() {
            let cur_prof = eng.cfg.get("profile").and_then(|v| v.as_str());
            let cur_tgt = eng.cfg.get("profile_target").and_then(|v| v.as_object());
            if cur_prof != Some(resolved) || cur_tgt != Some(&tgt_val) {
                if let Some(obj) = eng.cfg.as_object_mut() {
                    obj.insert("profile".into(), json!(resolved));
                    obj.insert("profile_target".into(), Value::Object(tgt_val));
                }
                let _ = eng.save_config();
            }
            return Ok((Vec::new(), ch));
        }

        let prev = current(eng, Some(&disk));
        let mut rec = Map::new();
        for (iid, &on) in &disk {
            let had = eng
                .cfg
                .get("choices")
                .and_then(|v| v.as_object())
                .map(|m| m.contains_key(iid))
                .unwrap_or(false);
            let choice = eng
                .cfg
                .get("choices")
                .and_then(|v| v.get(iid))
                .cloned()
                .unwrap_or(Value::Null);
            rec.insert(
                iid.clone(),
                json!({ "on": on, "choice": choice, "had_choice": had }),
            );
        }

        let mut b = backups(eng);
        b.push(json!({
            "time": engine::now_iso(),
            "profile": resolved,
            "from": prev,
            "from_applied": eng.cfg.get("profile").cloned().unwrap_or(Value::Null),
            "from_target": eng.cfg.get("profile_target").cloned().unwrap_or(Value::Null),
            "items": Value::Object(rec),
        }));
        if b.len() > BACKUPS_KEPT {
            let drop_n = b.len() - BACKUPS_KEPT;
            b.drain(0..drop_n);
        }
        if let Some(obj) = eng.cfg.as_object_mut() {
            obj.insert("profile_backups".into(), Value::Array(b));
            obj.insert("profile".into(), json!(resolved));
            obj.insert("profile_target".into(), Value::Object(tgt_val));
        }
        eng.save_config()?;
        let report = eng.apply_unlocked(&ch, live);
        eng.note(&format!(
            "Session profile {} applied ({} change(s); undo: nfua-startup --profile undo)",
            title(resolved),
            ch.len()
        ));
        let _ = eng.save_config();
        Ok((report, ch))
    })
}

pub fn undo(
    e: &mut Engine,
    live: bool,
) -> Result<ProfileUndoResult, String> {
    if let Some(why) = e.agent_readonly_guard() {
        return Err(why);
    }
    e.with_lock(|eng| {
        let (last, ch) = plan_undo(eng)?;
        let report = if ch.is_empty() {
            Vec::new()
        } else {
            eng.apply_unlocked(&ch, live)
        };
        let failed: HashSet<String> = report
            .iter()
            .filter(|(_, m)| m.starts_with("failed"))
            .map(|(i, _)| i.clone())
            .collect();
        let present: HashSet<String> = eng.items.iter().map(|i| i.id.clone()).collect();
        if let Some(items) = last.get("items").and_then(|v| v.as_object()) {
            if let Some(choices) = eng.cfg.get_mut("choices").and_then(|v| v.as_object_mut()) {
                for (iid, rec) in items {
                    if !present.contains(iid) || failed.contains(iid) {
                        continue;
                    }
                    if rec.get("had_choice").and_then(|v| v.as_bool()).unwrap_or(false) {
                        choices.insert(
                            iid.clone(),
                            rec.get("choice").cloned().unwrap_or(Value::Null),
                        );
                    } else {
                        choices.remove(iid);
                    }
                }
            }
        }
        if failed.is_empty() {
            let mut b = backups(eng);
            b.pop();
            if let Some(obj) = eng.cfg.as_object_mut() {
                obj.insert("profile_backups".into(), Value::Array(b));
                match last.get("from_applied") {
                    Some(v) if !v.is_null() => {
                        obj.insert("profile".into(), v.clone());
                    }
                    _ => {
                        obj.remove("profile");
                    }
                }
                match last.get("from_target") {
                    Some(v) if !v.is_null() => {
                        obj.insert("profile_target".into(), v.clone());
                    }
                    _ => {
                        obj.remove("profile_target");
                    }
                }
            }
        }
        let prof_name = last
            .get("profile")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        eng.note(&format!(
            "Session profile {} undone ({} change(s)){}",
            title(prof_name),
            ch.len(),
            if failed.is_empty() {
                String::new()
            } else {
                format!("; {} failed, the backup is kept", failed.len())
            }
        ));
        let _ = eng.save_config();
        Ok((report, ch, last))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_resolve_aliases_and_unknown() {
        assert_eq!(resolve("Full").unwrap(), "full");
        assert_eq!(resolve("balanced").unwrap(), "balanced");
        assert_eq!(resolve("lite").unwrap(), "low-ram");
        assert_eq!(resolve("low_ram").unwrap(), "low-ram");
        assert_eq!(resolve("Headless Server").unwrap(), "headless");
        assert_eq!(resolve("minimal").unwrap(), "headless");
        assert!(resolve("nonexistent").is_err());
    }

    #[test]
    fn r215_low_ram_keeps_snipwatch() {
        let lr = get("low-ram").unwrap();
        assert!(!lr.off.contains(&"snipwatch"));
        assert!(lr.was_off.contains(&"snipwatch"));
        assert!(lr.keep.contains(&"snipwatch"));
    }
}
