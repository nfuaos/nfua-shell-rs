//! Pure-Rust brand-check engine, slot manifest checker, and `--brand-check`
//! CLI matching `nfua_common.brand`, `nfua_common.assets`, and `nfua_shell.py` 1:1.

use crate::env_paths::{expand_tilde, fnmatch, installed_library_dir, run_cmd, AppSpec, ShellContext};
use crate::brand_rust;
use crate::licences::{self, RootLicenceFile};
use crate::regex_lite::{self, Regex};
use crate::sha256::sha256_hex;
use crate::status::pretty_json_1;
use nfua_common_rs::paths::{self, XdgKind};
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};

const TEXT_LIMIT: usize = 4 * 1024 * 1024;
const EMAIL_LABEL: &str = "email";
const REDACTED: &str = "<e-mail>";
const PNG_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];

const GENERIC_USERS: &[&str] = &[
    "user", "users", "root", "admin", "nobody", "guest", "test", "demo", "live", "ubuntu",
    "kubuntu", "xubuntu", "nfua", "builder", "runner",
];
const GENERIC_HOSTS: &[&str] = &[
    "localhost",
    "localhost.localdomain",
    "ubuntu",
    "debian",
    "nfua",
    "nfua-os",
];

#[derive(Debug, Clone, Serialize)]
pub struct LocalRulesState {
    pub path: Option<String>,
    pub state: String,
    pub lines: usize,
    pub why: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleProblem {
    pub source: String,
    pub line: usize,
    pub text: String,
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct BrandRules {
    pub banned: Vec<String>,
    pub allow: Vec<Regex>,
    /// Code-defined allow rules: each returns its input with the allowed spans blanked (same
    /// length), like an `allow` regex, for matches a regex cannot express.
    pub allow_blank: Vec<fn(&str) -> String>,
    pub allow_file: Vec<(String, BTreeSet<String>)>,
    pub skip: Vec<String>,
    pub sha256: BTreeMap<String, String>,
    pub personal: Vec<(String, Regex)>,
    pub personal_allow: Vec<Regex>,
    pub emails: BTreeSet<String>,
    pub problems: Vec<RuleProblem>,
    pub local: Option<LocalRulesState>,
}

impl BrandRules {
    fn labels(&self) -> Vec<String> {
        let mut out: Vec<String> = self.personal.iter().map(|(l, _)| l.clone()).collect();
        if !self.emails.is_empty() && !out.iter().any(|l| l == EMAIL_LABEL) {
            out.push(EMAIL_LABEL.to_string());
        }
        out
    }

    fn allowed_terms(&self, rel: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for (glob, terms) in &self.allow_file {
            if fnmatch(rel, glob) {
                out.extend(terms.iter().cloned());
            }
        }
        out
    }

    fn skipped(&self, rel: &str) -> bool {
        self.skip.iter().any(|g| fnmatch(rel, g))
    }

    fn merge(&mut self, other: BrandRules) {
        for b in other.banned {
            if !self.banned.contains(&b) {
                self.banned.push(b);
            }
        }
        self.allow.extend(other.allow);
        self.allow_blank.extend(other.allow_blank);
        self.allow_file.extend(other.allow_file);
        self.skip.extend(other.skip);
        for (k, v) in other.sha256 {
            self.sha256.insert(k, v);
        }
        self.personal.extend(other.personal);
        self.personal_allow.extend(other.personal_allow);
        self.emails.extend(other.emails);
        self.problems.extend(other.problems);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BrandHit {
    pub file: String,
    pub line: usize,
    pub term: String,
    #[serde(rename = "where")]
    pub where_hit: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonalHit {
    pub file: String,
    pub line: usize,
    pub label: String,
    #[serde(rename = "where")]
    pub where_hit: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrandReport {
    pub root: String,
    pub files: usize,
    pub hits: Vec<BrandHit>,
    pub counts: BTreeMap<String, usize>,
    pub clean: bool,
    pub personal: Vec<PersonalHit>,
    pub personal_counts: BTreeMap<String, usize>,
    pub personal_clean: bool,
    pub local_rules: Option<LocalRulesState>,
    pub rule_problems: Vec<RuleProblem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScopeCounts {
    pub files: usize,
    pub brand: usize,
    pub counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlotCheckResult {
    pub problems: Vec<String>,
    pub warnings: Vec<String>,
    pub counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrandRow {
    pub repo: String,
    pub path: String,
    pub exported: bool,
    pub all: ScopeCounts,
    pub shipped: ScopeCounts,
    pub licence_file: RootLicenceFile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_root: Option<String>,
    pub scope: String,
    pub files: usize,
    pub brand: usize,
    pub counts: BTreeMap<String, usize>,
    pub personal: usize,
    pub personal_counts: BTreeMap<String, usize>,
    pub report: BrandReport,
    pub slots: Option<SlotCheckResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<Vec<String>>,
}

pub fn brand_library_dir(ctx: &ShellContext) -> Result<PathBuf, String> {
    let named = ctx.legacy_getenv("NFUA_COMMON");
    let base = match &named {
        Some(n) => PathBuf::from(expand_tilde(n, &ctx.home)),
        None => ctx.root.join(ctx.folder_name("nfua-common", None)),
    };
    if base.join("nfua_common/brand.py").is_file() {
        return Ok(fs::canonicalize(&base).unwrap_or(base));
    }
    if named.is_none() && !base.exists() {
        if let Some(inst) = installed_library_dir() {
            if inst.join("brand.py").is_file() {
                return Ok(inst.parent().unwrap_or(&inst).to_path_buf());
            }
        }
        return Err(format!(
            "no library: {} does not exist and no nfua_common is installed (sys.path)",
            base.display()
        ));
    }
    Err(format!(
        "the library at {} has no nfua_common (0.2.0 and up has the brand check)",
        base.display()
    ))
}

fn rules_file_for(lib_base: &Path) -> Option<PathBuf> {
    let dev = lib_base.join("nfua_common/data/brand-banned.txt");
    if dev.is_file() {
        return Some(dev);
    }
    let sys = PathBuf::from("/usr/lib/nfua/nfua-shell/dev/brand-banned.txt");
    if sys.is_file() {
        return Some(sys);
    }
    None
}

fn read_os_long_name(lib_base: &Path) -> Option<String> {
    let text = fs::read_to_string(lib_base.join("nfua_common/brand.py")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("OS_LONG_NAME") {
            if let Some((_, rhs)) = rest.split_once('=') {
                let val = rhs.split('#').next().unwrap_or("").trim();
                let val = val.trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn valid_label(s: &str) -> bool {
    let mut bs = s.bytes();
    let Some(first) = bs.next() else { return false };
    first.is_ascii_lowercase()
        && bs.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn parse_rules(text: &str, source: &str) -> BrandRules {
    let mut rules = BrandRules {
        banned: Vec::new(),
        allow: Vec::new(),
        allow_blank: Vec::new(),
        allow_file: Vec::new(),
        skip: Vec::new(),
        sha256: BTreeMap::new(),
        personal: Vec::new(),
        personal_allow: Vec::new(),
        emails: BTreeSet::new(),
        problems: Vec::new(),
        local: None,
    };

    let sections = [
        "banned",
        "allow",
        "allow-file",
        "skip",
        "sha256",
        "personal",
        "personal-allow",
    ];
    let mut sec: Option<&str> = None;
    let mut unknown = false;

    for (idx, raw) in text.lines().enumerate() {
        let n = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = &line[1..line.len() - 1];
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                if let Some(&s) = sections.iter().find(|&&s| s == name) {
                    sec = Some(s);
                    unknown = false;
                } else {
                    sec = None;
                    unknown = true;
                    rules.problems.push(RuleProblem {
                        source: source.into(),
                        line: n,
                        text: line.chars().take(120).collect(),
                        why: "unknown section (its lines are skipped)".into(),
                    });
                }
                continue;
            }
        }
        let Some(cur_sec) = sec else {
            if !unknown {
                rules.problems.push(RuleProblem {
                    source: source.into(),
                    line: n,
                    text: line.chars().take(120).collect(),
                    why: "a rule before any [section]".into(),
                });
            }
            continue;
        };

        if cur_sec == "allow" || cur_sec == "personal-allow" {
            let icase = cur_sec == "personal-allow";
            match Regex::with_flags(line, icase, false) {
                Ok(rx) => {
                    if cur_sec == "allow" {
                        rules.allow.push(rx);
                    } else {
                        rules.personal_allow.push(rx);
                    }
                }
                Err(e) => {
                    rules.problems.push(RuleProblem {
                        source: source.into(),
                        line: n,
                        text: line.chars().take(120).collect(),
                        why: format!("bad regular expression: {}", e),
                    });
                }
            }
            continue;
        }

        if cur_sec == "personal" {
            let (label, rest) = match line.split_once(' ') {
                Some((a, b)) => (a, b.trim()),
                None => (line, ""),
            };
            if !valid_label(label) {
                rules.problems.push(RuleProblem {
                    source: source.into(),
                    line: n,
                    text: line.chars().take(120).collect(),
                    why: "bad label (lower-case letters, digits and -)".into(),
                });
            } else if label == EMAIL_LABEL {
                let h = rest
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                    rules.emails.insert(h.to_ascii_lowercase());
                } else {
                    rules.problems.push(RuleProblem {
                        source: source.into(),
                        line: n,
                        text: line.chars().take(120).collect(),
                        why: "email needs the sha256 of the address (64 hex digits)".into(),
                    });
                }
            } else if rest.is_empty() {
                rules.problems.push(RuleProblem {
                    source: source.into(),
                    line: n,
                    text: line.chars().take(120).collect(),
                    why: "label without a regular expression".into(),
                });
            } else {
                match Regex::new_icase(rest) {
                    Ok(rx) => rules.personal.push((label.to_string(), rx)),
                    Err(e) => rules.problems.push(RuleProblem {
                        source: source.into(),
                        line: n,
                        text: line.chars().take(120).collect(),
                        why: format!("bad regular expression: {}", e),
                    }),
                }
            }
            continue;
        }

        let body = line.split('#').next().unwrap_or("");
        let words: Vec<&str> = body.split_whitespace().collect();
        if words.is_empty() {
            rules.problems.push(RuleProblem {
                source: source.into(),
                line: n,
                text: line.chars().take(120).collect(),
                why: "empty rule".into(),
            });
            continue;
        }
        match cur_sec {
            "banned" => {
                let term = words[0].to_ascii_lowercase();
                if !rules.banned.contains(&term) {
                    rules.banned.push(term);
                }
            }
            "allow-file" => {
                if words.len() >= 2 {
                    let terms: BTreeSet<String> = words[1..]
                        .join(" ")
                        .replace(',', " ")
                        .split_whitespace()
                        .map(|w| w.to_ascii_lowercase())
                        .collect();
                    rules.allow_file.push((words[0].to_string(), terms));
                } else {
                    rules.problems.push(RuleProblem {
                        source: source.into(),
                        line: n,
                        text: line.chars().take(120).collect(),
                        why: "allow-file needs GLOB TERM[,TERM...]".into(),
                    });
                }
            }
            "skip" => {
                rules.skip.push(words[0].to_string());
            }
            "sha256" => {
                let h = words[0];
                if h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                    let name = words.get(1).copied().unwrap_or("?").to_string();
                    rules.sha256.insert(h.to_string(), name);
                } else {
                    rules.problems.push(RuleProblem {
                        source: source.into(),
                        line: n,
                        text: line.chars().take(120).collect(),
                        why: "sha256 needs 64 lower-case hex digits".into(),
                    });
                }
            }
            _ => {}
        }
    }
    rules
}

fn machine_personal_rules() -> Vec<(String, Regex)> {
    let mut out = Vec::new();
    let (user, home) = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() {
            (String::new(), String::new())
        } else {
            let u = CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
            let h = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
            (u, h)
        }
    };
    let host = {
        let mut buf = [0u8; 256];
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) == 0 };
        if ok {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..len])
                .split('.')
                .next()
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        }
    };

    let home_trim = home.trim_end_matches('/');
    if let Some(base) = Path::new(home_trim).file_name().and_then(|s| s.to_str()) {
        if base.len() >= 3 && !GENERIC_USERS.contains(&base.to_ascii_lowercase().as_str()) {
            let pat = format!(r"{}(?![A-Za-z0-9_-])", regex_lite::escape(home_trim));
            if let Ok(rx) = Regex::new_icase(&pat) {
                out.push(("home".into(), rx));
            }
        }
    }
    if host.len() >= 3 && !GENERIC_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        let pat = format!(
            r"(?<![A-Za-z0-9_-]){}(?![A-Za-z0-9_-])",
            regex_lite::escape(&host)
        );
        if let Ok(rx) = Regex::new_icase(&pat) {
            out.push(("host".into(), rx));
        }
    }
    if user.len() >= 3 && !GENERIC_USERS.contains(&user.to_ascii_lowercase().as_str()) {
        let pat = format!(
            r"(?<![A-Za-z0-9]){}(?![A-Za-z0-9])",
            regex_lite::escape(&user)
        );
        if let Ok(rx) = Regex::new_icase(&pat) {
            out.push(("user".into(), rx));
        }
    }
    out
}

pub fn load_brand_rules(ctx: &ShellContext, lib_base: &Path) -> Result<BrandRules, String> {
    let rf = rules_file_for(lib_base).ok_or_else(|| {
        "brand rules file not found; install nfua-shell-dev or set NFUA_COMMON".to_string()
    })?;
    let text = fs::read_to_string(&rf)
        .map_err(|e| format!("cannot read {}: {}", rf.display(), e))?;
    let mut rules = parse_rules(&text, "data");

    if let Some(long_name) = read_os_long_name(lib_base) {
        let pat = format!(
            r"(?<![A-Za-z0-9]){}(?![A-Za-z0-9])",
            regex_lite::escape(&long_name)
        );
        if let Ok(rx) = Regex::new_icase(&pat) {
            rules.personal_allow.insert(0, rx);
        }
    }

    let lf = if let Ok(p) = env::var("NFUA_BRAND_PERSONAL") {
        if !p.is_empty() {
            PathBuf::from(expand_tilde(&p, &ctx.home))
        } else {
            paths::xdg_base(XdgKind::Config).join("nfua/shell/brand-personal.txt")
        }
    } else {
        paths::xdg_base(XdgKind::Config).join("nfua/shell/brand-personal.txt")
    };
    let shown = ctx.tilde(&lf);
    let local_state = match fs::read_to_string(&lf) {
        Ok(ltext) => {
            let line_count = ltext
                .lines()
                .map(str::trim)
                .filter(|x| !x.is_empty() && !x.starts_with('#') && !x.starts_with('['))
                .count();
            let extra = parse_rules(&ltext, "local");
            rules.merge(extra);
            LocalRulesState {
                path: Some(shown),
                state: "loaded".into(),
                lines: line_count,
                why: String::new(),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalRulesState {
            path: Some(shown),
            state: "absent".into(),
            lines: 0,
            why: "no local rules file (the tracked list alone)".into(),
        },
        Err(e) => LocalRulesState {
            path: Some(shown),
            state: "unreadable".into(),
            lines: 0,
            why: e.to_string(),
        },
    };
    rules.local = Some(local_state);

    let mut mach = machine_personal_rules();
    mach.extend(rules.personal);
    rules.personal = mach;

    Ok(rules)
}

fn word_parts(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        if start < i {
            // Split camelCase at lower -> Upper boundary.
            let mut seg_start = start;
            for j in (start + 1)..i {
                if bytes[j - 1].is_ascii_lowercase() && bytes[j].is_ascii_uppercase() {
                    out.push(&text[seg_start..j]);
                    seg_start = j;
                }
            }
            out.push(&text[seg_start..i]);
        }
    }
    out
}

fn email_regex() -> Regex {
    Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}").unwrap()
}

fn redact_emails(text: &str, rules: &BrandRules, email_rx: &Regex) -> String {
    if rules.emails.is_empty() || !text.contains('@') {
        return text.to_string();
    }
    let matches = email_rx.find_all(text);
    if matches.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (s, e) in matches {
        out.push_str(&text[last..s]);
        let addr = &text[s..e];
        let digest = sha256_hex(addr.trim().to_ascii_lowercase().as_bytes());
        if rules.emails.contains(&digest) {
            out.push_str(REDACTED);
        } else {
            out.push_str(addr);
        }
        last = e;
    }
    out.push_str(&text[last..]);
    out
}

fn terms_in<'a>(
    text: &str,
    rules: &'a BrandRules,
    allowed: &BTreeSet<String>,
) -> Vec<(&'a str, String)> {
    if allowed.contains("*") || rules.banned.is_empty() {
        return Vec::new();
    }
    // Fast prefilter: if no banned substring exists anywhere in `text`,
    // blanking matches with `allow` regexes can never create one.
    let low_full = text.to_ascii_lowercase();
    let has_candidate = rules
        .banned
        .iter()
        .any(|t| !allowed.contains(t.as_str()) && low_full.contains(t.as_str()));
    if !has_candidate {
        return Vec::new();
    }
    let mut cur = text.to_string();
    for rx in &rules.allow {
        cur = rx.blank_matches(&cur);
    }
    for blank in &rules.allow_blank {
        cur = blank(&cur);
    }
    let mut found = Vec::new();
    for p in word_parts(&cur) {
        let low = p.to_ascii_lowercase();
        for term in &rules.banned {
            if low.contains(term.as_str()) && !allowed.contains(term.as_str()) {
                found.push((term.as_str(), p.to_string()));
            }
        }
    }
    found
}

fn personal_in(
    text: &str,
    rules: &BrandRules,
    allowed: &BTreeSet<String>,
    email_rx: &Regex,
) -> Vec<(String, String)> {
    // Fast prefilter: skip `personal_allow` if neither email nor any personal
    // rule hint can possibly match `text`.
    let maybe_email = !rules.emails.is_empty() && text.contains('@');
    let maybe_personal = rules
        .personal
        .iter()
        .any(|(label, rx)| !allowed.contains(label.as_str()) && rx.maybe_matches(text));
    if !maybe_email && !maybe_personal {
        return Vec::new();
    }

    let mut cur = text.to_string();
    for rx in &rules.personal_allow {
        cur = rx.blank_matches(&cur);
    }
    let mut found = Vec::new();

    if !rules.emails.is_empty() && cur.contains('@') {
        let matches = email_rx.find_all(&cur);
        if !matches.is_empty() {
            let mut next = String::with_capacity(cur.len());
            let mut last = 0;
            for (s, e) in matches {
                next.push_str(&cur[last..s]);
                let addr = &cur[s..e];
                let digest = sha256_hex(addr.trim().to_ascii_lowercase().as_bytes());
                if rules.emails.contains(&digest) {
                    if !allowed.contains(EMAIL_LABEL) {
                        found.push((EMAIL_LABEL.to_string(), REDACTED.to_string()));
                    }
                    for _ in 0..addr.chars().count() {
                        next.push(' ');
                    }
                } else {
                    next.push_str(addr);
                }
                last = e;
            }
            next.push_str(&cur[last..]);
            cur = next;
        }
    }

    for (label, rx) in &rules.personal {
        let matches = rx.find_all(&cur);
        if matches.is_empty() {
            continue;
        }
        let mut next = String::with_capacity(cur.len());
        let mut last = 0;
        for (s, e) in matches {
            next.push_str(&cur[last..s]);
            let m = &cur[s..e];
            if !allowed.contains(label.as_str()) {
                found.push((label.clone(), m.to_string()));
            }
            for _ in 0..m.chars().count() {
                next.push(' ');
            }
            last = e;
        }
        next.push_str(&cur[last..]);
        cur = next;
    }

    found
}

pub fn scan_paths(root: &Path, rels: &[String], rules: &BrandRules) -> BrandReport {
    let root_abs = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let email_rx = email_regex();
    let mut hits = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut mine = Vec::new();
    let mut mine_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut files = 0usize;

    for rel in rels {
        let full = root_abs.join(rel);
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        files += 1;
        let allowed = rules.allowed_terms(rel);
        let red_rel = redact_emails(rel, rules, &email_rx);

        for (term, part) in terms_in(rel, rules, &allowed) {
            hits.push(BrandHit {
                file: red_rel.clone(),
                line: 0,
                term: term.to_string(),
                where_hit: "name".into(),
                text: redact_emails(&part, rules, &email_rx).chars().take(160).collect(),
            });
            *counts.entry(term.to_string()).or_insert(0) += 1;
        }
        for (label, _) in personal_in(rel, rules, &allowed, &email_rx) {
            mine.push(PersonalHit {
                file: red_rel.clone(),
                line: 0,
                label: label.clone(),
                where_hit: "name".into(),
                text: red_rel.chars().take(160).collect(),
            });
            *mine_counts.entry(label).or_insert(0) += 1;
        }

        let Ok(data) = fs::read(&full) else {
            continue;
        };
        if !rules.sha256.is_empty() {
            let digest = sha256_hex(&data);
            if let Some(name) = rules.sha256.get(&digest) {
                let term = format!("sha256:{}", name);
                hits.push(BrandHit {
                    file: red_rel.clone(),
                    line: 0,
                    term: term.clone(),
                    where_hit: "hash".into(),
                    text: digest,
                });
                *counts.entry(term).or_insert(0) += 1;
            }
        }
        let is_binary = data[..data.len().min(8192)].contains(&0);
        if rules.skipped(rel) || data.len() > TEXT_LIMIT || is_binary {
            continue;
        }
        let text = String::from_utf8_lossy(&data);
        for (idx, line) in text.lines().enumerate() {
            let n = idx + 1;
            let trimmed = line.trim();
            for (term, _) in terms_in(line, rules, &allowed) {
                hits.push(BrandHit {
                    file: red_rel.clone(),
                    line: n,
                    term: term.to_string(),
                    where_hit: "text".into(),
                    text: redact_emails(trimmed, rules, &email_rx).chars().take(160).collect(),
                });
                *counts.entry(term.to_string()).or_insert(0) += 1;
            }
            for (label, _) in personal_in(line, rules, &allowed, &email_rx) {
                mine.push(PersonalHit {
                    file: red_rel.clone(),
                    line: n,
                    label: label.clone(),
                    where_hit: "text".into(),
                    text: redact_emails(trimmed, rules, &email_rx).chars().take(160).collect(),
                });
                *mine_counts.entry(label).or_insert(0) += 1;
            }
        }
    }

    let _order = rules.labels();
    BrandReport {
        root: root_abs.to_string_lossy().into_owned(),
        files,
        clean: hits.is_empty(),
        hits,
        counts,
        personal_clean: mine.is_empty(),
        personal: mine,
        personal_counts: mine_counts,
        local_rules: rules.local.clone(),
        rule_problems: rules.problems.clone(),
    }
}

pub fn asset_source_roots(ctx: &ShellContext) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(v) = env::var("NFUA_ASSETS_DIR") {
        for p in v.split(':').filter(|s| !s.is_empty()) {
            out.push(PathBuf::from(expand_tilde(p, &ctx.home)));
        }
    }
    out.push(paths::xdg_base(XdgKind::Data).join("nfua/assets"));
    out.push(PathBuf::from("/usr/local/share/nfua/assets"));
    out.push(PathBuf::from("/usr/share/nfua/assets"));
    out
}

fn find_in_source(cand: &Path, size: u32, tint: bool) -> Option<PathBuf> {
    if cand.is_file() {
        return Some(cand.to_path_buf());
    }
    let parent = cand.parent()?;
    let stem = cand.file_name()?.to_str()?;
    let mut tries = Vec::new();
    if tint {
        tries.push(parent.join("svg-tintable").join(format!("{}.svg", stem)));
    }
    tries.push(parent.join("svg").join(format!("{}.svg", stem)));
    tries.push(parent.join("png-full").join(format!("{}_{}.png", stem, size)));
    tries.push(parent.join(format!("png-{}", size)).join(format!("{}-{}.png", stem, size)));
    tries.push(parent.join("png-256").join(format!("{}-256.png", stem)));
    tries.push(parent.join("png-32").join(format!("{}-32.png", stem)));
    tries.push(parent.join(format!("{}.svg", stem)));
    tries.push(parent.join(format!("{}_{}.png", stem, size)));
    tries.push(parent.join(format!("{}-{}.png", stem, size)));
    tries.push(parent.join(format!("{}.png", stem)));
    tries.into_iter().find(|p| p.is_file())
}

pub fn check_slots_manifest(man_path: &Path, known_sha: &BTreeMap<String, String>) -> SlotCheckResult {
    let mut out = SlotCheckResult {
        problems: Vec::new(),
        warnings: Vec::new(),
        counts: BTreeMap::new(),
    };
    let text = match fs::read_to_string(man_path) {
        Ok(t) => t,
        Err(e) => {
            out.problems.push(format!("cannot read: {}", e));
            return out;
        }
    };
    let data: JsonValue = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            out.problems.push(format!("cannot read: {}", e));
            return out;
        }
    };
    let Some(obj) = data.as_object() else {
        out.problems.push("the file is not a JSON object".into());
        return out;
    };
    if obj.get("format").and_then(JsonValue::as_i64) != Some(1) {
        out.problems.push("format must be 1".into());
    }
    if obj.get("app").and_then(JsonValue::as_str).map(|s| s.is_empty()).unwrap_or(true) {
        out.problems.push("app must be a name".into());
    }
    let Some(slots) = obj.get("slots").and_then(JsonValue::as_array) else {
        out.problems.push("slots must be a list".into());
        return out;
    };
    if !out.problems.is_empty() {
        return out;
    }

