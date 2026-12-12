//! Ranked query engine (`search`, `home`, `find`, `covers`, `snippet`)
//! mirroring `nfua-search/query.py` over the compact in-memory `SearchIndex` and `Catalog`.

use crate::calc;
use crate::power_cmd;
use crate::catalog::{recent_xbel_files, startmenu_usage, Catalog, CatalogItem};
use crate::config::{
    glob_match, kind_cat, scrub_content, strip_markup, SearchConfig, C_DONE, F_DIR, F_HIDDEN,
    F_LINK, F_SKIPPED, KIND_NAMES, K_ARCHIVE, K_CODE, K_DOC, K_FOLDER, K_MUSIC, K_OTHER,
    K_PICTURE, K_PROGRAM, K_VIDEO,
};
use crate::index::{decode_text_bytes, open_ro, SearchIndex};
use crate::mounts::{safe_resolve, MountClass, MountTable};
use crate::textutil::{
    edit_distance, fold, layout_variants, match_quality, query_words, split_words, typo_limit,
    ACRONYM, EXACT, INFIX, NONE, STARTS, WORDS_ANY, WORDS_ORDER,
};
use crate::usage::{now_secs, UsageStore};
use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

const BACKUP_WORDS: &[&str] = &[
    "backup", "backups", "bak", "old", "orig", "copy", "retired", "archive", "archived", "pre",
    "before",
];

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

fn map_prefix(prefix: &str) -> Option<&'static str> {
    match prefix {
        "apps" | "app" => Some("apps"),
        "documents" | "docs" | "doc" => Some("documents"),
        "folders" | "folder" => Some("folders"),
        "photos" | "pictures" | "pics" => Some("pictures"),
        "videos" | "video" => Some("videos"),
        "music" => Some("music"),
        "settings" => Some("settings"),
        "web" => Some("web"),
        "files" => Some("files"),
        _ => None,
    }
}

fn name_score(mq: u8) -> f64 {
    match mq {
        EXACT => 95.0,
        STARTS => 86.0,
        WORDS_ORDER => 76.0,
        WORDS_ANY => 70.0,
        ACRONYM => 60.0,
        INFIX => 50.0,
        _ => 0.0,
    }
}

fn app_score(mq: u8) -> f64 {
    match mq {
        EXACT => 100.0,
        STARTS => 92.0,
        WORDS_ORDER => 84.0,
        WORDS_ANY => 78.0,
        ACRONYM => 74.0,
        INFIX => 58.0,
        _ => 0.0,
    }
}

