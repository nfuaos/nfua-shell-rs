//! Inline completion and semantic/fuzzy suggestions matching `nfua-run/complete.py`.
//!
//! - `Completer::complete(text)`: history -> path completion -> names.toml / .desktop / $PATH ->
//!   .desktop Name= -> mounted drive labels.
//! - `Completer::suggest(text, limit, fuzzy)`: ranked semantic matches for live dropdown popup
//!   and ErrorBox `"Did you mean…?"` suggestions.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::fuzzy::{self, exec_hint, exec_program, Candidate, Source};
use crate::resolver::{expand_path, Context};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    pub detail: String,
    pub run_text: String,
    pub kind: String,
}

fn unescape_mount(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(|&b| (b'0'..=b'7').contains(&b))
        {
            if let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4]) {
                if let Ok(v) = u8::from_str_radix(oct, 8) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn explorer_letters(ctx: &Context) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let p = Path::new(&ctx.xdg_config()).join("nfua/explorer/config.json");
    let Ok(raw) = fs::read_to_string(&p) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    if let Some(letters) = val.get("letters").and_then(Value::as_object) {
        for (k, v) in letters {
            if let Some(vs) = v.as_str() {
                let clean = vs.trim_end_matches([':', '/']).to_ascii_uppercase();
                if !clean.is_empty() {
                    out.insert(k.to_ascii_lowercase(), format!("{clean}:"));
                }
            }
        }
    }
    out
}

/// Mounted removable/data drives under `/run/media/`, `/media/`, `/mnt/`.
pub fn mounted_drives(ctx: &Context) -> Vec<(String, String)> {
    let mounts_file = ctx
        .env
        .get("NFUA_RUN_MOUNTS")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/proc/self/mounts");
    let letters = explorer_letters(ctx);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let Ok(raw) = fs::read_to_string(mounts_file) else {
        return out;
    };
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let src = unescape_mount(parts[0]);
        let mp = unescape_mount(parts[1]);
        let fstype = parts[2];
        if matches!(
            fstype,
            "autofs" | "proc" | "sysfs" | "tmpfs" | "devtmpfs" | "cgroup2" | "overlay"
        ) {
            continue;
        }
        if !(mp.starts_with("/run/media/") || mp.starts_with("/media/") || mp.starts_with("/mnt/")) {
            continue;
        }
        if mp == "/mnt" || !seen.insert(mp.clone()) {
            continue;
        }
        let name = Path::new(mp.trim_end_matches('/'))
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&mp);
        let letter = letters
            .get(&name.to_ascii_lowercase())
            .or_else(|| letters.get(&mp.to_ascii_lowercase()))
            .or_else(|| letters.get(&src.to_ascii_lowercase()));
        let label = match letter {
            Some(l) => format!("{name} ({l})"),
            None => name.to_string(),
        };
        out.push((label, mp));
    }
    out
}

pub struct Completer {
    history: Vec<String>,
    names_cache: Option<Vec<String>>,
    name_set_cache: Option<HashSet<String>>,
    drives_cache: Option<Vec<(String, String)>>,
    cmds_cache: Option<Vec<String>>,
    live_cache: Option<Vec<Candidate>>,
}

impl Completer {
    pub fn new(history: Vec<String>) -> Self {
        Self {
            history,
            names_cache: None,
            name_set_cache: None,
            drives_cache: None,
            cmds_cache: None,
            live_cache: None,
        }
    }

