//! Pure fuzzy scorer and candidate ranker for the live Run box suggestions.
//!
//! No I/O: `complete.rs` builds the candidate list (history, `.desktop` apps, aliases, drives,
//! `$PATH` commands) and this module ranks it. Tiers never overlap, so an exact match always
//! beats a prefix, a prefix beats a word start, a word start beats a substring and a substring
//! beats a scattered subsequence. History matches rank above every other source.

/// Where a candidate came from; history ranks first, then the rest by score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    History,
    App,
    Alias,
    Drive,
    Command,
}

impl Source {
    pub fn kind(self) -> &'static str {
        match self {
            Source::History => "history",
            Source::App => "launcher",
            Source::Alias => "alias",
            Source::Drive => "drive",
            Source::Command => "command",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Text shown in bold-ish first position (app name, history line, command).
    pub label: String,
    /// Short command hint shown after the label.
    pub hint: String,
    /// What Tab / Enter puts into the box.
    pub run_text: String,
    /// Strings the query is matched against (label first; Exec, id, keywords after).
    pub keys: Vec<String>,
    /// Keys from this index on (keywords, generic names) are weak: they score one tier lower
    /// so a real name match always beats a keyword hit. `usize::MAX` = all keys strong.
    pub weak_from: usize,
    pub source: Source,
}

const EXACT: i32 = 1000;
const PREFIX: i32 = 800;
const WORD: i32 = 600;
const SUBSTR: i32 = 400;
const SUBSEQ_MAX: i32 = 299;
/// A weak key (keyword / generic name) drops one tier.
const WEAK_DEMOTE: i32 = 300;

fn is_sep(c: char) -> bool {
    matches!(c, ' ' | '-' | '_' | '.' | '/' | ':' | '+')
}

/// Score `query` against `cand`, case-insensitive. `None` when the query is not a subsequence.
pub fn fuzzy_score(query: &str, cand: &str) -> Option<i32> {
    let q: Vec<char> = query.trim().chars().flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return None;
    }
    let orig: Vec<char> = cand.chars().collect();
    let c: Vec<char> = cand.chars().flat_map(char::to_lowercase).collect();
    if c.len() != orig.len() || c.is_empty() {
        // Lowercasing changed the length (rare scripts): fall back to plain comparison.
        return fuzzy_plain(&q, &c);
    }
    // Shorter candidates win inside a tier (max 99 so tiers never overlap).
    let len_pen = (c.len().saturating_sub(q.len())).min(99) as i32;

    if c == q {
        return Some(EXACT);
    }
    if c.starts_with(&q) {
        return Some(PREFIX - len_pen);
    }
    let word_start = |i: usize| -> bool {
        i == 0
            || is_sep(c[i - 1])
            || (orig[i].is_uppercase() && orig[i - 1].is_lowercase())
    };
    let mut first_sub: Option<usize> = None;
    for i in 0..=c.len().saturating_sub(q.len()) {
        if c[i..].starts_with(&q) {
            if word_start(i) {
                return Some(WORD - len_pen);
            }
            if first_sub.is_none() {
                first_sub = Some(i);
            }
        }
    }
    if let Some(pos) = first_sub {
        return Some(SUBSTR - (pos.min(50) as i32) - len_pen.min(49));
    }

    // Scattered subsequence: reward consecutive runs and word starts, punish gaps.
    let mut score = 200i32;
    let mut qi = 0usize;
    let mut prev: Option<usize> = None;
    for (i, &ch) in c.iter().enumerate() {
        if qi < q.len() && ch == q[qi] {
            if prev == Some(i.wrapping_sub(1)) {
                score += 12;
            } else if let Some(p) = prev {
                score -= ((i - p - 1).min(10)) as i32 * 2;
            } else {
                score -= (i.min(10)) as i32 * 2;
            }
            if word_start(i) {
                score += 10;
            }
            prev = Some(i);
            qi += 1;
        }
    }
    if qi < q.len() {
        return None;
    }
    Some((score - len_pen / 2).clamp(1, SUBSEQ_MAX))
}