    let here = man_path.parent().unwrap_or_else(|| Path::new("."));
    let root_rel = obj.get("root").and_then(JsonValue::as_str).unwrap_or(".");
    let folder = here.join(root_rel);

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    counts.insert("slots".into(), slots.len());
    counts.insert("ours".into(), 0);
    counts.insert("unknown".into(), 0);
    counts.insert("free".into(), 0);
    counts.insert("source set".into(), 0);

    for s in slots {
        let Some(so) = s.as_object() else { continue };
        let sid = so.get("id").and_then(JsonValue::as_str).unwrap_or("?");
        let origin = so.get("origin").and_then(JsonValue::as_str).unwrap_or("unknown");
        *counts.entry(origin.to_string()).or_insert(0) += 1;
        let has_source = so
            .get("source")
            .and_then(JsonValue::as_str)
            .map(|x| !x.is_empty())
            .unwrap_or(false);
        if has_source {
            *counts.entry("source set".into()).or_insert(0) += 1;
        }
        let tint = so.get("tint").and_then(JsonValue::as_bool).unwrap_or(false);
        let sizes: Vec<u32> = so
            .get("sizes")
            .and_then(JsonValue::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_u64().map(|x| x as u32)).collect())
            .unwrap_or_default();

        if let Some(cur) = so.get("current").and_then(JsonValue::as_str) {
            if !cur.is_empty() && !cur.starts_with("glyph:") && !cur.starts_with("theme:") {
                let p = folder.join(cur);
                let mut files: Vec<PathBuf> = Vec::new();
                if p.is_file() {
                    files.push(p.clone());
                } else if p.is_dir() {
                    if let Ok(rd) = fs::read_dir(&p) {
                        let mut fs_list: Vec<PathBuf> = rd
                            .flatten()
                            .map(|e| e.path())
                            .filter(|x| x.is_file())
                            .collect();
                        fs_list.sort();
                        files = fs_list;
                    }
                } else {
                    let mut set = BTreeSet::new();
                    for &z in sizes.iter().chain(PNG_SIZES.iter()) {
                        if let Some(f) = find_in_source(&p, z, tint) {
                            set.insert(f);
                        }
                    }
                    files = set.into_iter().collect();
                }
                if files.is_empty() {
                    out.warnings.push(format!("{}: current file {} is missing", sid, cur));
                }
                for fp in &files {
                    if let Ok(bytes) = fs::read(fp) {
                        let h = sha256_hex(&bytes);
                        if let Some(known_name) = known_sha.get(&h) {
                            if origin == "ours" || origin == "unknown" || origin == "free" {
                                let rel = fp
                                    .strip_prefix(&folder)
                                    .unwrap_or(fp)
                                    .to_string_lossy();
                                out.warnings.push(format!(
                                    "{}: {} is the known file {}: origin mismatch",
                                    sid, rel, known_name
                                ));
                            }
                        }
                    }
                }
            }
        }
        let has_fb = so
            .get("fallback")
            .and_then(JsonValue::as_str)
            .map(|x| !x.is_empty())
            .unwrap_or(false);
        if origin != "ours" && origin != "free" && origin != "unknown" && !has_fb && !has_source {
            out.warnings.push(format!(
                "{}: a third-party picture with neither a source nor a fallback",
                sid
            ));
        }
    }
    out.counts = counts;
    out
}

