//! Ranked query engine (`search`, `home`, `find`, `covers`, `snippet`)
//! mirroring `nfua-search/query.py` over the compact in-memory `SearchIndex` and `Catalog`.

use crate::calc;
use crate::catalog::{recent_xbel_files, startmenu_usage, Catalog, CatalogItem};
use crate::config::{
    glob_match, kind_cat, scrub_content, strip_markup, SearchConfig, C_DONE, F_DIR, F_HIDDEN,
    F_LINK, F_SKIPPED, KIND_NAMES, K_ARCHIVE, K_CODE, K_DOC, K_FOLDER, K_MUSIC, K_OTHER,
    K_PICTURE, K_PROGRAM, K_VIDEO,
};
use crate::index::{decode_text_bytes, open_ro, SearchIndex};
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
    let calc_hit = if cat == "all" && types.is_none() {
        calc::evaluate(q)
    } else {
        None
    };
    let has_confident_calc = calc_hit.as_ref().map(|c| c.confident).unwrap_or(false);

    // 1. Catalog matches (apps & settings)
    if matches!(cat, "all" | "apps" | "settings")
        && (type_allowed("app") || type_allowed("setting"))
    {
        let menu = startmenu_usage();
        let short = qlen_chars <= cfg.short_query;
        for it in &catalog.items {
            if cat == "apps" && it.item_type != "app" {
                continue;
            }
            if cat == "settings" && it.item_type != "setting" {
                continue;
            }
            if !type_allowed(&it.item_type) {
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
                let mut total = best_s
                    + bonus
                    + app_boost(usage, &menu, &it.key, now)
                    + usage.pick_boost(&qf, &it.key, now);
                if short {
                    total += if it.item_type == "app" { 10.0 } else { 6.0 };
                }
                let item_cat = if it.item_type == "app" {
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
                for (tok, ids) in &idx.name_postings {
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
                        for &eid in ids.iter().take(30) {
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

        let mut taken = 0usize;
        let max_scan = (lim * 4).max(64);
        let max_taken = if cat == "all" {
            (per_group * 3).max(20)
        } else {
            (lim * 2).max(40)
        };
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

            // Verify local file still exists (never touch network mounts while searching)
            if !root.network && fs::symlink_metadata(&full_path).is_err() {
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

    // 3. Specials (calculator/base/unit/currency, direct path + prefix completion, URL)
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
            let is_net = idx.roots.iter().any(|r| {
                r.network
                    && (p_str == r.path || p_str.starts_with(&format!("{}/", r.path.trim_end_matches('/'))))
            }) || p_str.starts_with("/mnt/")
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
                    if let Ok(rd) = fs::read_dir(&dir_to_list) {
                        let mut names: Vec<String> = rd
                            .flatten()
                            .filter_map(|e| e.file_name().into_string().ok())
                            .collect();
                        names.sort_by_key(|n| n.to_lowercase());
                        let pp_str = dir_to_list.to_string_lossy().into_owned();
                        let mut n_added = 0usize;
                        for nm in names.into_iter().take(4000) {
                            if !stem.is_empty() && !fold(&nm).starts_with(&stem) {
                                continue;
                            }
                            if nm.starts_with('.') && !stem.starts_with('.') {
                                continue;
                            }
                            let full = dir_to_list.join(&nm);
                            let Ok(st) = fs::symlink_metadata(&full) else {
                                continue;
                            };
                            let is_dir = full.is_dir();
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
        if !root.online || root.network {
            continue;
        }
        let Ok(st) = fs::symlink_metadata(&p) else {
            continue;
        };
        let is_dir = Path::new(&p).is_dir();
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

/// Recursive indexed `find` inside `base` (returns matching items up to `limit`).
pub fn execute_find(
    idx: &SearchIndex,
    q: &str,
    base: &str,
    contents: bool,
    hidden: bool,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let (_, _, root_eid) = check_covers(idx, base)?;
    let q_trim = q.trim();
    let qf = fold(q_trim);
    let is_wild = q_trim.contains('*') || q_trim.contains('?');
    let mut stack = vec![root_eid];
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    while let Some(dir_eid) = stack.pop() {
        let Some(kids) = idx.children.get(&dir_eid) else {
            continue;
        };
        for &cid in kids {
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
                    results.push(json!({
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
                    }));
                    if results.len() >= limit {
                        return Ok(results);
                    }
                }
            }
        }
    }

    if contents && results.len() < limit {
        let words = query_words(q_trim);
        if let Some(seed) = words
            .iter()
            .min_by_key(|w| (idx.content_prefix_freq_hint(w), std::cmp::Reverse(w.len())))
        {
            let mut cands = idx.prefix_content_candidates(seed, limit.min(20_000));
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
                    results.push(json!({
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
                    }));
                    if results.len() >= limit {
                        break;
                    }
                }
            }
        }
    }

    Ok(results)
}

/// Extract scrubbed contextual excerpt windows for `snippet` op (matching `extract.py::snippet`).
pub fn extract_snippet(idx: &SearchIndex, cfg: &SearchConfig, path: &str, q: &str) -> Vec<String> {
    let Some((eid, _)) = idx.lookup_path(path) else {
        return Vec::new();
    };
    let Some(e) = idx.get(eid) else {
        return Vec::new();
    };
    if e.cstate != C_DONE {
        return Vec::new();
    }
    let Ok(file) = open_ro(Path::new(path)) else {
        return Vec::new();
    };
    let cap = cfg.content_max_words_bytes.min(cfg.content_max_text_bytes as usize);
    let mut buf = Vec::with_capacity(cap.min(65536));
    if file.take(cap as u64).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let Some(mut text) = decode_text_bytes(&buf) else {
        return Vec::new();
    };
    let name = idx.entry_name(e);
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
    let lower_chars: Vec<char> = collapsed.to_lowercase().chars().collect();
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
            let Some(i) = found else { break };
            start = i + wc.len();
            if used.iter().any(|&(a, b)| a <= i && i < b) {
                continue;
            }
            let mut a = i.saturating_sub(width / 3);
            let b = (a + width).min(chars.len());
            if a > 0 {
                if let Some(sp) = (a..i).find(|&k| chars[k] == ' ') {
                    a = sp + 1;
                }
            }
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

    #[test]
    fn test_url_detection() {
        assert!(looks_like_url("example.com"));
        assert!(looks_like_url("https://nfua.dev/docs"));
        assert!(!looks_like_url("hello world"));
    }
}