fn fuzzy_plain(q: &[char], c: &[char]) -> Option<i32> {
    if c.is_empty() {
        return None;
    }
    if c == q {
        return Some(EXACT);
    }
    if c.starts_with(q) {
        return Some(PREFIX);
    }
    let mut qi = 0;
    for &ch in c {
        if qi < q.len() && ch == q[qi] {
            qi += 1;
        }
    }
    (qi == q.len()).then_some(100)
}

/// Best score over all of a candidate's keys (the label counts a little more than the rest).
pub fn candidate_score(query: &str, cand: &Candidate) -> Option<i32> {
    cand.keys
        .iter()
        .enumerate()
        .filter_map(|(i, k)| {
            fuzzy_score(query, k).map(|s| {
                if i == 0 {
                    s + 1
                } else if i >= cand.weak_from {
                    (s - WEAK_DEMOTE).max(1)
                } else {
                    s
                }
            })
        })
        .max()
}

/// Rank `cands` for `query`: history first, then score, then shorter label, then A–Z.
/// Duplicates (same `run_text`, case-insensitive) keep only their best-ranked entry.
/// Returns indices into `cands`, at most `limit`.
pub fn rank(query: &str, cands: &[Candidate], limit: usize) -> Vec<usize> {
    if limit == 0 || query.trim().is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(bool, i32, usize)> = cands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| candidate_score(query, c).map(|s| (c.source != Source::History, s, i)))
        .collect();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| cands[a.2].label.chars().count().cmp(&cands[b.2].label.chars().count()))
            .then_with(|| {
                cands[a.2]
                    .label
                    .to_lowercase()
                    .cmp(&cands[b.2].label.to_lowercase())
            })
    });
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(limit);
    for (_, _, i) in scored {
        if seen.insert(cands[i].run_text.to_lowercase()) {
            out.push(i);
            if out.len() == limit {
                break;
            }
        }
    }
    out
}

/// Clean a `.desktop` `Exec=` line into a short command hint: field codes (`%U`, `%f`, ...)
/// dropped, `env VAR=x` prefixes skipped, program path reduced to its file name.
pub fn exec_hint(exec: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut skipping_env = false;
    for (n, tok) in exec_words(exec).into_iter().enumerate() {
        let w = tok.as_str();
        if w.starts_with('%') && w.len() == 2 {
            continue;
        }
        if n == 0 && w == "env" {
            skipping_env = true;
            continue;
        }
        if skipping_env {
            if w.contains('=') && !w.starts_with('-') {
                continue;
            }
            skipping_env = false;
        }
        if words.is_empty() {
            words.push(w.rsplit('/').next().unwrap_or(w).to_string());
        } else {
            words.push(w.to_string());
        }
    }
    let hint = words.join(" ");
    if hint.chars().count() > 48 {
        let cut: String = hint.chars().take(47).collect();
        format!("{cut}\u{2026}")
    } else {
        hint
    }
}