fn kind_allowed(cat: &str, kind: u8) -> bool {
    match cat {
        "documents" => kind == K_DOC,
        "folders" => kind == K_FOLDER,
        "pictures" => kind == K_PICTURE,
        "videos" => kind == K_VIDEO,
        "music" => kind == K_MUSIC,
        "files" => matches!(kind, K_OTHER | K_ARCHIVE | K_CODE | K_PROGRAM),
        _ => true,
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

fn catalog_item_binary(it: &CatalogItem) -> &str {
    if let Some(first) = it.argv.first() {
        if let Some(base) = Path::new(first).file_name().and_then(|s| s.to_str()) {
            if !base.is_empty() {
                return base;
            }
        }
    }
    let stem = it.key.split_once(':').map(|(_, r)| r).unwrap_or(&it.key);
    stem.strip_suffix(".desktop").unwrap_or(stem)
}

fn core_tool_alias_bonus(it: &CatalogItem, qf: &str) -> f64 {
    let bin = catalog_item_binary(it);
    let aliases: &[&str] = match bin {
        "nfua-taskmgr" => &[
            "task",
            "taskmgr",
            "task manager",
            "taskmanager",
            "tm",
            "processes",
            "диспетчер",
            "диспетчер завдань",
        ],
        "nfua-settings" => &[
            "settings",
            "setting",
            "set",
            "preferences",
            "prefs",
            "control",
            "control panel",
            "параметри",
            "налаштування",
        ],
        "nfua-explorer" => &[
            "explorer",
            "files",
            "file explorer",
            "file manager",
            "this pc",
            "my pc",
            "провідник",
            "файли",
        ],
        "nfua-terminal" => &[
            "terminal",
            "term",
            "cmd",
            "console",
            "shell",
            "bash",
            "cli",
            "термінал",
        ],
        "nfua-calc" => &["calc", "calculator", "калькулятор"],
        _ => return 0.0,
    };
    if aliases.contains(&qf) {
        16.0
    } else if qf.chars().count() >= 3 && aliases.iter().any(|&a| a.starts_with(qf)) {
        6.0
    } else {
        0.0
    }
}

fn is_pure_arithmetic_query(q: &str) -> bool {
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut has_digit = false;
    let mut has_op = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if matches!(ch, '+' | '-' | '*' | '/' | '^' | '%' | '×' | '÷') {
            has_op = true;
        } else if matches!(ch, ' ' | '.' | ',' | '(' | ')' | '=') {
            continue;
        } else {
            return false;
        }
    }
    has_digit && has_op
}

fn is_desktop_catalog_duplicate(
    full_path: &str,
    name: &str,
    desktop_dir_prefix: &str,
    catalog_desktop_files: &HashSet<String>,
    catalog_app_nfolds: &HashSet<String>,
) -> bool {
    if !full_path.starts_with(desktop_dir_prefix) {
        return false;
    }
    let low = name.to_ascii_lowercase();
    let Some(stem) = low.strip_suffix(".desktop") else {
        return false;
    };
    if catalog_desktop_files.contains(&low) {
        return true;
    }
    let stem_fold = fold(stem);
    !stem_fold.is_empty() && catalog_app_nfolds.contains(&stem_fold)
}

fn app_boost(usage: &UsageStore, menu: &HashMap<String, f64>, key: &str, now: f64) -> f64 {
    let mut b = usage.boost(key, now);
    if let Some(&n) = menu.get(key) {
        if n > 0.0 {
            b = b.max((4.0 * (1.0 + n).log2()).min(14.0));
        }
    }
    b
}

/// Score a single catalog item against one query variant (matching Python `_score_item`).
fn score_catalog_item(it: &CatalogItem, qf: &str, qwords: &[String]) -> (f64, &'static str) {
    let mq = match_quality(qf, qwords, &it.nfold, Some(&it.words));
    if mq != NONE {
        let mut s = app_score(mq);
        if s < 90.0 && it.words.iter().any(|w| w == qf) {
            s = 90.0;
        }
        return (s, "name");
    }

    let mut best = 0.0f64;
    for k in &it.kfold {
        if k == qf {
            best = best.max(80.0);
        } else if k.starts_with(qf) {
            best = best.max(70.0);
        } else if qf.chars().count() >= 3 && k.contains(qf) {
            best = best.max(46.0);
        }
    }
    if best < 62.0
        && !qwords.is_empty()
        && qwords.iter().all(|qw| {
            it.kwords.iter().any(|w| w.starts_with(qw.as_str()))
                || it.words.iter().any(|w| w.starts_with(qw.as_str()))
        })
    {
        best = best.max(62.0);
    }
    if best > 0.0 {
        return (best, "keyword");
    }

    // Fuzzy typo tolerance matching Python query.py
    if qf.chars().count() >= 4 {
        let lim = typo_limit(qf);
        let fallback_slice = [qf.to_string()];
        let check_words: &[String] = if qwords.is_empty() {
            &fallback_slice
        } else {
            qwords
        };
        let mut total = 0usize;
        for qw in check_words {
            let l = typo_limit(qw);
            if l == 0 {
                if !it.words.iter().any(|w| w.starts_with(qw.as_str())) {
                    return (0.0, "");
                }
                continue;
            }
            let qw_chars: Vec<char> = qw.chars().collect();
            let q0 = qw_chars.first().copied();
            let q1 = qw_chars.get(1).copied();
            let qlen = qw_chars.len();
            let mut best_d = l + 1;
            for w in &it.words {
                let wc: Vec<char> = w.chars().collect();
                let w0 = wc.first().copied();
                let w1 = wc.get(1).copied();
                if w0 != q0 && w1 != q1 && w0 != q1 {
                    continue;
                }
                let p1: String = wc.iter().take(qlen).collect();
                let p2: String = wc.iter().take(qlen + 1).collect();
                let d = edit_distance(qw, &p1, l).min(edit_distance(qw, &p2, l));
                if d < best_d {
                    best_d = d;
                }
            }
            if best_d > l {
                return (0.0, "");
            }
            total += best_d;
        }
        if total > 0 && total <= lim {
            return (44.0 - 7.0 * (total as f64), "fuzzy");
        }
    }
    (0.0, "")
}

/// Output of `execute_search` including any vanished local file paths for background pruning.
pub struct SearchOutcome {
    pub response: Value,
    pub stale_paths: Vec<PathBuf>,
}

/// Execute a ranked search query matching `nfua-search`'s exact JSON response schema.
#[allow(clippy::too_many_arguments)]
pub fn execute_search(
    idx: &SearchIndex,
    catalog: &Catalog,
    usage: &UsageStore,
    cfg: &SearchConfig,
    raw_q: &str,
    raw_cat: &str,
    limit: Option<usize>,
    base: Option<&str>,
    flat: bool,
    types: Option<&[String]>,
) -> SearchOutcome {
    let t0 = Instant::now();
    let now = now_secs();
    let mut stale_paths = Vec::new();
    let mut q = raw_q.trim();
    let mut cat = raw_cat;

    if let Some((pref, rest)) = q.split_once(':') {
        if !pref.is_empty() && pref.chars().all(|c| c.is_ascii_alphabetic()) {
            if let Some(mapped) = map_prefix(&pref.to_ascii_lowercase()) {
                cat = mapped;
                q = rest.trim();
            }
        }
    }
    if !matches!(
        cat,
        "all" | "apps" | "documents" | "folders" | "pictures" | "videos" | "music" | "settings"
            | "web" | "files"
    ) {
        cat = "all";
    }

    let per_group = cfg.per_group;
    let lim = limit.unwrap_or(if cat == "all" { 8 } else { 30 });

    if q.is_empty() {
        return SearchOutcome {
            response: json!({
                "q": q,
                "cat": cat,
                "best": Value::Null,
                "groups": [],
                "items": [],
                "took_ms": (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0,
                "partial": false,
            }),
            stale_paths,
        };
    }

    let qf = fold(q);
    let qlen_chars = qf.chars().count();
    let mut variants: Vec<(String, Vec<String>, f64)> = vec![(qf.clone(), query_words(q), 0.0)];
    for v in layout_variants(q) {
        let vf = fold(&v);
        let vw = query_words(&v);
        variants.push((vf, vw, 1.0));
    }

    let home_dir = paths::home_dir();
    let home_str = home_dir.to_string_lossy().trim_end_matches('/').to_string();

    let base_prefix = base.map(|b| {
        let expanded = if b == "~" {
            home_str.clone()
        } else if let Some(rest) = b.strip_prefix("~/") {
            home_dir.join(rest).to_string_lossy().into_owned()
        } else {
            b.to_string()
        };
        format!("{}/", expanded.trim_end_matches('/'))
    });

    let type_allowed = |t: &str| match types {
        None => true,
        Some(list) => list.iter().any(|x| x == t),
    };

    let mut scored_items: Vec<(f64, String, Value)> = Vec::new(); // (score, cat, json)
    let palette_hits = if matches!(cat, "all" | "settings") && types.is_none() {
        power_cmd::evaluate_power_palette(q, cat)
    } else {
        Vec::new()
    };
    let palette_has_unit = palette_hits.iter().any(|p| p.item_type == "calc");
    let calc_hit = if cat == "all" && types.is_none() && !palette_has_unit && palette_hits.is_empty() {
        calc::evaluate(q)
    } else {
        None
    };
    let has_confident_calc = calc_hit.as_ref().map(|c| c.confident).unwrap_or(false)
        || !palette_hits.is_empty();
    let suppress_math_catalog =
        calc_hit.as_ref().is_some_and(|c| c.confident) && is_pure_arithmetic_query(q);

    // 1. Catalog matches (apps & settings)
    if !suppress_math_catalog
        && matches!(cat, "all" | "apps" | "settings")
        && (type_allowed("app") || type_allowed("setting"))
    {
        let menu = startmenu_usage();
        let short = qlen_chars <= cfg.short_query;
        for it in &catalog.items {
            let is_nfua_settings = catalog_item_binary(it) == "nfua-settings";
            if cat == "apps" && it.item_type != "app" {
                continue;
            }
            if cat == "settings" && it.item_type != "setting" && !is_nfua_settings {
                continue;
            }
            if !type_allowed(&it.item_type)
                && !(cat == "settings" && is_nfua_settings && type_allowed("setting"))
            {
                continue;
            }

            let mut best_s = 0.0f64;
            let mut best_how = "";
            for (vf, vw, pen) in &variants {
                let (s_raw, h) = score_catalog_item(it, vf, vw);
                let s = s_raw - pen * 4.0;
                if s > best_s {
                    best_s = s;
                    best_how = h;
                }
            }

            if best_s > 0.0 {
                let bonus = if it.item_type == "app" {
                    cfg.app_bonus
                } else {
                    cfg.setting_bonus
                };
                let core_bonus = variants
                    .iter()
                    .map(|(vf, _, pen)| (core_tool_alias_bonus(it, vf) - pen * 2.0).max(0.0))
                    .fold(0.0f64, f64::max);
                let mut total = best_s
                    + bonus
                    + core_bonus
                    + app_boost(usage, &menu, &it.key, now)
                    + usage.pick_boost(&qf, &it.key, now);
                if short {
                    total += if it.item_type == "app" { 10.0 } else { 6.0 };
                }
                let item_cat = if cat == "settings" && is_nfua_settings {
                    "settings"
                } else if it.item_type == "app" {
                    "apps"
                } else {
                    "settings"
                };
                let mut obj = it.to_json();
                if let Some(m) = obj.as_object_mut() {
                    m.insert("cat".into(), json!(item_cat));
                    m.insert("score".into(), json!((total * 100.0).round() / 100.0));
                    m.insert("match".into(), json!(best_how));
                }
                scored_items.push((total, item_cat.to_string(), obj));
            }
        }
    }

    // 2. Indexed files, folders, and document contents
    if !matches!(cat, "apps" | "settings" | "web")
        && (type_allowed("file") || type_allowed("folder"))
    {
        let want = if cat != "all" { lim } else { per_group * 3 };
        let mut by_eid: HashMap<u32, (f64, &'static str)> = HashMap::new();
        let cand_cap = if qlen_chars < 2 { 120 } else { 400 };

        for (vf, vw, pen) in &variants {
            if vw.is_empty() {
                continue;
            }
            // Pick the most selective (rarest) query word for fast, accurate candidate retrieval.
            let mut ordered: Vec<&String> = vw.iter().collect();
            ordered.sort_by_key(|w| (idx.name_prefix_freq_hint(w), std::cmp::Reverse(w.len())));

            let Some(seed_word) = ordered.first().copied() else {
                continue;
            };
            let mut cand_ids = idx.prefix_name_candidates(seed_word, cand_cap);
            // If multi-word and seed had very few hits (e.g. a folder-name word), also pull 2nd word
            if ordered.len() >= 2 && cand_ids.len() < want {
                if let Some(second) = ordered.get(1).copied() {
                    cand_ids.extend(idx.prefix_name_candidates(second, cand_cap / 2));
                }
            }

            for eid in cand_ids {
                let Some(e) = idx.get(eid) else { continue };
                if e.parent == 0 || !kind_allowed(cat, e.kind) {
                    continue;
                }
                let name = idx.entry_name(e);
                let mq = match_quality(vf, vw, name, None);
                if mq != NONE {
                    let s = name_score(mq) - pen * 5.0;
                    let entry = by_eid.entry(eid).or_insert((0.0, "name"));
                    if s > entry.0 {
                        *entry = (s, "name");
                    }
                } else if vw.len() >= 2 {
                    // Path-spread match: words distributed across folder + filename
                    if let Some((full_p, _)) = idx.entry_path_and_dir(eid) {
                        let pf = fold(&full_p);
                        if vw.iter().all(|w| pf.contains(w.as_str())) {
                            let name_words = split_words(name);
                            let missing_in_name = vw
                                .iter()
                                .filter(|x| !name_words.iter().any(|wd| wd.starts_with(x.as_str())))
                                .count();
                            let s = 56.0 - 3.0 * (missing_in_name as f64) - pen * 5.0;
                            let entry = by_eid.entry(eid).or_insert((0.0, "path"));
                            if s > entry.0 {
                                *entry = (s, "path");
                            }
                        }
                    }
                }
            }
        }

        // Content search (for "all", "documents", "files")
        if matches!(cat, "all" | "documents" | "files") && cfg.content_enabled {
            for (vf, vw, pen) in variants.iter().take(2) {
                let words: Vec<&String> = vw.iter().filter(|w| w.chars().count() >= 2).collect();
                if words.is_empty() || vf.chars().count() < 3 {
                    continue;
                }
                let Some(&seed) = words
                    .iter()
                    .min_by_key(|w| (idx.content_prefix_freq_hint(w), std::cmp::Reverse(w.len())))
                else {
                    continue;
                };
                let mut ccands = idx.prefix_content_candidates(seed, 200);
                if words.len() > 1 && !ccands.is_empty() {
                    let mut sets: Vec<HashSet<u32>> = Vec::with_capacity(words.len() - 1);
                    for &w in &words {
                        if w == seed {
                            continue;
                        }
                        sets.push(idx.prefix_content_candidates(w, 800).into_iter().collect());
                    }
                    ccands.retain(|eid| sets.iter().all(|st| st.contains(eid)));
                }
                if !ccands.is_empty() {
                    for (rank_i, eid) in ccands.into_iter().enumerate() {
                        let Some(e) = idx.get(eid) else { continue };
                        if e.cstate != C_DONE || !kind_allowed(cat, e.kind) {
                            continue;
                        }
                        if let Some(ex) = by_eid.get_mut(&eid) {
                            ex.0 += 5.0;
                        } else {
                            let s = 34.0 - ((rank_i as f64) * 0.25).min(10.0) - pen * 5.0;
                            by_eid.insert(eid, (s, "content"));
                        }
                    }
                    break;
                }
            }
        }

        // Infix / typo fallback when few file hits were found (and not already answered by a strong catalog/calc hit)
        let has_strong_catalog = has_confident_calc
            || (cat == "all" && scored_items.iter().any(|(sc, _, _)| *sc >= 110.0));
        let good_files = by_eid.len();
        if !has_strong_catalog && good_files < want.min(3) && qlen_chars >= 3 {
            for (_, vw, pen) in variants.iter().take(2) {
                if vw.is_empty() || vw.len() > 4 {
                    continue;
                }
                let Some(last) = vw.last() else { continue };
                if last.chars().count() < 3 {
                    continue;
                }
                let lim_ed = typo_limit(last);
                let mut last_chars = last.chars();
                let q0 = last_chars.next();
                let q1 = last_chars.next();
                let head = &vw[..vw.len() - 1];
                let mut scanned = 0usize;
                for (tok, ids) in idx.name_postings.iter_from("") {
                    let is_infix = !tok.starts_with(last.as_str()) && tok.contains(last.as_str());
                    let fuzzy_dist = if !is_infix
                        && lim_ed > 0
                        && tok.len().abs_diff(last.len()) <= lim_ed * 2 + 2
                    {
                        let mut tc = tok.chars();
                        let t0 = tc.next();
                        let t1 = tc.next();
                        if t0 == q0 || t1 == q1 || t0 == q1 {
                            let d = edit_distance(last, tok, lim_ed);
                            if d <= lim_ed {
                                Some(d)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if is_infix || fuzzy_dist.is_some() {
                        let (base_s, how) = if is_infix {
                            (50.0 - pen * 5.0, "infix")
                        } else {
                            let d = fuzzy_dist.unwrap_or(1);
                            (40.0 - 7.0 * (d as f64) - pen * 5.0, "fuzzy")
                        };
                        for eid in ids.iter().take(30) {
                            let Some(e) = idx.get(eid) else { continue };
                            if e.parent == 0 || !kind_allowed(cat, e.kind) {
                                continue;
                            }
                            if !head.is_empty() {
                                let nf = fold(idx.entry_name(e));
                                if !head.iter().all(|h| nf.contains(h.as_str())) {
                                    continue;
                                }
                            }
                            let cur = by_eid.entry(eid).or_insert((0.0, how));
                            if base_s > cur.0 {
                                *cur = (base_s, how);
                            }
                        }
                    }
                    scanned += 1;
                    if scanned >= 4000 || by_eid.len() >= 40 {
                        break;
                    }
                }
            }
        }

        // Short-query penalty so apps/settings win for 1-3 letter queries.
        if qlen_chars <= cfg.short_query {
            for (s, _) in by_eid.values_mut() {
                if *s < name_score(EXACT) {
                    *s -= 8.0;
                }
            }
        }

        let mut ranked: Vec<(u32, f64, &'static str, i64)> = by_eid
            .into_iter()
            .filter_map(|(eid, (s, how))| {
                let mtime = idx.get(eid)?.mtime;
                Some((eid, s, how, mtime))
            })
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.3.cmp(&a.3)));

        let desktop_dir_prefix = format!("{}/Desktop/", home_str.trim_end_matches('/'));
        let mut catalog_desktop_files: HashSet<String> = HashSet::new();
        let mut catalog_app_nfolds: HashSet<String> = HashSet::new();
        for it in &catalog.items {
            if it.item_type != "app" {
                continue;
            }
            if !it.nfold.is_empty() {
                catalog_app_nfolds.insert(it.nfold.clone());
            }
            if let Some((_, rest)) = it.key.split_once(':') {
                if rest.to_ascii_lowercase().ends_with(".desktop") {
                    catalog_desktop_files.insert(rest.to_ascii_lowercase());
                }
            }
            if let Some(fname) = Path::new(&it.desktop).file_name().and_then(|s| s.to_str()) {
                catalog_desktop_files.insert(fname.to_ascii_lowercase());
            }
        }

        let mut taken = 0usize;
        let max_scan = (lim * 4).max(64);
        let max_taken = if cat == "all" {
            (per_group * 3).max(20)
        } else {
            (lim * 2).max(40)
        };
        let mut mount_table: Option<MountTable> = None;
        for (eid, base_score, how, _) in ranked.into_iter().take(max_scan) {
            let Some(e) = idx.get(eid) else { continue };
            if e.parent == 0 {
                continue;
            }
            let Some(root) = idx.roots.get(usize::from(e.root_idx)) else {
                continue;
            };
            if !root.online {
                continue;
            }
            let Some((full_path, parent_dir)) = idx.entry_path_and_dir(eid) else {
                continue;
            };
            if let Some(ref bp) = base_prefix {
                if !full_path.starts_with(bp) {
                    continue;
                }
            }
            let name = idx.entry_name(e);
            let is_dir = (e.flags & F_DIR != 0) || e.kind == K_FOLDER;
            let item_type = if is_dir { "folder" } else { "file" };
            if !type_allowed(item_type) {
                continue;
            }
            if !is_dir
                && is_desktop_catalog_duplicate(
                    &full_path,
                    name,
                    &desktop_dir_prefix,
                    &catalog_desktop_files,
                    &catalog_app_nfolds,
                )
            {
                continue;
            }

            // Verify local file still exists (never touch network mounts while searching,
            // including a share mounted over an indexed folder after it was crawled).
            let local_now = !root.network
                && mount_table
                    .get_or_insert_with(MountTable::load)
                    .is_local(&full_path);
            if local_now && fs::symlink_metadata(&full_path).is_err() {
                stale_paths.push(PathBuf::from(full_path));
                continue;
            }

            let root_slashes = root.path.bytes().filter(|&b| b == b'/').count();
            let path_slashes = full_path.bytes().filter(|&b| b == b'/').count();
            let depth = path_slashes.saturating_sub(root_slashes);
            let rel = full_path
                .strip_prefix(root.path.trim_end_matches('/'))
                .unwrap_or(&full_path);
            let hidden = rel.contains("/.") || (e.flags & F_HIDDEN != 0);

            let mut s = base_score;
            s -= ((depth.saturating_sub(3) as f64) * 1.5).min(12.0);
            if hidden {
                s -= 18.0;
            }
            if root.path == home_str || root.path.starts_with(&format!("{home_str}/")) {
                s += 4.0;
            } else if root.network {
                s -= 4.0;
            }
            let age = (now - (e.mtime as f64)).max(0.0);
            if e.mtime > 0 {
                if age < 86_400.0 {
                    s += 8.0;
                } else if age < 7.0 * 86_400.0 {
                    s += 6.0;
                } else if age < 30.0 * 86_400.0 {
                    s += 4.0;
                } else if age < 365.0 * 86_400.0 {
                    s += 1.5;
                }
            }
            if is_dir || e.kind == K_DOC {
                s += 2.0;
            }
            let low = name.to_ascii_lowercase();
            let dir_base = Path::new(&parent_dir)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if low.ends_with(".bak")
                || low.ends_with(".old")
                || low.ends_with(".orig")
                || low.ends_with('~')
                || low.contains(".bak")
                || low.contains(".pre-")
                || split_words(dir_base)
                    .iter()
                    .any(|w| BACKUP_WORDS.contains(&w.as_str()))
            {
                s -= 8.0;
            }

            let key = format!("file:{full_path}");
            s += usage.boost(&key, now) + usage.pick_boost(&qf, &key, now);

            let icat = kind_cat(e.kind);
            let kind_str = KIND_NAMES
                .get(usize::from(e.kind))
                .copied()
                .unwrap_or("other");
            let item = json!({
                "type": item_type,
                "key": key,
                "name": name,
                "path": full_path,
                "dir": parent_dir,
                "kind": kind_str,
                "cat": icat,
                "size": e.size,
                "mtime": e.mtime,
                "score": (s * 100.0).round() / 100.0,
                "match": how,
                "hidden": hidden,
                "link": (e.flags & F_LINK) != 0,
                "content": e.cstate == C_DONE,
                "network": root.network,
            });
            scored_items.push((s, icat.to_string(), item));
            taken += 1;
            if taken >= max_taken {
                break;
            }
        }
    }

    // 3. Specials (power palette, calculator/base/unit/currency, direct path + prefix completion, URL)
    if matches!(cat, "all" | "settings") && types.is_none() {
        for p in palette_hits {
            scored_items.push((p.score, p.cat.clone(), p.to_json()));
        }
    }
    if cat == "all" && types.is_none() {
        if let Some(c) = calc_hit {
            let sc = if c.confident { 200.0 } else { 45.0 };
            let mut item = json!({
                "type": "calc",
                "key": format!("calc:{q}"),
                "name": c.name,
                "sub": c.sub,
                "value": c.value,
                "num_value": c.num_value,
                "unit": c.unit,
                "cat": "answers",
                "score": sc,
            });
            if let Some(expr) = c.expr {
                if let Some(m) = item.as_object_mut() {
                    m.insert("argv".into(), json!([calc::calc_bin(), "--expr", expr]));
                }
            }
            scored_items.push((sc, "answers".into(), item));
        }
        if (q.starts_with('/') || q.starts_with('~')) && q.len() > 1 {
            let p = if q == "~" {
                home_dir.clone()
            } else if let Some(rest) = q.strip_prefix("~/") {
                home_dir.join(rest)
            } else {
                PathBuf::from(q)
            };
            let p_str = p.to_string_lossy();
            let table = MountTable::load();
            let resolved = safe_resolve(&p, &table);
            let is_net = resolved.class != MountClass::Local
                || idx.roots.iter().any(|r| {
                    r.network
                        && (p_str == r.path
                            || p_str.starts_with(&format!("{}/", r.path.trim_end_matches('/'))))
                })
                || p_str.starts_with("/mnt/")
                || p_str.starts_with("/net/")
                || p_str.starts_with("/run/user/");

            if !is_net {
                let (list_dir, stem) = if let Ok(st) = fs::metadata(&p) {
                    let is_dir = st.is_dir();
                    let norm_p = p.to_string_lossy().trim_end_matches('/').to_string();
                    let pp = if norm_p.is_empty() { "/".to_string() } else { norm_p };
                    let name = Path::new(&pp)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&pp)
                        .to_string();
                    let dir = Path::new(&pp)
                        .parent()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "/".into());
                    let icat = if is_dir { "folders" } else { "files" };
                    let item = json!({
                        "type": if is_dir { "folder" } else { "file" },
                        "key": format!("file:{pp}"),
                        "name": name,
                        "path": pp,
                        "dir": dir,
                        "kind": if is_dir { "folder" } else { "other" },
                        "cat": icat,
                        "size": if is_dir { 0 } else { st.len() },
                        "mtime": st.mtime(),
                        "score": 140.0,
                        "match": "path",
                        "hidden": false,
                        "link": false,
                        "content": false,
                        "network": false,
                    });
                    scored_items.push((140.0, icat.into(), item));
                    if is_dir && q.ends_with('/') {
                        (Some(PathBuf::from(pp)), String::new())
                    } else {
                        (None, String::new())
                    }
                } else {
                    let parent = p.parent().map(Path::to_path_buf);
                    let stem = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(fold)
                        .unwrap_or_default();
                    if stem.is_empty() {
                        (None, String::new())
                    } else {
                        (parent, stem)
                    }
                };

                if let Some(dir_to_list) = list_dir {
                    // Mount checks run on the symlink-resolved folder, so a link to a
                    // folder holding a share mount point is caught too.
                    let real_dir = safe_resolve(&dir_to_list, &table);
                    let names = if real_dir.class == MountClass::Local {
                        completion_names(&real_dir.path, &stem)
                    } else {
                        Vec::new()
                    };
                    let pp_str = dir_to_list.to_string_lossy().into_owned();
                    let mut n_added = 0usize;
                    for nm in names {
                        let full = dir_to_list.join(&nm);
                        let real = real_dir.path.join(&nm);
                        // A network or pseudo mount point inside a local folder: no stat.
                        if !table.is_local(&real.to_string_lossy()) {
                            continue;
                        }
                        let Ok(st) = fs::symlink_metadata(&real) else {
                            continue;
                        };
                        let is_dir = is_dir_local_only(&real, &st, &table);
                        let full_s = full.to_string_lossy().into_owned();
                        let icat = if is_dir { "folders" } else { "files" };
                        let sc = 120.0 - (n_added as f64);
                        scored_items.push((
                            sc,
                            icat.into(),
                            json!({
                                "type": if is_dir { "folder" } else { "file" },
                                "key": format!("file:{full_s}"),
                                "name": nm,
                                "path": full_s,
                                "dir": pp_str,
                                "kind": if is_dir { "folder" } else { "other" },
                                "cat": icat,
                                "size": if is_dir { 0 } else { st.len() },
                                "mtime": st.mtime(),
                                "score": sc,
                                "match": "path",
                                "hidden": false,
                                "link": false,
                                "content": false,
                                "network": false,
                            }),
                        ));
                        n_added += 1;
                        if n_added >= 8 {
                            break;
                        }
                    }
                }
            }
        } else if looks_like_url(q) {
            let url = if q.to_ascii_lowercase().starts_with("http") {
                q.to_string()
            } else {
                format!("https://{q}")
            };
            let item = json!({
                "type": "url",
                "key": format!("url:{url}"),
                "name": url,
                "sub": "Open in browser",
                "url": url,
                "argv": cfg.web_command,
                "cat": "web",
                "score": 96.0,
            });
            scored_items.push((96.0, "web".into(), item));
        }
    }

    scored_items.sort_by(|a, b| b.0.total_cmp(&a.0));

    let web_item = if cfg.web_enabled && matches!(cat, "all" | "web") && types.is_none() {
        Some(json!({
            "type": "web",
            "key": format!("web:{q}"),
            "name": q,
            "sub": "See web results",
            "cat": "web",
            "score": 0,
            "url": cfg.web_url.replace("{q}", &url_encode_query(q)),
            "argv": cfg.web_command,
        }))
    } else {
        None
    };

    let (best, groups, items_out) = if flat || cat != "all" {
        let mut flat_items: Vec<Value> = if cat == "web" {
            web_item.into_iter().collect()
        } else {
            scored_items
                .into_iter()
                .take(lim)
                .map(|(_, _, v)| v)
                .collect()
        };
        let best = flat_items.first().cloned().unwrap_or(Value::Null);
        if flat_items.len() > lim {
            flat_items.truncate(lim);
        }
        (best, Vec::new(), flat_items)
    } else {
        let mut iter = scored_items.into_iter();
        let best_entry = iter.next();
        let best = match best_entry {
            Some((_, _, v)) => v,
            None => web_item.clone().unwrap_or(Value::Null),
        };
        let mut by_cat: HashMap<String, Vec<(f64, Value)>> = HashMap::new();
        for (sc, c, v) in iter {
            by_cat.entry(c).or_default().push((sc, v));
        }
        let mut cat_order: Vec<(f64, String)> = by_cat
            .iter()
            .filter_map(|(c, list)| list.first().map(|(sc, _)| (*sc, c.clone())))
            .collect();
        cat_order.sort_by(|a, b| b.0.total_cmp(&a.0));

        let mut groups_out = Vec::new();
        for (_, c) in cat_order {
            if let Some(list) = by_cat.remove(&c) {
                let more = list.len().saturating_sub(per_group);
                let slice: Vec<Value> = list.into_iter().take(per_group).map(|(_, v)| v).collect();
                groups_out.push(json!({
                    "cat": c,
                    "title": cat_title(&c),
                    "items": slice,
                    "more": more,
                }));
            }
        }
        if let Some(w) = web_item {
            if best != w {
                groups_out.push(json!({
                    "cat": "web",
                    "title": cat_title("web"),
                    "items": [w],
                    "more": 0,
                }));
            }
        }
        (best, groups_out, Vec::new())
    };

    SearchOutcome {
        response: json!({
            "q": q,
            "cat": cat,
            "best": best,
            "groups": groups,
            "items": items_out,
            "took_ms": (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0,
            "partial": false,
        }),
        stale_paths,
    }
}

/// Most directory entries read for one path completion (huge folders stop early).
pub const MAX_COMPLETION_SCAN: usize = 16_384;
/// Most matching names kept (and sorted) for one path completion.
pub const MAX_COMPLETION_MATCHES: usize = 4_000;

/// Names in `dir` that match the folded `stem` (hidden ones only for a dotted stem), sorted
/// case-insensitively. Reading stops after [`MAX_COMPLETION_SCAN`] entries and matches are
/// capped *before* sorting, so a folder with millions of files costs a bounded amount.
pub fn completion_names(dir: &Path, stem: &str) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    for e in rd.flatten().take(MAX_COMPLETION_SCAN) {
        let Ok(nm) = e.file_name().into_string() else {
            continue;
        };
        if !stem.is_empty() && !fold(&nm).starts_with(stem) {
            continue;
        }
        if nm.starts_with('.') && !stem.starts_with('.') {
            continue;
        }
        names.push(nm);
        if names.len() >= MAX_COMPLETION_MATCHES {
            break;
        }
    }
    names.sort_by_key(|n| n.to_lowercase());
    names
}

/// `is_dir` for an `lstat()` result, following a symlink only when its target resolves on a
/// local filesystem (a link into an offline share must not block the query).
fn is_dir_local_only(path: &Path, st: &fs::Metadata, table: &MountTable) -> bool {
    if !st.file_type().is_symlink() {
        return st.is_dir();
    }
    let res = safe_resolve(path, table);
    res.class == MountClass::Local && fs::metadata(&res.path).is_ok_and(|m| m.is_dir())
}

/// Build the `home` response (top apps, recent files, recent searches).
pub fn execute_home(
    idx: &SearchIndex,
    catalog: &Catalog,
    usage: &UsageStore,
    cfg: &SearchConfig,
) -> Value {
    let mut keys = usage.top("app:", cfg.top_apps * 2);
    let menu = startmenu_usage();
    let mut menu_sorted: Vec<(String, f64)> = menu.into_iter().collect();
    menu_sorted.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (k, _) in menu_sorted {
        if !keys.contains(&k) {
            keys.push(k);
        }
    }

    let mut apps = Vec::new();
    for key in keys {
        if let Some(it) = catalog.get(&key) {
            if it.item_type == "app" {
                apps.push(it.to_json());
                if apps.len() >= cfg.top_apps {
                    break;
                }
            }
        }
    }

    let mut cands: Vec<(String, f64)> = usage
        .recent("file:", 40)
        .into_iter()
        .filter_map(|(k, t)| k.strip_prefix("file:").map(|p| (p.to_string(), t)))
        .collect();
    cands.extend(recent_xbel_files(60));
    cands.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut recent = Vec::new();
    let mut seen = HashSet::new();
    let table = MountTable::load();
    for (p, used) in cands {
        if !seen.insert(p.clone()) {
            continue;
        }
        let Some((_, ridx)) = idx.lookup_path(&p) else {
            continue;
        };
        let Some(root) = idx.roots.get(ridx) else {
            continue;
        };
        if !root.online || root.network || !table.is_local(&p) {
            continue;
        }
        let Ok(st) = fs::symlink_metadata(&p) else {
            continue;
        };
        let is_dir = is_dir_local_only(Path::new(&p), &st, &table);
        let name = Path::new(&p)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&p);
        let dir = Path::new(&p)
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        recent.push(json!({
            "type": if is_dir { "folder" } else { "file" },
            "key": format!("file:{p}"),
            "name": name,
            "path": p,
            "dir": dir,
            "size": if is_dir { 0 } else { st.len() },
            "mtime": st.mtime(),
            "used": used,
            "cat": if is_dir { "folders" } else { "files" },
            "kind": if is_dir { "folder" } else { "other" },
            "link": false,
            "hidden": false,
            "network": false,
        }));
        if recent.len() >= cfg.recent {
            break;
        }
    }

    let searches = if cfg.history {
        usage.recent_searches(8)
    } else {
        Vec::new()
    };

    json!({
        "apps": apps,
        "recent": recent,
        "searches": searches,
    })
}

/// Check if `path` is covered by the live index (`covers` op).
pub fn check_covers(idx: &SearchIndex, path: &str) -> Result<(String, bool, u32), String> {
    let Some((eid, ridx)) = idx.lookup_path(path) else {
        return Err("not indexed".into());
    };
    let Some(e) = idx.get(eid) else {
        return Err("not indexed".into());
    };
    if e.flags & F_DIR == 0 {
        return Err("not indexed".into());
    }
    if e.flags & F_SKIPPED != 0 {
        return Err("folder is skipped".into());
    }
    let Some(root) = idx.roots.get(ridx) else {
        return Err("not indexed".into());
    };
    if !root.online {
        return Err("location offline".into());
    }
    if root.state != "complete" {
        return Err("location is still being indexed".into());
    }
    Ok((root.path.clone(), root.content, eid))
}

/// Hard ceilings for one `find` request (the caller's `limit` is clamped to `max_results`).
#[derive(Debug, Clone, Copy)]
pub struct FindLimits {
    pub max_results: usize,
    /// Index entries visited (names compared + content candidates checked).
    pub max_scanned: usize,
    /// Serialized JSON bytes of all results together.
    pub max_bytes: usize,
    pub deadline: Instant,
}

/// Results of a bounded `find`, already serialized so the index lock can be dropped before
/// anything is written to the client.
#[derive(Debug, Default)]
pub struct FindOutcome {
    pub items: Vec<String>,
    pub bytes: usize,
    pub scanned: usize,
    /// Which ceiling stopped the walk (`limit`, `scan_limit`, `byte_limit`, `time_limit`).
    pub truncated: Option<&'static str>,
}

impl FindOutcome {
    /// Add one result; `false` once a ceiling is reached (the item is then not added).
    fn push(&mut self, item: &Value, lim: &FindLimits) -> bool {
        if self.items.len() >= lim.max_results {
            self.truncated = Some("limit");
            return false;
        }
        let text = serde_json::to_string(item).unwrap_or_else(|_| "{}".into());
        if self.bytes.saturating_add(text.len() + 1) > lim.max_bytes {
            self.truncated = Some("byte_limit");
            return false;
        }
        self.bytes += text.len() + 1;
        self.items.push(text);
        true
    }

    /// Count one visited entry; `false` once the scan or time ceiling is reached.
    fn tick(&mut self, lim: &FindLimits) -> bool {
        self.scanned += 1;
        if self.scanned > lim.max_scanned {
            self.truncated = Some("scan_limit");
            return false;
        }
        if self.scanned & 1023 == 0 && Instant::now() >= lim.deadline {
            self.truncated = Some("time_limit");
            return false;
        }
        true
    }
}

/// Recursive indexed `find` inside `base`, bounded by `lim` (results, visited entries,
/// serialized bytes and wall time).
pub fn execute_find(
    idx: &SearchIndex,
    q: &str,
    base: &str,
    contents: bool,
    hidden: bool,
    lim: &FindLimits,
) -> Result<FindOutcome, String> {
    let (_, _, root_eid) = check_covers(idx, base)?;
    let q_trim = q.trim();
    let qf = fold(q_trim);
    let is_wild = q_trim.contains('*') || q_trim.contains('?');
    let mut stack = vec![root_eid];
    let mut out = FindOutcome::default();
    let mut seen = HashSet::new();

    'walk: while let Some(dir_eid) = stack.pop() {
        for cid in idx.children_of(dir_eid) {
            if !out.tick(lim) {
                break 'walk;
            }
            let Some(e) = idx.get(cid) else { continue };
            let is_hid = e.flags & F_HIDDEN != 0;
            if is_hid && !hidden {
                continue;
            }
            let is_dir = e.flags & F_DIR != 0;
            if is_dir {
                stack.push(cid);
            }
            let name = idx.entry_name(e);
            let nf = fold(name);
            let matched = if qf.is_empty() {
                true
            } else if is_wild {
                glob_match(&qf, &nf)
            } else {
                nf.contains(&qf)
            };
            if matched {
                if let Some((full_path, parent_dir)) = idx.entry_path_and_dir(cid) {
                    seen.insert(cid);
                    let kind_str = KIND_NAMES
                        .get(usize::from(e.kind))
                        .copied()
                        .unwrap_or("other");
                    let network = idx
                        .roots
                        .get(usize::from(e.root_idx))
                        .map(|r| r.network)
                        .unwrap_or(false);
                    let item = json!({
                        "type": if is_dir { "folder" } else { "file" },
                        "key": format!("file:{full_path}"),
                        "name": name,
                        "path": full_path,
                        "dir": parent_dir,
                        "kind": kind_str,
                        "cat": kind_cat(e.kind),
                        "size": e.size,
                        "mtime": e.mtime,
                        "score": 0,
                        "match": "name",
                        "hidden": is_hid,
                        "link": (e.flags & F_LINK) != 0,
                        "content": e.cstate == C_DONE,
                        "network": network,
                    });
                    if !out.push(&item, lim) {
                        return Ok(out);
                    }
                }
            }
        }
    }
    if out.truncated.is_some() {
        return Ok(out);
    }

    if contents && out.items.len() < lim.max_results {
        let words = query_words(q_trim);
        if let Some(seed) = words
            .iter()
            .min_by_key(|w| (idx.content_prefix_freq_hint(w), std::cmp::Reverse(w.len())))
        {
            let mut cands = idx.prefix_content_candidates(seed, lim.max_results.min(20_000));
            if words.len() > 1 && !cands.is_empty() {
                let mut sets: Vec<HashSet<u32>> = Vec::new();
                for w in &words {
                    if w == seed {
                        continue;
                    }
                    sets.push(idx.prefix_content_candidates(w, 20_000).into_iter().collect());
                }
                cands.retain(|eid| sets.iter().all(|st| st.contains(eid)));
            }
            let base_pref = format!("{}/", base.trim_end_matches('/'));
            for eid in cands {
                if !out.tick(lim) {
                    break;
                }
                if seen.contains(&eid) {
                    continue;
                }
                let Some(e) = idx.get(eid) else { continue };
                if e.cstate != C_DONE || (!hidden && (e.flags & F_HIDDEN != 0)) {
                    continue;
                }
                if let Some((full_path, parent_dir)) = idx.entry_path_and_dir(eid) {
                    if !full_path.starts_with(&base_pref) {
                        continue;
                    }
                    let rel = full_path.strip_prefix(&base_pref).unwrap_or(&full_path);
                    let has_hidden_anc = rel.starts_with('.') || rel.contains("/.");
                    if !hidden && has_hidden_anc {
                        continue;
                    }
                    let name = idx.entry_name(e);
                    let kind_str = KIND_NAMES
                        .get(usize::from(e.kind))
                        .copied()
                        .unwrap_or("other");
                    let network = idx
                        .roots
                        .get(usize::from(e.root_idx))
                        .map(|r| r.network)
                        .unwrap_or(false);
                    let item = json!({
                        "type": "file",
                        "key": format!("file:{full_path}"),
                        "name": name,
                        "path": full_path,
                        "dir": parent_dir,
                        "kind": kind_str,
                        "cat": kind_cat(e.kind),
                        "size": e.size,
                        "mtime": e.mtime,
                        "score": 0,
                        "match": "content",
                        "hidden": has_hidden_anc,
                        "link": (e.flags & F_LINK) != 0,
                        "content": true,
                        "network": network,
                    });
                    if !out.push(&item, lim) {
                        break;
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Extract scrubbed contextual excerpt windows for `snippet` op (matching `extract.py::snippet`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_snippet(idx: &SearchIndex, cfg: &SearchConfig, path: &str, q: &str) -> Vec<String> {
    match snippet_source(idx, path) {
        Some(src) => snippet_from_file(path, &src.name, snippet_byte_cap(cfg), q),
        None => Vec::new(),
    }
}

/// What a snippet needs from the index, copied out so the file is read with no lock held.
#[derive(Debug, Clone)]
pub struct SnippetSource {
    pub name: String,
    pub mtime: i64,
    pub size: u64,
}

pub fn snippet_source(idx: &SearchIndex, path: &str) -> Option<SnippetSource> {
    let (eid, _) = idx.lookup_path(path)?;
    let e = idx.get(eid)?;
    (e.cstate == C_DONE).then(|| SnippetSource {
        name: idx.entry_name(e).to_string(),
        mtime: e.mtime,
        size: e.size,
    })
}

pub fn snippet_byte_cap(cfg: &SearchConfig) -> usize {
    cfg.content_max_words_bytes.min(cfg.content_max_text_bytes as usize)
}

/// Read `path` (at most `cap` bytes) and cut up to three excerpts around the query words.
pub fn snippet_from_file(path: &str, name: &str, cap: usize, q: &str) -> Vec<String> {
    let Ok(file) = open_ro(Path::new(path)) else {
        return Vec::new();
    };
    let mut buf = Vec::with_capacity(cap.min(65536));
    if file.take(cap as u64).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let Some(mut text) = decode_text_bytes(&buf) else {
        return Vec::new();
    };
    let ext = name
        .rsplit_once('.')
        .map(|(_, x)| x.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "html" | "htm" | "xhtml" | "mht" | "mhtml") {
        text = strip_markup(&text);
    }
    let Some(clean) = scrub_content(&text) else {
        return Vec::new();
    };
    let collapsed: String = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Vec::new();
    }

    let words = query_words(q);
    let width = 220usize;
    let max_lines = 3usize;
    let chars: Vec<char> = collapsed.chars().collect();
    let mut lower_chars: Vec<char> = Vec::with_capacity(chars.len());
    let mut lower_to_orig: Vec<usize> = Vec::with_capacity(chars.len());
    for (orig_idx, &ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lower_chars.push(lc);
            lower_to_orig.push(orig_idx);
        }
    }
    let mut out = Vec::new();
    let mut used: Vec<(usize, usize)> = Vec::new();

    for w in &words {
        let wc: Vec<char> = w.chars().collect();
        if wc.is_empty() || wc.len() > lower_chars.len() {
            continue;
        }
        let mut start = 0usize;
        while out.len() < max_lines && start + wc.len() <= lower_chars.len() {
            let found = (start..=lower_chars.len() - wc.len())
                .find(|&pos| lower_chars[pos..pos + wc.len()] == wc[..]);
            let Some(li) = found else { break };
            start = li + wc.len();
            let orig_i = lower_to_orig.get(li).copied().unwrap_or(chars.len()).min(chars.len());
            if used.iter().any(|&(a, b)| a <= orig_i && orig_i < b) {
                continue;
            }
            let mut a = orig_i.saturating_sub(width / 3);
            let b = (a + width).min(chars.len());
            if a > 0 && a < orig_i {
                if let Some(sp) = (a..orig_i).find(|&k| chars[k] == ' ') {
                    a = sp + 1;
                }
            }
            let a = a.min(b);
            used.push((a, b));
            let piece: String = chars[a..b].iter().collect();
            let piece = piece.trim();
            let prefix = if a > 0 { "…" } else { "" };
            let suffix = if b < chars.len() { "…" } else { "" };
            out.push(format!("{prefix}{piece}{suffix}"));
            break;
        }
    }

    if out.is_empty() {
        let end = width.min(chars.len());
        let piece: String = chars[..end].iter().collect();
        let suffix = if chars.len() > width { "…" } else { "" };
        out.push(format!("{}{suffix}", piece.trim()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_limits(results: usize, scanned: usize, bytes: usize) -> FindLimits {
        FindLimits {
            max_results: results,
            max_scanned: scanned,
            max_bytes: bytes,
            deadline: Instant::now() + std::time::Duration::from_secs(30),
        }
    }

    #[test]
    fn test_find_is_bounded_by_results_scan_bytes_and_time() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("deep/er")).unwrap();
        for i in 0..300 {
            fs::write(dir.join(format!("deep/er/findme_{i:03}.txt")), "x").unwrap();
        }
        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_enabled: false,
            ..SearchConfig::default()
        };
        let excluder = crate::config::Excluder::from_config(&cfg, &crate::config::SearchPaths::resolve());
        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);
        let base = dir.to_string_lossy().into_owned();

        let all = execute_find(&idx, "findme", &base, false, false, &find_limits(20_000, 1 << 20, 16 << 20)).unwrap();
        assert_eq!(all.items.len(), 300);
        assert_eq!(all.truncated, None);
        assert_eq!(all.bytes, all.items.iter().map(|i| i.len() + 1).sum::<usize>());
        let first: Value = serde_json::from_str(&all.items[0]).unwrap();
        assert!(first["name"].as_str().unwrap().starts_with("findme_"));

        let few = execute_find(&idx, "findme", &base, false, false, &find_limits(25, 1 << 20, 16 << 20)).unwrap();
        assert_eq!(few.items.len(), 25);
        assert_eq!(few.truncated, Some("limit"));

        let scan = execute_find(&idx, "nothing_matches", &base, false, false, &find_limits(100, 50, 16 << 20)).unwrap();
        assert!(scan.items.is_empty());
        assert_eq!(scan.truncated, Some("scan_limit"));
        assert!(scan.scanned <= 51);

        let one = all.items[0].len() + 1;
        let bytes = execute_find(&idx, "findme", &base, false, false, &find_limits(20_000, 1 << 20, one * 10)).unwrap();
        assert!(bytes.items.len() <= 10 && bytes.items.len() >= 9);
        assert!(bytes.bytes <= one * 10);
        assert_eq!(bytes.truncated, Some("byte_limit"));

        let expired = FindLimits {
            deadline: Instant::now(),
            ..find_limits(20_000, 1 << 20, 16 << 20)
        };
        // The clock is read every 1024 visited entries: a big walk stops at the deadline.
        let mut big = SearchIndex::new();
        for i in 0..1200 {
            fs::write(dir.join(format!("deep/bulk_{i:04}.dat")), "").unwrap();
        }
        big.full_build(&cfg, &excluder);
        let late = execute_find(&big, "no_such_name", &base, false, false, &expired).unwrap();
        assert_eq!(late.truncated, Some("time_limit"));

        assert!(execute_find(&idx, "x", "/definitely/not/indexed", false, false, &expired).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_path_completion_reads_a_bounded_number_of_names() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-complete-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for i in 0..(MAX_COMPLETION_MATCHES + 150) {
            fs::write(dir.join(format!("Match_{i:05}")), "").unwrap();
        }
        for i in 0..20 {
            fs::write(dir.join(format!("other_{i}")), "").unwrap();
        }
        fs::write(dir.join(".hidden_match"), "").unwrap();

        let names = completion_names(&dir, "match_");
        assert_eq!(names.len(), MAX_COMPLETION_MATCHES, "matches are capped before sorting");
        assert!(names.windows(2).all(|w| w[0].to_lowercase() <= w[1].to_lowercase()));
        assert!(names.iter().all(|n| n.starts_with("Match_")));
        assert_eq!(completion_names(&dir, "other_").len(), 20);
        assert_eq!(completion_names(&dir, ".hidden").len(), 1);
        assert!(completion_names(&dir, "").iter().all(|n| !n.starts_with('.')));
        assert!(completion_names(&dir.join("missing"), "").is_empty());

        // A local symlink to a folder is a folder; a link into a network mount is not stat'ed.
        std::os::unix::fs::symlink(&dir, dir.join("self_link")).unwrap();
        let st = fs::symlink_metadata(dir.join("self_link")).unwrap();
        let local = MountTable::parse("1 0 8:1 / / rw - ext4 /dev/root rw\n");
        assert!(is_dir_local_only(&dir.join("self_link"), &st, &local));
        let d = dir.to_string_lossy();
        let remote = MountTable::parse(&format!(
            "1 0 8:1 / / rw - ext4 /dev/root rw\n2 1 0:9 / {d} rw - cifs //h/s rw\n"
        ));
        assert!(!is_dir_local_only(&dir.join("self_link"), &st, &remote));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_url_detection() {
        assert!(looks_like_url("example.com"));
        assert!(looks_like_url("https://nfua.dev/docs"));
        assert!(!looks_like_url("hello world"));
    }

    #[test]
    fn test_power_palette_integration_in_execute_search() {
        let idx = SearchIndex::new();
        let cat = Catalog::load();
        let tmp_db = std::env::temp_dir().join(format!(
            "nfua-query-power-test-{}.json",
            std::process::id()
        ));
        let usage = UsageStore::load(tmp_db.clone());
        let cfg = SearchConfig::default();

        // Data rate conversion hits best match with DATA RATE badge
        let r_rate = execute_search(&idx, &cat, &usage, &cfg, "1000 mbps to mb/s", "all", None, None, false, None);
        assert_eq!(r_rate.response["best"]["type"], "calc");
        assert_eq!(r_rate.response["best"]["value"], "125 MB/s");
        assert_eq!(r_rate.response["best"]["badge"], "DATA RATE");

        // Color inspector hits best match with RGB + HSL + WCAG metadata
        let r_col = execute_search(&idx, &cat, &usage, &cfg, "#FAF5EB", "all", None, None, false, None);
        assert_eq!(r_col.response["best"]["type"], "color");
        assert_eq!(r_col.response["best"]["name"], "#FAF5EB");
        assert_eq!(r_col.response["best"]["color_rgb"], json!([250, 245, 235]));

        // 1-line commands rank exact preset as best match, zero Russian results
        let r_th = execute_search(&idx, &cat, &usage, &cfg, "theme warm cream", "all", None, None, false, None);
        assert_eq!(r_th.response["best"]["type"], "command");
        assert_eq!(r_th.response["best"]["cmd_kind"], "theme");
        assert_eq!(r_th.response["best"]["cmd_target"], "warm-cream");

        let r_ru = execute_search(&idx, &cat, &usage, &cfg, "lang russian", "all", None, None, false, None);
        assert_ne!(r_ru.response["best"]["type"], "command");

        let _ = std::fs::remove_file(tmp_db);
    }

    #[test]
    fn test_extract_snippet_with_expanding_unicode_never_panics() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-query-unicode-snip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("istanbul.txt");
        // U+0130 ('İ') expands to two chars ("i\u{307}") on .to_lowercase(), shifting lower_chars.
        let mut body = "İstanbul ".repeat(40);
        body.push_str("needle target phrase at the tail");
        std::fs::write(&file, &body).unwrap();

        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = crate::config::SearchPaths::resolve();
        let excluder = crate::config::Excluder::from_config(&cfg, &spaths);
        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);

        let lines = extract_snippet(&idx, &cfg, &file.to_string_lossy(), "needle");
        assert!(!lines.is_empty());
        assert!(lines.iter().any(|l| l.contains("needle")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mk_test_catalog_item(
        item_type: &str,
        key: &str,
        name: &str,
        argv: &[&str],
        kws: &[&str],
    ) -> CatalogItem {
        let nfold = fold(name);
        let words = split_words(name);
        let kfold: Vec<String> = kws.iter().map(|k| fold(k)).collect();
        let mut kwords = Vec::new();
        for k in kws {
            kwords.extend(split_words(k));
        }
        CatalogItem {
            item_type: item_type.into(),
            key: key.into(),
            name: name.into(),
            nfold,
            words,
            generic: String::new(),
            comment: String::new(),
            kfold,
            kwords,
            argv: argv.iter().map(|s| (*s).to_string()).collect(),
            icon: String::new(),
            desktop: format!("/usr/share/applications/{}.desktop", key.split_once(':').map(|(_, r)| r).unwrap_or(key)),
            terminal: false,
            actions: Vec::new(),
        }
    }

    #[test]
    fn test_core_tool_ranking_math_noise_suppression_settings_tab_and_desktop_dedup() {
        let idx = SearchIndex::new();
        let mut cat = Catalog::default();
        let items = vec![
            mk_test_catalog_item(
                "app",
                "app:nfua-tasksched.desktop",
                "Task Scheduler",
                &["nfua-tasksched"],
                &["tasks", "schedule"],
            ),
            mk_test_catalog_item(
                "app",
                "app:nfua-taskmgr.desktop",
                "Task Manager",
                &["nfua-taskmgr"],
                &["task", "taskmgr", "processes"],
            ),
            mk_test_catalog_item(
                "setting",
                "set:page:taskbar",
                "Taskbar",
                &["nfua-settings", "--page", "taskbar"],
                &["taskbar", "panel"],
            ),
            mk_test_catalog_item(
                "app",
                "app:nfua-settings.desktop",
                "Settings",
                &["nfua-settings"],
                &["settings", "preferences", "control panel"],
            ),
            mk_test_catalog_item(
                "app",
                "app:dota2.desktop",
                "Dota 2",
                &["steam", "steam://rungameid/570"],
                &["game", "dota"],
            ),
            mk_test_catalog_item(
                "app",
                "app:cs2.desktop",
                "CS2",
                &["steam", "steam://rungameid/730"],
                &["counter strike"],
            ),
        ];
        for (i, it) in items.iter().enumerate() {
            cat.by_key.insert(it.key.clone(), i);
        }
        cat.items = items;

        let tmp_db = std::env::temp_dir().join(format!(
            "nfua-query-ranking-test-{}.json",
            std::process::id()
        ));
        let usage = UsageStore::load(tmp_db.clone());
        let cfg = SearchConfig::default();

        // 1. "task" ranks Task Manager #1 ahead of Task Scheduler and Taskbar!
        let r_task = execute_search(&idx, &cat, &usage, &cfg, "task", "all", None, None, false, None);
        assert_eq!(r_task.response["best"]["name"], "Task Manager");
        assert_eq!(r_task.response["best"]["key"], "app:nfua-taskmgr.desktop");

        // 2. "2+2" returns calc "= 4" and NEVER matches "Dota 2" or "CS2"!
        let r_math = execute_search(&idx, &cat, &usage, &cfg, "2+2", "all", None, None, false, None);
        assert_eq!(r_math.response["best"]["type"], "calc");
        assert_eq!(r_math.response["best"]["value"], "4");
        let groups = r_math.response["groups"].as_array().unwrap();
        for g in groups {
            for it in g["items"].as_array().unwrap() {
                let nm = it["name"].as_str().unwrap_or("");
                assert_ne!(nm, "Dota 2", "2+2 must not match Dota 2");
                assert_ne!(nm, "CS2", "2+2 must not match CS2");
            }
        }

        // 3. Settings tab includes nfua-settings!
        let r_set = execute_search(&idx, &cat, &usage, &cfg, "settings", "settings", None, None, false, None);
        let set_items = r_set.response["items"].as_array().unwrap();
        assert!(
            set_items.iter().any(|it| it["key"] == "app:nfua-settings.desktop"),
            "settings tab must include nfua-settings, got {set_items:?}"
        );

        // 4. Duplicate ~/Desktop/*.desktop file matching catalog app is suppressed; non-matching custom shortcut kept!
        let mut dfiles = HashSet::new();
        dfiles.insert("nfua-taskmgr.desktop".to_string());
        let mut nfolds = HashSet::new();
        nfolds.insert("task manager".to_string());
        assert!(is_desktop_catalog_duplicate(
            "/home/testuser/Desktop/Task Manager.desktop",
            "Task Manager.desktop",
            "/home/testuser/Desktop/",
            &dfiles,
            &nfolds,
        ));
        assert!(is_desktop_catalog_duplicate(
            "/home/testuser/Desktop/nfua-taskmgr.desktop",
            "nfua-taskmgr.desktop",
            "/home/testuser/Desktop/",
            &dfiles,
            &nfolds,
        ));
        assert!(!is_desktop_catalog_duplicate(
            "/home/testuser/Desktop/Custom Script.desktop",
            "Custom Script.desktop",
            "/home/testuser/Desktop/",
            &dfiles,
            &nfolds,
        ));
        assert!(!is_desktop_catalog_duplicate(
            "/home/testuser/Documents/Task Manager.desktop",
            "Task Manager.desktop",
            "/home/testuser/Desktop/",
            &dfiles,
            &nfolds,
        ));

        let _ = std::fs::remove_file(tmp_db);
    }
}