    /// Static candidate index for the live dropdown (`.desktop` apps by Name + Exec, aliases,
    /// drives, `$PATH` commands). Built once, lazily, on the first keystroke.
    fn live_index(&mut self, ctx: &mut Context) -> &[Candidate] {
        if self.live_cache.is_none() {
            let mut out: Vec<Candidate> = Vec::new();
            let mut programs: HashSet<String> = HashSet::new();
            for e in ctx.desktop_entries().iter().filter(|e| !e.no_display) {
                let name = if e.name.is_empty() { e.id.clone() } else { e.name.clone() };
                let prog = exec_program(&e.exec);
                let mut keys = vec![name.clone()];
                if !prog.is_empty() {
                    keys.push(prog.clone());
                    programs.insert(prog.to_ascii_lowercase());
                }
                keys.push(e.id.clone());
                let weak_from = keys.len();
                if !e.generic_name.is_empty() {
                    keys.push(e.generic_name.clone());
                }
                keys.extend(
                    e.keywords
                        .split(';')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(String::from),
                );
                let hint = exec_hint(&e.exec);
                out.push(Candidate {
                    label: name,
                    hint: if hint.is_empty() { e.id.clone() } else { hint },
                    run_text: e.id.clone(),
                    keys,
                    weak_from,
                    source: Source::App,
                });
            }
            let mut rows: Vec<(String, String, String)> = Vec::new();
            if let Some(map) = ctx.section("names") {
                for (alias, v) in map {
                    let Some(spec) = v.as_object() else { continue };
                    if spec.contains_key("unavailable") {
                        continue;
                    }
                    let app_key = spec.get("app").and_then(Value::as_str).unwrap_or("").to_string();
                    let page = spec.get("page").and_then(Value::as_str).unwrap_or("");
                    let hint = if !page.is_empty() {
                        page.to_string()
                    } else if !app_key.is_empty() {
                        app_key.clone()
                    } else {
                        "Command alias".to_string()
                    };
                    rows.push((alias.clone(), app_key, hint));
                }
            }
            rows.sort();
            for (alias, app_key, hint) in rows {
                if !app_key.is_empty() && ctx.app(&app_key).is_none() {
                    continue;
                }
                out.push(Candidate {
                    label: alias.clone(),
                    hint,
                    run_text: alias.clone(),
                    keys: vec![alias],
                    weak_from: usize::MAX,
                    source: Source::Alias,
                });
            }
            for (label, mp) in self.drives(ctx).to_vec() {
                let base = Path::new(mp.trim_end_matches('/'))
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                out.push(Candidate {
                    label: label.clone(),
                    hint: mp.clone(),
                    run_text: mp,
                    keys: vec![label, base],
                    weak_from: usize::MAX,
                    source: Source::Drive,
                });
            }
            for cmd in self.path_commands(ctx).to_vec() {
                if programs.contains(&cmd.to_ascii_lowercase()) {
                    continue; // the app row already carries this program
                }
                out.push(Candidate {
                    label: cmd.clone(),
                    hint: "Command".into(),
                    run_text: cmd.clone(),
                    keys: vec![cmd],
                    weak_from: usize::MAX,
                    source: Source::Command,
                });
            }
            self.live_cache = Some(out);
        }
        self.live_cache.as_deref().unwrap_or(&[])
    }

    /// Live fuzzy dropdown rows for `text`: recent Run history first, then `.desktop` apps,
    /// aliases, drives and `$PATH` commands, ranked by `fuzzy::rank`.
    pub fn live_suggest(&mut self, text: &str, ctx: &mut Context, limit: usize) -> Vec<Suggestion> {
        let q = text.trim();
        if q.is_empty()
            || q.contains('/')
            || q.starts_with('~')
            || q.starts_with('$')
            || q.starts_with("\\\\")
        {
            return Vec::new();
        }
        let mut cands: Vec<Candidate> = self
            .history
            .iter()
            .filter(|h| !h.trim().is_empty() && !h.trim().eq_ignore_ascii_case(q))
            .map(|h| Candidate {
                label: h.clone(),
                hint: "Recent".into(),
                run_text: h.clone(),
                keys: vec![h.clone()],
                weak_from: usize::MAX,
                source: Source::History,
            })
            .collect();
        cands.extend(self.live_index(ctx).iter().cloned());
        fuzzy::rank(q, &cands, limit)
            .into_iter()
            .map(|i| {
                let c = &cands[i];
                Suggestion {
                    label: c.label.clone(),
                    detail: c.hint.clone(),
                    run_text: c.run_text.clone(),
                    kind: c.source.kind().into(),
                }
            })
            .collect()
    }