fn release_icon_problems(
    man_path: &Path,
    known_sha: &BTreeMap<String, String>,
    roots: &[PathBuf],
) -> Vec<String> {
    let base = check_slots_manifest(man_path, known_sha);
    if !base.problems.is_empty() {
        return base.problems;
    }
    let Ok(text) = fs::read_to_string(man_path) else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_str::<JsonValue>(&text) else {
        return Vec::new();
    };
    let Some(slots) = data.get("slots").and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    let here = man_path.parent().unwrap_or_else(|| Path::new("."));
    let root_rel = data.get("root").and_then(JsonValue::as_str).unwrap_or(".");
    let folder = here.join(root_rel);

    let mut out = Vec::new();
    for s in slots {
        let Some(so) = s.as_object() else { continue };
        let sid = so.get("id").and_then(JsonValue::as_str).unwrap_or("?");
        let origin = so.get("origin").and_then(JsonValue::as_str).unwrap_or("unknown");
        if origin == "free" {
            continue;
        }
        if origin != "ours" {
            out.push(format!("{}: origin '{}' (a release needs \"ours\")", sid, origin));
        }
        let mut files = Vec::new();
        match so.get("source").and_then(JsonValue::as_str).filter(|x| !x.is_empty()) {
            None => {
                out.push(format!(
                    "{}: no source (a release needs the picture's source in a user set)",
                    sid
                ));
            }
            Some(src) => {
                let cands: Vec<PathBuf> = if Path::new(src).is_absolute() {
                    vec![PathBuf::from(src)]
                } else {
                    roots.iter().map(|r| r.join(src)).collect()
                };
                let found: Vec<PathBuf> = cands.iter().filter(|c| c.exists()).cloned().collect();
                if found.is_empty() {
                    let sizes: Vec<u32> = so
                        .get("sizes")
                        .and_then(JsonValue::as_array)
                        .map(|a| a.iter().filter_map(|v| v.as_u64().map(|x| x as u32)).collect())
                        .unwrap_or_default();
                    let tint = so.get("tint").and_then(JsonValue::as_bool).unwrap_or(false);
                    for c in &cands {
                        for &z in &sizes {
                            if let Some(hit) = find_in_source(c, z, tint) {
                                files.push(hit);
                            }
                        }
                        if !files.is_empty() {
                            break;
                        }
                    }
                    if files.is_empty() {
                        let rs: Vec<String> =
                            roots.iter().map(|r| r.to_string_lossy().into_owned()).collect();
                        out.push(format!(
                            "{}: source '{}' is not under any source root ({})",
                            sid,
                            src,
                            rs.join(":")
                        ));
                    }
                } else {
                    collect_files_under(&found[0], &mut files);
                }
            }
        }
        if let Some(cur) = so.get("current").and_then(JsonValue::as_str) {
            if !cur.is_empty()
                && !cur.starts_with("glyph:")
                && !cur.starts_with("theme:")
                && !cur.starts_with("fluent:")
            {
                collect_files_under(&folder.join(cur), &mut files);
            }
        }
        for fp in files {
            if let Ok(bytes) = fs::read(&fp) {
                let h = sha256_hex(&bytes);
                if let Some(known_name) = known_sha.get(&h) {
                    out.push(format!(
                        "{}: {} is the known third-party file {}",
                        sid,
                        fp.display(),
                        known_name
                    ));
                }
            }
        }
    }
    out
}

