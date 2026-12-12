//! `--brand-check --tree <Rust workspace>`: the native Rust workspace (no app of apps.toml) is
//! scanned as one repo, with the agent-session gate environment names and test deny-lists allowed.
//!
//! This file holds the brand check's own rules and test data, so it allows itself.

use crate::brand::{brand_row, BrandRow, BrandRules, RuleProblem};
use crate::env_paths::{expand_tilde, ShellContext};
use crate::licences;
use crate::regex_lite::Regex;
use std::fs;
use std::path::{Path, PathBuf};

/// Repo name of the native Rust workspace in brand reports (it is no app of apps.toml).
pub const RUST_WORKSPACE_REPO: &str = "nfua-rust";
/// Folders of the workspace whose tracked files are scanned: every crate's sources and data.
pub const RUST_SCAN_DIRS: &[&str] = &["apps/", "crates/"];

/// Allow rules of the workspace. The functional agent-session gate environment names (the apps
/// read them to turn read-only inside an agent session and hide vendor credentials) are allowed
/// by [`blank_gate_env_tokens`], which matches them by hashed prefix (`agent_gate`), so no name
/// is spelled here. Prose, identifiers and lower-case names are still reported.
pub const RUST_GATE_ENV_ALLOW: &[&str] = &[
    // Official test deny-lists: `let banned = ["windows", …];` is the list a test checks against.
    r"(?<=let banned = \[)[^\]]*",
    // Powers of ten (`pow10`, `mul_pow10`): arithmetic, not the old short name.
    r"(?<![A-Za-z0-9])(?:[a-z0-9]+_)*pow10(?![A-Za-z0-9])",
];

/// Files whose data needs a banned word, `(GLOB, "TERM,TERM…")` as in `[allow-file]`.
pub const RUST_ALLOW_FILES: &[(&str, &str)] = &[
    // This file: the brand check's own rules and test data for the workspace.
    ("apps/nfua-shell-rs/src/brand_rust.rs", "*"),
    // Bilinear sample weights w00 / w10 / w01 / w11.
    ("apps/nfua-lockscreen-rs/src/graphics.rs", "w10"),
    ("apps/nfua-photoviewer-rs/src/ui.rs", "w10"),
    ("apps/nfua-settings-rs/src/mouseprops.rs", "w10"),
    ("crates/nfua-common-rs/src/icon_loader.rs", "w10"),
    // The Unicode (CLDR) name of the zodiac emoji.
    ("apps/nfua-clipboard-rs/src/emoji_data.rs", "gemini"),
];

/// A native Rust workspace: a `Cargo.toml` with a `[workspace]` table and `crates/nfua-common-rs`.
pub fn is_rust_workspace(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path.join("Cargo.toml")) else { return false };
    let has_table = text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .any(|l| l == "[workspace]");
    has_table && path.join("crates/nfua-common-rs").is_dir()
}

/// The tracked files of a Rust workspace that belong to its crates.
pub fn rust_workspace_files(files: &[String]) -> Vec<String> {
    files
        .iter()
        .filter(|f| RUST_SCAN_DIRS.iter().any(|d| f.starts_with(d)))
        .cloned()
        .collect()
}

/// A gate environment name: an agent-session, vendor-credential or tool-family prefix.
fn is_gate_env_name(tok: &[u8]) -> bool {
    nfua_common_rs::agent_gate::is_secret_env_key(tok) || nfua_common_rs::agent_gate::is_family_env_key(tok)
}