    pub fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
    }

    fn drives(&mut self, ctx: &Context) -> &[(String, String)] {
        if self.drives_cache.is_none() {
            self.drives_cache = Some(mounted_drives(ctx));
        }
        self.drives_cache.as_deref().unwrap_or(&[])
    }

    fn path_commands(&mut self, ctx: &Context) -> &[String] {
        if self.cmds_cache.is_none() {
            let mut cmds = HashSet::new();
            let path_var = ctx.env.get("PATH").map(String::as_str).unwrap_or("");
            for d in path_var.split(':') {
                let dir = if d.is_empty() { "." } else { d };
                if let Ok(rd) = fs::read_dir(dir) {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if !name.starts_with('.') {
                            cmds.insert(name);
                        }
                    }
                }
            }
            let mut v: Vec<String> = cmds.into_iter().collect();
            v.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
            self.cmds_cache = Some(v);
        }
        self.cmds_cache.as_deref().unwrap_or(&[])
    }

    fn names(&mut self, ctx: &mut Context) -> &[String] {
        if self.names_cache.is_none() {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            let mut add = |n: String| {
                if !n.is_empty() && seen.insert(n.clone()) {
                    out.push(n);
                }
            };
            if let Some(map) = ctx.section("names") {
                let mut ks: Vec<String> = map.keys().cloned().collect();
                ks.sort_by_key(|k| k.len());
                for k in ks {
                    add(k);
                }
            }
            let desktop_ids: Vec<String> = ctx
                .desktop_entries()
                .iter()
                .filter(|e| !e.no_display)
                .map(|e| e.id.to_ascii_lowercase())
                .collect();
            for id in desktop_ids {
                add(id);
            }
            let pcmds: Vec<String> = self.path_commands(ctx).to_vec();
            for c in pcmds {
                add(c);
            }
            let lower_set: HashSet<String> = out.iter().map(|n| n.to_ascii_lowercase()).collect();
            self.name_set_cache = Some(lower_set);
            self.names_cache = Some(out);
        }
        self.names_cache.as_deref().unwrap_or(&[])
    }

    /// Return an inline completion candidate starting with `text` (case-insensitive), or `None`.
    pub fn complete(&mut self, text: &str, ctx: &mut Context) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        let low = text.to_ascii_lowercase();
        if self.history.iter().any(|h| h.to_ascii_lowercase() == low) {
            return None;
        }
        for h in &self.history {
            if h.to_ascii_lowercase().starts_with(&low) && h.len() > text.len() {
                return Some(h.clone());
            }
        }
        if text.contains('/') || text.starts_with('~') || text.starts_with('$') {
            return complete_path(text, ctx);
        }
        if text.contains(' ') {
            return None;
        }
        let _ = self.names(ctx);
        if self
            .name_set_cache
            .as_ref()
            .is_some_and(|set| set.contains(&low))
        {
            return None;
        }
        for n in self.names(ctx) {
            if n.to_ascii_lowercase().starts_with(&low) && n.len() > text.len() {
                return Some(n.clone());
            }
        }
        for e in ctx.desktop_entries() {
            if e.no_display {
                continue;
            }
            if e.name.to_ascii_lowercase().starts_with(&low) && e.name.len() > text.len() {
                return Some(e.name.clone());
            }
        }
        for (label, _mp) in self.drives(ctx) {
            if label.to_ascii_lowercase().starts_with(&low) && label.len() > text.len() {
                return Some(label.clone());
            }
        }
        None
    }

    /// Semantic (and optionally fuzzy) suggestions matching `complete.py::Completer::suggest`.
    pub fn suggest(
        &mut self,
        text: &str,
        ctx: &mut Context,
        limit: usize,
        fuzzy: bool,
    ) -> Vec<Suggestion> {
        let q = text.trim();
        if q.chars().count() < 2
            || q.contains('/')
            || q.starts_with('~')
            || q.starts_with('$')
            || q.starts_with("\\\\")
        {
            return Vec::new();
        }
        let low = q.to_ascii_lowercase();
        let mut scored: Vec<(u8, String, Suggestion)> = Vec::new();
        let mut seen_run = HashSet::new();

        let mut add = |scored: &mut Vec<(u8, String, Suggestion)>,
                       score: u8,
                       label: String,
                       detail: String,
                       run_text: String,
                       kind: &str| {
            let key = run_text.to_ascii_lowercase();
            if seen_run.insert(key) {
                let sort_k = label.to_ascii_lowercase();
                scored.push((
                    score,
                    sort_k,
                    Suggestion {
                        label,
                        detail,
                        run_text,
                        kind: kind.into(),
                    },
                ));
            }
        };

        let entries = ctx.desktop_entries().to_vec();
        for e in &entries {
            if e.no_display {
                continue;
            }
            let name = if e.name.is_empty() {
                e.id.clone()
            } else {
                e.name.clone()
            };
            let nlow = name.to_ascii_lowercase();
            let dlow = e.id.to_ascii_lowercase();
            let glow = e.generic_name.to_ascii_lowercase();
            let klows: Vec<String> = e
                .keywords
                .split(';')
                .map(|k| k.trim().to_ascii_lowercase())
                .filter(|k| !k.is_empty())
                .collect();

            let score = if nlow == low || dlow == low {
                Some(0)
            } else if nlow.starts_with(&low) || dlow.starts_with(&low) {
                Some(1)
            } else if nlow.split_whitespace().any(|w| w.starts_with(&low)) {
                Some(2)
            } else if nlow.contains(&low) || dlow.contains(&low) {
                Some(3)
            } else if klows.iter().any(|k| k == &low) || glow == low {
                Some(4)
            } else if klows.iter().any(|k| k.contains(&low))
                || (!glow.is_empty() && glow.contains(&low))
            {
                Some(5)
            } else {
                None
            };
            if let Some(sc) = score {
                let detail = if e.generic_name.is_empty() {
                    e.id.clone()
                } else {
                    e.generic_name.clone()
                };
                add(&mut scored, sc, name, detail, e.id.clone(), "launcher");
            }
        }

        let drives = self.drives(ctx).to_vec();
        for (label, mp) in &drives {
            let llow = label.to_ascii_lowercase();
            let base = Path::new(mp.trim_end_matches('/'))
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let score = if llow == low || base == low {
                Some(0)
            } else if llow.starts_with(&low) || base.starts_with(&low) {
                Some(1)
            } else if llow.contains(&low) {
                Some(3)
            } else {
                None
            };
            if let Some(sc) = score {
                add(&mut scored, sc, label.clone(), mp.clone(), mp.clone(), "drive");
            }
        }

        let alias_specs: Vec<(String, String, String)> = ctx
            .section("names")
            .map(|m| {
                let mut rows = Vec::new();
                for (alias, v) in m {
                    if let Some(spec) = v.as_object() {
                        if spec.contains_key("unavailable") {
                            continue;
                        }
                        let app_key = spec
                            .get("app")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let page = spec
                            .get("page")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        rows.push((alias.clone(), app_key, page));
                    }
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                rows
            })
            .unwrap_or_default();

        for (alias, app_key, page) in &alias_specs {
            if !app_key.is_empty() && ctx.app(app_key).is_none() {
                continue;
            }
            let alow = alias.to_ascii_lowercase();
            if alow == low {
                continue;
            }
            let detail = if !page.is_empty() {
                page.clone()
            } else if !app_key.is_empty() {
                app_key.clone()
            } else {
                "Command alias".into()
            };
            if alow.starts_with(&low) {
                add(&mut scored, 2, alias.clone(), detail, alias.clone(), "alias");
            } else if alow.contains(&low) {
                add(&mut scored, 6, alias.clone(), detail, alias.clone(), "alias");
            }
        }

        if fuzzy && scored.len() < limit {
            let mut pool: HashMap<String, (String, String, String, &'static str)> = HashMap::new();
            for e in &entries {
                if !e.no_display {
                    let name = if e.name.is_empty() {
                        e.id.clone()
                    } else {
                        e.name.clone()
                    };
                    let det = if e.generic_name.is_empty() {
                        e.id.clone()
                    } else {
                        e.generic_name.clone()
                    };
                    pool.entry(name.to_ascii_lowercase()).or_insert_with(|| {
                        (name.clone(), det.clone(), e.id.clone(), "launcher")
                    });
                    pool.entry(e.id.to_ascii_lowercase()).or_insert_with(|| {
                        (name, det, e.id.clone(), "launcher")
                    });
                }
            }
            for (label, mp) in &drives {
                let base = Path::new(mp.trim_end_matches('/'))
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                pool.entry(base)
                    .or_insert_with(|| (label.clone(), mp.clone(), mp.clone(), "drive"));
            }
            for (alias, app_key, page) in &alias_specs {
                if !app_key.is_empty() && ctx.app(app_key).is_none() {
                    continue;
                }
                let det = if !page.is_empty() {
                    page.clone()
                } else if !app_key.is_empty() {
                    app_key.clone()
                } else {
                    "Alias".into()
                };
                pool.entry(alias.to_ascii_lowercase())
                    .or_insert_with(|| (alias.clone(), det, alias.clone(), "alias"));
            }
            let pcmds: Vec<String> = self.path_commands(ctx).to_vec();
            for cmd in pcmds {
                pool.entry(cmd.to_ascii_lowercase()).or_insert_with(|| {
                    (cmd.clone(), "Command on PATH".into(), cmd, "command")
                });
            }

            let mut fuzzy_hits: Vec<(f32, String)> = Vec::new();
            for k in pool.keys() {
                let r = similarity_ratio(&low, k);
                if r >= 0.55 {
                    fuzzy_hits.push((r, k.clone()));
                }
            }
            fuzzy_hits.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });
            for (_r, hit) in fuzzy_hits.into_iter().take(limit * 2) {
                if let Some((lbl, det, rt, knd)) = pool.get(&hit) {
                    add(&mut scored, 8, lbl.clone(), det.clone(), rt.clone(), knd);
                }
            }
        }

        scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().take(limit).map(|x| x.2).collect()
    }
}