fn collect_files_under(p: &Path, out: &mut Vec<PathBuf>) {
    if p.is_file() {
        out.push(p.to_path_buf());
    } else if p.is_dir() {
        if let Ok(rd) = fs::read_dir(p) {
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for e in entries {
                collect_files_under(&e, out);
            }
        }
    }
}

pub fn release_problems_for(
    folder: &Path,
    rules: &BrandRules,
    roots: &[PathBuf],
    shipped_only: bool,
    not_shipped: &[String],
    expected_root: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let man = folder.join("assets/slots.json");
    if man.is_file() {
        for p in release_icon_problems(&man, &rules.sha256, roots) {
            out.push(format!("icons: {}", p));
        }
    }
    let mut files = licences::repo_files(folder);
    if shipped_only {
        let mut s = licences::shipped(&files, not_shipped);
        for f in &files {
            if !f.contains('/') && licences::is_licence_filename(f) && !s.contains(f) {
                s.push(f.clone());
            }
        }
        s.sort();
        files = s;
    }
    let cls = licences::classify(folder, Some(&files));
    for p in licences::release_problems(&cls, expected_root) {
        out.push(format!("licence: {}", p));
    }
    out
}

pub fn tree_sources(path: &Path, chosen: &[&AppSpec]) -> Result<BTreeMap<String, PathBuf>, String> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let common_dir = |p: &Path| -> Option<PathBuf> {
        let (rc, out, _) = run_cmd(
            &[
                "git".into(),
                "-C".into(),
                p.to_string_lossy().into_owned(),
                "rev-parse".into(),
                "--path-format=absolute".into(),
                "--git-common-dir".into(),
            ],
            15.0,
            None,
            None,
        );
        if rc == Some(0) {
            let t = out.trim();
            Some(fs::canonicalize(t).unwrap_or_else(|_| PathBuf::from(t)))
        } else {
            None
        }
    };
    let Some(mine) = common_dir(&real) else {
        return Err(format!("--tree {}: not a git worktree", real.display()));
    };
    for a in chosen {
        if common_dir(&a.path).as_ref() == Some(&mine) {
            let mut m = BTreeMap::new();
            m.insert(a.dir.clone(), real);
            return Ok(m);
        }
    }
    let ids: Vec<&str> = chosen.iter().map(|a| a.id.as_str()).collect();
    Err(format!(
        "--tree {}: a worktree of none of the named apps ({})",
        real.display(),
        ids.join(", ")
    ))
}