/// Split an `Exec=` line on whitespace, keeping double-quoted words together.
fn exec_words(exec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut has = false;
    let mut chars = exec.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                quoted = !quoted;
                has = true;
            }
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() && !quoted => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// Program name of an `Exec=` line (`exec_hint`'s first word), used as an extra match key.
pub fn exec_program(exec: &str) -> String {
    exec_hint(exec)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('\u{2026}')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(label: &str, src: Source) -> Candidate {
        Candidate {
            label: label.into(),
            hint: String::new(),
            run_text: label.into(),
            keys: vec![label.into()],
            weak_from: usize::MAX,
            source: src,
        }
    }

    #[test]
    fn tiers_never_overlap() {
        let exact = fuzzy_score("term", "term").unwrap();
        let prefix = fuzzy_score("term", "terminal-with-a-very-long-name-indeed").unwrap();
        let word = fuzzy_score("term", "desk4-terminal").unwrap();
        let sub = fuzzy_score("term", "aterminal").unwrap();
        let subseq = fuzzy_score("term", "the-room").unwrap();
        assert!(exact > prefix, "{exact} {prefix}");
        assert!(prefix > word, "{prefix} {word}");
        assert!(word > sub, "{word} {sub}");
        assert!(sub > subseq, "{sub} {subseq}");
        assert!(subseq > 0);
    }

    #[test]
    fn non_matches_and_empty_query_return_none() {
        assert_eq!(fuzzy_score("xyz", "terminal"), None);
        assert_eq!(fuzzy_score("", "terminal"), None);
        assert_eq!(fuzzy_score("   ", "terminal"), None);
        assert_eq!(fuzzy_score("a", ""), None);
        assert_eq!(fuzzy_score("terminals", "terminal"), None);
    }

    #[test]
    fn case_insensitive_camel_case_and_ukrainian() {
        assert_eq!(fuzzy_score("CALC", "calc"), Some(EXACT));
        assert!(fuzzy_score("mon", "SystemMonitor").unwrap() >= WORD - 99);
        assert!(fuzzy_score("кал", "Калькулятор").unwrap() >= PREFIX - 99);
        assert!(fuzzy_score("клк", "Калькулятор").is_some());
    }

    #[test]
    fn consecutive_runs_beat_scattered_letters() {
        let tight = fuzzy_score("txed", "text-editor").unwrap();
        let loose = fuzzy_score("txed", "t-x-e-x-x-x-x-x-d").unwrap();
        assert!(tight > loose, "{tight} {loose}");
    }

    #[test]
    fn shorter_candidates_win_inside_a_tier() {
        assert!(fuzzy_score("fi", "files").unwrap() > fuzzy_score("fi", "filesystem-tool").unwrap());
    }

    #[test]
    fn history_ranks_first_then_score() {
        let cands = vec![
            cand("terminal", Source::App),
            cand("term", Source::Command),
            cand("ssh server-term", Source::History),
            cand("notes", Source::App),
        ];
        let r = rank("term", &cands, 6);
        assert_eq!(r, vec![2, 1, 0]);
    }

    #[test]
    fn rank_dedupes_by_run_text_and_honours_limit() {
        let mut cands: Vec<Candidate> = (0..20).map(|i| cand(&format!("tool{i}"), Source::Command)).collect();
        cands.push(Candidate {
            run_text: "TOOL1".into(),
            ..cand("tool1 app", Source::App)
        });
        let r = rank("tool", &cands, 6);
        assert_eq!(r.len(), 6);
        let r_all = rank("tool1", &cands, 50);
        let runs: Vec<String> = r_all.iter().map(|&i| cands[i].run_text.to_lowercase()).collect();
        let uniq: std::collections::HashSet<_> = runs.iter().collect();
        assert_eq!(uniq.len(), runs.len());
        assert!(rank("tool", &cands, 0).is_empty());
        assert!(rank(" ", &cands, 6).is_empty());
    }

    #[test]
    fn secondary_keys_match_exec_and_id() {
        let c = Candidate {
            label: "Text Editor".into(),
            hint: "editor-bin --new".into(),
            run_text: "org.example.Editor".into(),
            keys: vec![
                "Text Editor".into(),
                "editor-bin".into(),
                "org.example.Editor".into(),
                "terminal".into(),
            ],
            weak_from: 3,
            source: Source::App,
        };
        assert!(candidate_score("editor-b", &c).unwrap() >= PREFIX - 99);
        assert!(candidate_score("zzz", &c).is_none());
        // A keyword prefix hit ranks below a real word-start name match.
        let named = Candidate {
            label: "Shell Terminal".into(),
            keys: vec!["Shell Terminal".into()],
            weak_from: usize::MAX,
            ..c.clone()
        };
        assert!(candidate_score("term", &named).unwrap() > candidate_score("term", &c).unwrap());
    }

    #[test]
    fn exec_hint_strips_field_codes_env_and_paths() {
        assert_eq!(exec_hint("/usr/bin/editor-bin --new-window %U"), "editor-bin --new-window");
        assert_eq!(exec_hint("env GDK_BACKEND=x11 FOO=1 viewer %f"), "viewer");
        assert_eq!(exec_hint("\"/opt/My App/run\" %u"), "run");
        assert_eq!(exec_program("env A=1 /usr/bin/calc %F"), "calc");
        assert_eq!(exec_hint(""), "");
        let long = format!("prog {}", "x".repeat(80));
        assert!(exec_hint(&long).chars().count() <= 48);
    }
}