pub fn suggest_for_miss(text: &str, ctx: &mut Context, limit: usize) -> Vec<Suggestion> {
    let mut c = Completer::new(Vec::new());
    c.suggest(text, ctx, limit, true)
}

fn complete_path(text: &str, ctx: &Context) -> Option<String> {
    let (head, part) = match text.rfind('/') {
        Some(idx) => (&text[..idx], &text[idx + 1..]),
        None => {
            if text.starts_with('~') {
                return None;
            }
            ("", text)
        }
    };
    let folder = if !head.is_empty() || text.starts_with('/') {
        expand_path(if head.is_empty() { "/" } else { head }, ctx)
    } else {
        ctx.home.clone()
    };
    let Ok(rd) = fs::read_dir(&folder) else {
        return None;
    };
    let mut entries: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort_by(|a, b| {
        a.starts_with('.')
            .cmp(&b.starts_with('.'))
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
    });
    if !part.starts_with('.') {
        entries.retain(|e| !e.starts_with('.'));
    }
    for e in &entries {
        if e.starts_with(part) && e.len() > part.len() {
            return Some(format!("{head}/{e}"));
        }
    }
    let lp = part.to_ascii_lowercase();
    for e in &entries {
        if e.to_ascii_lowercase().starts_with(&lp) && e.len() > part.len() {
            return Some(format!("{head}/{e}"));
        }
    }
    None
}