pub fn release_trees(
    ctx: &ShellContext,
    paths_list: &[String],
    chosen: &[&AppSpec],
    chosen_is_all: bool,
) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut pool: Vec<&AppSpec> = chosen.to_vec();
    for a in &ctx.apps {
        if !pool.iter().any(|x| x.id == a.id) {
            pool.push(a);
        }
    }
    let mut out: BTreeMap<String, PathBuf> = BTreeMap::new();
    for p in paths_list {
        let expanded = PathBuf::from(expand_tilde(p, &ctx.home));
        let real = fs::canonicalize(&expanded).unwrap_or(expanded);
        if !real.is_dir() {
            return Err(format!("--tree {}: not a folder", p));
        }
        let one = if licences::worktree_top(&real) {
            let mut wt_pool = chosen.to_vec();
            for a in &ctx.apps {
                if a.kind == "library" && !wt_pool.iter().any(|x| x.id == a.id) {
                    wt_pool.push(a);
                }
            }
            tree_sources(&real, &wt_pool)?
        } else {
            let mut base = real
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if let Some(stripped) = base.strip_suffix("-dev") {
                base = stripped.to_string();
            }
            let app_matches = |a: &&AppSpec| -> bool {
                a.new_dir == base || a.dir == base || a.old_dirs.iter().any(|o| o == &base)
            };
            let hit = chosen
                .iter()
                .copied()
                .find(app_matches)
                .or_else(|| {
                    if !chosen_is_all && chosen.len() == 1 && paths_list.len() == 1 {
                        Some(chosen[0])
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    if chosen_is_all {
                        pool.iter().copied().find(app_matches)
                    } else {
                        None
                    }
                });
            let Some(app) = hit else {
                let msg = if chosen_is_all {
                    "no app in apps.toml".to_string()
                } else {
                    format!(
                        "none of the named apps ({})",
                        chosen.iter().map(|a| a.id.as_str()).collect::<Vec<_>>().join(", ")
                    )
                };
                return Err(format!(
                    "--tree {}: an exported tree (no git) of {}: name the app, or keep the repo's folder name (build/src/<repo>)",
                    p, msg
                ));
            };
            let mut m = BTreeMap::new();
            m.insert(app.dir.clone(), real);
            m
        };
        for (d, src) in one {
            if let Some(prev) = out.get(&d) {
                if prev != &src {
                    return Err(format!(
                        "--tree: two trees of {} ({}, {}): give one",
                        d,
                        prev.display(),
                        src.display()
                    ));
                }
            }
            out.insert(d, src);
        }
    }
    Ok(out)
}