/// Blank (same length) the gate environment names in `text`:
/// - an upper-case token `[A-Z][A-Z0-9_]*` with no letter before it and no lower-case letter
///   after it, whose prefix is a gate name (also inside a longer name after `_` or a digit);
/// - gate tests: a quoted lower-case `"name_x"` whose upper-case form is a gate name (prefixes
///   ignore case), and a quoted `"X…"` probe that a gate name follows (a non-prefix must not match).
pub fn blank_gate_env_tokens(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let is_upper_tail = |c: u8| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_';
    let is_lower_tail = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        let prev = if i > 0 { b[i - 1] } else { 0 };
        if prev.is_ascii_alphabetic() || !b[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let upper = b[i].is_ascii_uppercase();
        let mut j = i + 1;
        while j < b.len() && if upper { is_upper_tail(b[j]) } else { is_lower_tail(b[j]) } {
            j += 1;
        }
        let tok = &b[i..j];
        let quoted = prev == b'"' && b.get(j) == Some(&b'"');
        let allowed = if upper {
            (!b.get(j).is_some_and(|c| c.is_ascii_lowercase()) && is_gate_env_name(tok))
                || (quoted && tok.len() > 1 && tok[0] == b'X' && is_gate_env_name(&tok[1..]))
        } else {
            quoted
                && tok.iter().position(|&c| c == b'_').is_some_and(|u| u > 0 && u + 1 < tok.len())
                && is_gate_env_name(&tok.to_ascii_uppercase())
        };
        if allowed {
            out[i..j].fill(b' ');
            i = j;
        } else {
            i += 1;
        }
    }
    // Only ASCII bytes were replaced by ASCII spaces, so the text stays valid UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// The library's rules plus the workspace's gate-env allow list and deny-list files.
pub fn rust_workspace_rules(base: &BrandRules) -> BrandRules {
    let mut rules = base.clone();
    rules.allow_blank.push(blank_gate_env_tokens);
    for pat in RUST_GATE_ENV_ALLOW {
        match Regex::new(pat) {
            Ok(rx) => rules.allow.push(rx),
            Err(e) => rules.problems.push(RuleProblem {
                source: "rust-workspace".into(),
                line: 0,
                text: (*pat).into(),
                why: format!("bad regular expression: {e}"),
            }),
        }
    }
    for (glob, terms) in RUST_ALLOW_FILES {
        let set = terms.split(',').map(|t| t.trim().to_ascii_lowercase()).collect();
        rules.allow_file.push(((*glob).to_string(), set));
    }
    rules
}

/// Split `--tree` paths into Rust workspaces (canonical) and the rest (as given).
pub fn split_rust_trees(ctx: &ShellContext, trees: &[String]) -> (Vec<PathBuf>, Vec<String>) {
    let mut rust = Vec::new();
    let mut other = Vec::new();
    for t in trees {
        let expanded = PathBuf::from(expand_tilde(t, &ctx.home));
        let real = fs::canonicalize(&expanded).unwrap_or(expanded);
        if real.is_dir() && is_rust_workspace(&real) {
            if !rust.contains(&real) {
                rust.push(real);
            }
        } else {
            other.push(t.clone());
        }
    }
    (rust, other)
}

/// Brand row of a Rust workspace: its crates' tracked files with the workspace rules.
pub fn rust_workspace_row(root: &Path, rules: &BrandRules, shipped_only: bool) -> BrandRow {
    let all = licences::repo_files(root);
    let files = rust_workspace_files(&all);
    let rules = rust_workspace_rules(rules);
    let mut row = brand_row(RUST_WORKSPACE_REPO, root, &files, &rules, shipped_only, &[], None);
    // The root LICENSE lies beside Cargo.toml, outside the scanned crate folders.
    row.licence_file = licences::root_licence_file(root, Some(&all));
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brand::{parse_rules, scan_paths};
    use std::collections::BTreeSet;
    use std::env;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = env::temp_dir().join(format!("nfua-shell-brand-rs-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn put(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn base_rules() -> BrandRules {
        parse_rules("[banned]\nwin10\nw10\nwindows\nclaude\nantigravity\nanthropic\ngemini\n", "test")
    }

    #[test]
    fn workspace_is_recognised_by_its_manifest_and_common_crate() {
        let t = Tmp::new("detect");
        assert!(!is_rust_workspace(&t.0), "no Cargo.toml");
        t.put("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"crates/nfua-common-rs\"]\n");
        assert!(!is_rust_workspace(&t.0), "no crates/nfua-common-rs");
        t.put("crates/nfua-common-rs/Cargo.toml", "[package]\nname = \"nfua-common-rs\"\n");
        assert!(is_rust_workspace(&t.0));
        t.put("Cargo.toml", "[package]\nname = \"one\"\n# [workspace]\n");
        assert!(!is_rust_workspace(&t.0), "a single crate (and a commented table) is no workspace");
        t.put("Cargo.toml", "  [workspace]   # all crates\n");
        assert!(is_rust_workspace(&t.0));
    }

    #[test]
    fn only_crate_folders_are_scanned() {
        let files: Vec<String> = ["Cargo.toml", "README.md", "apps/a/src/lib.rs", "crates/c/src/x.rs", "docs/w.md", "appsx/y.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(rust_workspace_files(&files), vec!["apps/a/src/lib.rs".to_string(), "crates/c/src/x.rs".into()]);
    }

    #[test]
    fn gate_env_prefixes_and_deny_lists_pass_while_real_names_are_reported() {
        let rules = rust_workspace_rules(&base_rules());
        assert!(rules.problems.is_empty(), "{:?}", rules.problems);
        let t = Tmp::new("scan");
        let clean = [
            r#"const PREFIXES: &[&[u8]] = &[b"CLAUDE", b"ANTIGRAVITY_", b"AGY_"];"#,
            r#"if env::var_os("CLAUDECODE").is_some() || env::var_os("CLAUDE_CODE_ENTRYPOINT").is_some() {}"#,
            r#"let hidden = ["ANTHROPIC_API_KEY", "ANTIGRAVITY_CSRF_TOKEN", "GEMINI_CLI"];"#,
            r#"assert!(session_var("claude_x")); assert!(!session_var("XCLAUDE"));"#,
            r#"let blob = b"PATH=/bin\0CLAUDECODE=1\0";"#,
            r#"let banned = ["windows", "microsoft", "win10", "win7", "segoe"];"#,
            "let q = self.mant.div_pow10(drop); let one = BigUint::pow10(3);",
        ];
        let reported = [
            "pub fn in_claude_or_automation_env() -> bool {",
            "// Like Claude's status menu",
            r#"let name = "win10-start";"#,
            "let w10 = wx * (1.0 - wy);",
            "// Gemini tray icon",
        ];
        for (i, line) in clean.iter().enumerate() {
            t.put(&format!("apps/a/src/clean{i}.rs"), line);
        }
        for (i, line) in reported.iter().enumerate() {
            t.put(&format!("crates/c/src/hit{i}.rs"), line);
        }
        t.put("apps/nfua-photoviewer-rs/src/ui.rs", "let w10 = wx * iwy;\n");
        let files: Vec<String> = (0..clean.len())
            .map(|i| format!("apps/a/src/clean{i}.rs"))
            .chain((0..reported.len()).map(|i| format!("crates/c/src/hit{i}.rs")))
            .chain(["apps/nfua-photoviewer-rs/src/ui.rs".to_string()])
            .collect();
        let rep = scan_paths(&t.0, &files, &rules);
        assert_eq!(rep.files, files.len());
        let hit_files: BTreeSet<&str> = rep.hits.iter().map(|h| h.file.as_str()).collect();
        for i in 0..clean.len() {
            assert!(!hit_files.contains(format!("apps/a/src/clean{i}.rs").as_str()), "{:?}", rep.hits);
        }
        for i in 0..reported.len() {
            assert!(hit_files.contains(format!("crates/c/src/hit{i}.rs").as_str()), "line {i} not reported: {:?}", rep.hits);
        }
        assert!(!hit_files.contains("apps/nfua-photoviewer-rs/src/ui.rs"), "bilinear weights are allowed there");

        // The same lines with the plain library rules: the allow list is what clears them.
        let plain = scan_paths(&t.0, &files, &base_rules());
        assert!(plain.hits.iter().any(|h| h.file == "apps/a/src/clean0.rs"));
        assert!(plain.hits.iter().any(|h| h.file == "apps/a/src/clean5.rs"));
    }

    #[test]
    fn gate_env_tokens_are_blanked_by_hashed_prefix_only() {
        let blank = |s: &str| blank_gate_env_tokens(s);
        // Same length, only the gate names blanked.
        let s = r#"k == "CLAUDECODE" || k.starts_with("AGY_") && x == MY_ANTHROPIC_KEY"#;
        assert_eq!(blank(s).len(), s.len());
        assert_eq!(blank(s), r#"k == "          " || k.starts_with("    ") && x == MY_             "#);
        assert_eq!(blank("CODEX_SANDBOX OPENAI_API_KEY GEMINI_CLI_X ANTIGRAVITY"), "                                                     ");
        // No letter before, no lower-case letter after.
        assert_eq!(blank("XCLAUDE CLAUDEx Claude"), "XCLAUDE CLAUDEx Claude");
        // Digits before are fine (an environ blob), plain words are not gate names.
        assert_eq!(blank(r"\0CLAUDE_X=1"), r"\0        =1");
        assert_eq!(blank("GEMINI ANTHROPIC WINDOWS"), "GEMINI ANTHROPIC WINDOWS");
        // Quoted test forms.
        assert_eq!(blank(r#"f("claude_x") f("XCLAUDE") f("XPATH")"#), r#"f("        ") f("       ") f("XPATH")"#);
        assert_eq!(blank(r#"f("claude") f("claude_") f(claude_x)"#), r#"f("claude") f("claude_") f(claude_x)"#);
        // Non-ASCII text stays intact.
        assert_eq!(blank("Привіт CLAUDE_X ї"), "Привіт          ї");
    }

    #[test]
    fn rust_workspace_row_reads_the_root_licence_and_names_the_repo() {
        let t = Tmp::new("row");
        t.put("Cargo.toml", "[workspace]\n");
        t.put("crates/nfua-common-rs/src/lib.rs", "pub fn ok() {}\n");
        t.put("apps/x/src/lib.rs", "// in_claude_env\n");
        t.put("LICENSE", "This is free and unencumbered software released into the public domain.\n");
        t.put("README.md", "win10 notes outside the crates are not scanned\n");
        let row = rust_workspace_row(&t.0, &base_rules(), false);
        assert_eq!(row.repo, RUST_WORKSPACE_REPO);
        assert_eq!(row.files, 2, "only apps/ and crates/");
        assert_eq!(row.brand, 1);
        assert_eq!(row.counts.get("claude"), Some(&1));
        assert!(row.licence_file.present, "the root LICENSE is found: {:?}", row.licence_file);
    }
}