/// Ratcliff/Obershelp-style longest-common-substring similarity ratio (matching Python `difflib`).
fn similarity_ratio(a: &str, b: &str) -> f32 {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let total = av.len() + bv.len();
    if total == 0 {
        return 1.0;
    }
    // Quick length upper bound
    let min_len = av.len().min(bv.len());
    if ((2 * min_len) as f32) / (total as f32) < 0.55 {
        return 0.0;
    }
    let matches = lcs_match_count(&av, &bv);
    (2.0 * matches as f32) / (total as f32)
}

fn lcs_match_count(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let mut best_len = 0usize;
    let mut best_i = 0usize;
    let mut best_j = 0usize;
    let mut dp = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        for j in (0..b.len()).rev() {
            if ca == b[j] {
                dp[j + 1] = dp[j] + 1;
                if dp[j + 1] > best_len {
                    best_len = dp[j + 1];
                    best_i = i + 1 - best_len;
                    best_j = j + 1 - best_len;
                }
            } else {
                dp[j + 1] = 0;
            }
        }
    }
    if best_len == 0 {
        return 0;
    }
    best_len
        + lcs_match_count(&a[..best_i], &b[..best_j])
        + lcs_match_count(&a[best_i + best_len..], &b[best_j + best_len..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inline_history_and_fuzzy_miss() {
        let mut ctx = Context::new();
        let mut c = Completer::new(vec!["notepad ~/todo.txt".into(), "taskmgr".into()]);
        assert_eq!(
            c.complete("note", &mut ctx).as_deref(),
            Some("notepad ~/todo.txt")
        );
        // Exact match returns None (nothing to append)
        assert_eq!(c.complete("taskmgr", &mut ctx), None);

        let misses = suggest_for_miss("notepd", &mut ctx, 3);
        assert!(!misses.is_empty());
    }

    fn sandbox_ctx(tag: &str) -> (Context, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("nfua-run-live-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let apps = root.join("data/applications");
        let bin = root.join("bin");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            apps.join("org.example.TextPad.desktop"),
            "[Desktop Entry]\nType=Application\nName=Text Pad\nExec=/usr/bin/textpad-bin %F\n",
        )
        .unwrap();
        fs::write(
            apps.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden Tool\nExec=hidden-tool\nNoDisplay=true\n",
        )
        .unwrap();
        for name in ["textpad-bin", "texture-gen", "tetris-cli", "ztool"] {
            let f = bin.join(name);
            fs::write(&f, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = HashMap::new();
        env.insert("HOME".into(), root.to_string_lossy().into_owned());
        env.insert("XDG_CONFIG_HOME".into(), root.join("cfg").to_string_lossy().into_owned());
        env.insert("XDG_DATA_HOME".into(), root.join("data").to_string_lossy().into_owned());
        env.insert("XDG_DATA_DIRS".into(), root.join("none").to_string_lossy().into_owned());
        env.insert("PATH".into(), bin.to_string_lossy().into_owned());
        env.insert("NFUA_RUN_MOUNTS".into(), root.join("no-mounts").to_string_lossy().into_owned());
        (Context::from_env(env, None), root)
    }

    #[test]
    fn live_suggest_history_first_apps_by_exec_and_path_commands() {
        let (mut ctx, root) = sandbox_ctx("rank");
        let mut c = Completer::new(vec!["texture-gen --fast".into(), "ztool".into()]);
        let t0 = std::time::Instant::now();
        let rows = c.live_suggest("tex", &mut ctx, 6);
        assert!(t0.elapsed().as_millis() < 500, "first keystroke index too slow");
        assert!(!rows.is_empty() && rows.len() <= 6);
        assert_eq!(rows[0].kind, "history");
        assert_eq!(rows[0].run_text, "texture-gen --fast");
        // The app is found and its PATH twin is folded into the app row.
        let app = rows.iter().find(|r| r.kind == "launcher").expect("app row");
        assert_eq!(app.label, "Text Pad");
        assert_eq!(app.detail, "textpad-bin");
        assert!(!rows.iter().any(|r| r.kind == "command" && r.run_text == "textpad-bin"));
        assert!(rows.iter().any(|r| r.kind == "command" && r.run_text == "texture-gen"));
        assert!(!rows.iter().any(|r| r.label == "Hidden Tool"));
        // Exec name matches too, and a scattered subsequence still finds the program.
        assert!(c.live_suggest("textpad-b", &mut ctx, 6).iter().any(|r| r.label == "Text Pad"));
        assert!(c.live_suggest("ttrs", &mut ctx, 6).iter().any(|r| r.run_text == "tetris-cli"));
        // Paths and empty input give no dropdown.
        assert!(c.live_suggest("", &mut ctx, 6).is_empty());
        assert!(c.live_suggest("/usr/b", &mut ctx, 6).is_empty());
        assert!(c.live_suggest("~/x", &mut ctx, 6).is_empty());
        let _ = fs::remove_dir_all(root);
    }
}