/// One repo's row: brand words, personal details, licence file and slots over `files`.
pub(crate) fn brand_row(
    name: &str,
    folder: &Path,
    files: &[String],
    rules: &BrandRules,
    shipped_only: bool,
    extra: &[String],
    expected_root: Option<String>,
) -> BrandRow {
    let exported = !licences::worktree_top(folder);
    let mut rep = scan_paths(folder, files, rules);
    let ship_set: BTreeSet<String> = licences::shipped(files, extra).into_iter().collect();
    let ship_hits: Vec<BrandHit> = rep
        .hits
        .iter()
        .filter(|h| ship_set.contains(&h.file))
        .cloned()
        .collect();
    let ship_counts = count_terms(&ship_hits);
    let ship_files = ship_set
        .iter()
        .filter(|r| {
            folder
                .join(r)
                .symlink_metadata()
                .map(|m| m.is_file() && !m.file_type().is_symlink())
                .unwrap_or(false)
        })
        .count();

    let all_scope = ScopeCounts {
        files: rep.files,
        brand: rep.hits.len(),
        counts: rep.counts.clone(),
    };
    let ship_scope = ScopeCounts {
        files: ship_files,
        brand: ship_hits.len(),
        counts: ship_counts.clone(),
    };
    let lf = licences::root_licence_file(folder, Some(files));

    if shipped_only {
        rep.hits = ship_hits;
        rep.counts = ship_counts;
        rep.clean = rep.hits.is_empty();
        rep.files = ship_files;
    }
    let man = folder.join("assets/slots.json");
    let slots = if man.is_file() {
        Some(check_slots_manifest(&man, &rules.sha256))
    } else {
        None
    };
    BrandRow {
        repo: name.to_string(),
        path: folder.to_string_lossy().into_owned(),
        exported,
        all: all_scope,
        shipped: ship_scope,
        licence_file: lf,
        expected_root,
        scope: if shipped_only { "shipped" } else { "tracked" }.into(),
        files: rep.files,
        brand: rep.hits.len(),
        counts: rep.counts.clone(),
        personal: rep.personal.len(),
        personal_counts: rep.personal_counts.clone(),
        report: rep,
        slots,
        release: None,
    }
}

pub fn brand_scan(
    targets: &[(String, PathBuf)],
    rules: &BrandRules,
    shipped_only: bool,
    not_shipped: &BTreeMap<String, Vec<String>>,
    expected_roots: &BTreeMap<String, String>,
) -> Vec<BrandRow> {
    let scan_one = |(name, folder): &(String, PathBuf)| -> BrandRow {
        let extra = not_shipped.get(name).map(Vec::as_slice).unwrap_or(&[]);
        let files = licences::repo_files(folder);
        brand_row(name, folder, &files, rules, shipped_only, extra, expected_roots.get(name).cloned())
    };

    if targets.len() <= 1 {
        return targets.iter().map(scan_one).collect();
    }

    let n_workers = targets.len().min(16);
    let results: std::sync::Mutex<Vec<Option<BrandRow>>> =
        std::sync::Mutex::new(vec![None; targets.len()]);
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..n_workers {
            let results = &results;
            let next_idx = &next_idx;
            s.spawn(move || loop {
                let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= targets.len() {
                    break;
                }
                let row = scan_one(&targets[i]);
                results.lock().unwrap()[i] = Some(row);
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect()
}

fn count_terms(hits: &[BrandHit]) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    for h in hits {
        *map.entry(h.term.clone()).or_insert(0) += 1;
    }
    map
}

pub fn local_line(loc: &LocalRulesState) -> String {
    let where_s = loc.path.as_deref().unwrap_or("-");
    if loc.state == "loaded" {
        format!("local rules: {} (loaded, {} rule lines)", where_s, loc.lines)
    } else if loc.why.is_empty() {
        format!("local rules: {} ({})", where_s, loc.state)
    } else {
        format!("local rules: {} ({}: {})", where_s, loc.state, loc.why)
    }
}

pub fn brand_rules_lines(rows: &[BrandRow]) -> Vec<String> {
    let Some(rep) = rows.iter().find_map(|r| r.report.local_rules.as_ref().map(|_| &r.report)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(loc) = &rep.local_rules {
        out.push(local_line(loc));
    }
    for p in &rep.rule_problems {
        out.push(format!(
            "bad rule line (skipped): {}:{} {}: {}",
            p.source, p.line, p.why, p.text
        ));
    }
    out
}

pub fn brand_line(r: &BrandRow) -> String {
    let mut top_pairs: Vec<(&String, &usize)> = r.report.counts.iter().collect();
    top_pairs.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let top: String = top_pairs
        .into_iter()
        .take(4)
        .map(|(k, v)| format!("{} {}", k, v))
        .collect::<Vec<_>>()
        .join(", ");

    let slots_s = match &r.slots {
        None => "no slot manifest".to_string(),
        Some(s) => {
            let n_slots = s.counts.get("slots").copied().unwrap_or(0);
            let parts: Vec<String> = s
                .counts
                .iter()
                .filter(|(k, v)| k.as_str() != "slots" && **v > 0)
                .map(|(k, v)| format!("{} {}", k, v))
                .collect();
            let extra = if !s.problems.is_empty() || !s.warnings.is_empty() {
                format!("; {} problems, {} warnings", s.problems.len(), s.warnings.len())
            } else {
                String::new()
            };
            format!("slots {} ({}){}", n_slots, parts.join(", "), extra)
        }
    };

    let exp = r.expected_root.as_deref().unwrap_or(licences::CODE);
    let lic_s = if !r.licence_file.present {
        "  LICENSE missing".to_string()
    } else if r.licence_file.unlicense {
        "  LICENSE ok".to_string()
    } else if exp != licences::CODE
        && licences::root_matches(r.licence_file.spdx.as_deref(), exp)
    {
        format!(
            "  LICENSE ok ({})",
            r.licence_file.spdx.as_deref().unwrap_or("?")
        )
    } else {
        format!(
            "  LICENSE {}",
            r.licence_file.spdx.as_deref().unwrap_or("?")
        )
    };

    let brand_col = if r.report.clean {
        "clean".to_string()
    } else {
        r.report.hits.len().to_string()
    };
    let pers_col = if r.report.personal_clean {
        "clean".to_string()
    } else {
        r.report.personal.len().to_string()
    };
    let top_suffix = if top.is_empty() {
        String::new()
    } else {
        format!("  [{}]", top)
    };
    format!(
        "{:<20} {:>5} files  brand {:<5} personal {:<4} {}{}{}",
        r.repo, r.report.files, brand_col, pers_col, slots_s, lic_s, top_suffix
    )
}

fn print_detail_report(r: &BrandRow, limit: usize) {
    let rep = &r.report;
    println!(
        "      brand: {}",
        if rep.hits.is_empty() {
            "clean".to_string()
        } else {
            format!("{} hits", rep.hits.len())
        }
    );
    if !rep.counts.is_empty() {
        let s: Vec<String> = rep.counts.iter().map(|(k, v)| format!("{} {}", k, v)).collect();
        println!("        {}", s.join(", "));
    }
    for h in rep.hits.iter().take(limit) {
        println!("        {}:{} {} [{}] {}", h.file, h.line, h.where_hit, h.term, h.text);
    }
    if rep.hits.len() > limit {
        println!("        ... {} more", rep.hits.len() - limit);
    }

    println!(
        "      personal: {}",
        if rep.personal.is_empty() {
            "clean".to_string()
        } else {
            format!("{} hits", rep.personal.len())
        }
    );
    if !rep.personal_counts.is_empty() {
        let s: Vec<String> = rep
            .personal_counts
            .iter()
            .map(|(k, v)| format!("{} {}", k, v))
            .collect();
        println!("        {}", s.join(", "));
    }
    for h in rep.personal.iter().take(limit) {
        println!("        {}:{} {} [{}] {}", h.file, h.line, h.where_hit, h.label, h.text);
    }
    if rep.personal.len() > limit {
        println!("        ... {} more", rep.personal.len() - limit);
    }
    if let Some(slots) = &r.slots {
        for p in slots.problems.iter().chain(slots.warnings.iter()) {
            println!("      slots: {}", p);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_brand(
    ctx: &ShellContext,
    names: &[String],
    all_flag: bool,
    detail: bool,
    as_json: bool,
    trees: &[String],
    shipped_only: bool,
    release: bool,
) -> Result<i32, String> {
    let lib_base = match brand_library_dir(ctx) {
        Ok(p) => p,
        Err(why) => {
            if as_json {
                println!("{}", serde_json::json!({"error": why}));
            } else {
                println!("brand check: {}", why);
            }
            return Ok(2);
        }
    };
    let rules = match load_brand_rules(ctx, &lib_base) {
        Ok(r) => r,
        Err(why) => {
            if as_json {
                println!("{}", serde_json::json!({"error": why}));
            } else {
                println!("brand check: {}", why);
            }
            return Ok(2);
        }
    };

    let eff_names: &[String] = if all_flag { &[] } else { names };
    let chosen: Vec<&AppSpec> = if eff_names.is_empty() {
        ctx.apps.iter().collect()
    } else {
        ctx.pick(eff_names, "--brand-check")?
    };
    let (rust_trees, app_trees) = brand_rust::split_rust_trees(ctx, trees);
    if rust_trees.len() > 1 {
        let shown: Vec<String> = rust_trees.iter().map(|p| p.display().to_string()).collect();
        return Err(format!("--tree: two Rust workspaces ({}): give one", shown.join(", ")));
    }
    let tree_map = if !app_trees.is_empty() {
        release_trees(ctx, &app_trees, &chosen, eff_names.is_empty())?
    } else {
        BTreeMap::new()
    };

    let only_trees = (!tree_map.is_empty() || !rust_trees.is_empty()) && eff_names.is_empty() && !all_flag;
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();
    for a in &chosen {
        if seen.contains(&a.dir) || (only_trees && !tree_map.contains_key(&a.dir)) {
            continue;
        }
        seen.insert(a.dir.clone());
        let p = tree_map.get(&a.dir).cloned().unwrap_or_else(|| a.path.clone());
        targets.push((a.dir.clone(), p));
    }

    let mut not_shipped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut expected_map: BTreeMap<String, String> = BTreeMap::new();
    for a in &ctx.apps {
        if !a.not_shipped.is_empty() {
            not_shipped
                .entry(a.dir.clone())
                .or_default()
                .extend(a.not_shipped.iter().cloned());
        }
        expected_map.insert(
            a.dir.clone(),
            a.root_licence
                .clone()
                .unwrap_or_else(|| licences::CODE.to_string()),
        );
    }

    let mut found = brand_scan(&targets, &rules, shipped_only, &not_shipped, &expected_map);
    for root in &rust_trees {
        found.push(brand_rust::rust_workspace_row(root, &rules, shipped_only));
    }
    if release {
        let roots = asset_source_roots(ctx);
        for r in &mut found {
            let ns = not_shipped
                .get(&r.repo)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let exp = expected_map
                .get(&r.repo)
                .map(String::as_str)
                .unwrap_or(licences::CODE);
            r.release = Some(release_problems_for(
                Path::new(&r.path),
                &rules,
                &roots,
                shipped_only,
                ns,
                exp,
            ));
        }
    }

    if as_json {
        println!("{}", pretty_json_1(&found));
    } else {
        println!(
            "brand check (library {}): banned words in text and file names, known asset hashes, personal details, slots{}",
            ctx.tilde(&lib_base),
            if shipped_only {
                "; brand hits counted on the SHIPPED files only (no tests/, docs, packaging)"
            } else {
                ""
            }
        );
        for line in brand_rules_lines(&found) {
            println!("{}", line);
        }
        for r in &found {
            println!("{}", brand_line(r));
            if detail || found.len() == 1 {
                print_detail_report(r, if detail { 400 } else { 60 });
            }
        }
        let hits: usize = found.iter().map(|r| r.report.hits.len()).sum();
        let pers: usize = found.iter().map(|r| r.report.personal.len()).sum();
        let clean_n = found
            .iter()
            .filter(|r| r.report.clean && r.report.personal_clean)
            .count();
        println!(
            "\nTOTAL: {} repos, {} clean; {} brand hits{}, {} personal details",
            found.len(),
            clean_n,
            hits,
            if shipped_only { " in shipped files" } else { "" },
            pers
        );

        let nolic: Vec<&str> = found
            .iter()
            .filter(|r| !r.licence_file.present)
            .map(|r| r.repo.as_str())
            .collect();
        let expected_other: Vec<String> = found
            .iter()
            .filter(|r| {
                let exp = r.expected_root.as_deref().unwrap_or(licences::CODE);
                r.licence_file.present
                    && !r.licence_file.unlicense
                    && exp != licences::CODE
                    && licences::root_matches(r.licence_file.spdx.as_deref(), exp)
            })
            .map(|r| {
                format!(
                    "{} ({})",
                    r.repo,
                    r.licence_file.spdx.as_deref().unwrap_or("?")
                )
            })
            .collect();
        let other: Vec<String> = found
            .iter()
            .filter(|r| {
                let exp = r.expected_root.as_deref().unwrap_or(licences::CODE);
                r.licence_file.present
                    && !r.licence_file.unlicense
                    && !(exp != licences::CODE
                        && licences::root_matches(r.licence_file.spdx.as_deref(), exp))
            })
            .map(|r| {
                format!(
                    "{} ({})",
                    r.repo,
                    r.licence_file.spdx.as_deref().unwrap_or("?")
                )
            })
            .collect();
        let unl_count = found.iter().filter(|r| r.licence_file.unlicense).count();
        println!(
            "LICENSE: {} of {} repos have the Unlicense as their root LICENSE{}{}{}",
            unl_count,
            found.len(),
            if nolic.is_empty() {
                String::new()
            } else {
                format!("; missing in {}: {}", nolic.len(), nolic.join(" "))
            },
            if expected_other.is_empty() {
                String::new()
            } else {
                format!("; expected other: {}", expected_other.join(", "))
            },
            if other.is_empty() {
                String::new()
            } else {
                format!("; another licence: {}", other.join(", "))
            }
        );

        if release {
            println!(
                "\nRELEASE GATE (icons: origin / source / known hashes; licences: every {}file, root LICENSE)",
                if shipped_only { "shipped " } else { "" }
            );
            let mut pass_n = 0;
            for r in &found {
                let rel = r.release.as_deref().unwrap_or(&[]);
                if rel.is_empty() {
                    pass_n += 1;
                    println!("{:<20} ok", r.repo);
                } else {
                    println!(
                        "{:<20} FAIL  {} problem{}",
                        r.repo,
                        rel.len(),
                        if rel.len() == 1 { "" } else { "s" }
                    );
                    let cap = if detail { 1000 } else { 60 };
                    for p in rel.iter().take(cap) {
                        println!("    - {}", p);
                    }
                    if rel.len() > cap && !detail {
                        println!("    - … {} more (--detail)", rel.len() - cap);
                    }
                }
            }
            println!("release gate: {} of {} repos pass", pass_n, found.len());
        }
    }

    let clean = found
        .iter()
        .all(|r| r.report.clean && r.report.personal_clean);
    if release {
        let rel_ok = found
            .iter()
            .all(|r| r.release.as_deref().map(|v| v.is_empty()).unwrap_or(true));
        Ok(if clean && rel_ok { 0 } else { 1 })
    } else {
        Ok(if clean { 0 } else { 1 })
    }
}

pub fn run_brand_step(
    ctx: &ShellContext,
    chosen: &[&AppSpec],
    tree_map: &BTreeMap<String, PathBuf>,
) -> Vec<JsonValue> {
    let Ok(lib_base) = brand_library_dir(ctx) else {
        println!("\nbrand check (report only): library not found");
        return Vec::new();
    };
    let Ok(rules) = load_brand_rules(ctx, &lib_base) else {
        println!("\nbrand check (report only): rules not found");
        return Vec::new();
    };
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();
    for a in chosen {
        if seen.insert(a.dir.clone()) {
            let p = tree_map.get(&a.dir).cloned().unwrap_or_else(|| a.path.clone());
            targets.push((a.dir.clone(), p));
        }
    }
    let found = brand_scan(&targets, &rules, false, &BTreeMap::new(), &BTreeMap::new());
    println!("\nbrand check (report only; details: --brand-check APP):");
    for line in brand_rules_lines(&found) {
        println!("  {}", line);
    }
    for r in &found {
        println!("  {}", brand_line(r));
    }
    found
        .iter()
        .map(|r| {
            serde_json::json!({
                "repo": r.repo,
                "files": r.report.files,
                "brand": r.report.hits.len(),
                "counts": r.report.counts,
                "personal": r.report.personal.len(),
                "personal_counts": r.report.personal_counts,
                "local_rules": r.report.local_rules.as_ref().map(|l| l.state.as_str()),
                "slots": r.slots.as_ref().map(|s| &s.counts),
            })
        })
        .collect()
}
