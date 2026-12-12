//! Ukrainian and English only: no letters that exist in Russian but never in Ukrainian
//! (yeru, e, io, hard sign) in the sources of the Beta 9.0 apps and crates.
//!
//! Allowed: guard tests that list those letters on purpose, byte-to-char code page tables
//! (CP866) that must hold the full Cyrillic range to decode old archive names, and the native
//! names of other languages that use those letters (Bulgarian, Kyrgyz).

use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN: [char; 8] = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];

const CRATES: &[&str] = &[
    "apps/nfua-taskmgr-rs",
    "apps/nfua-sysprop-rs",
    "apps/nfua-hud-settings-rs",
    "apps/nfua-hud-rs",
    "apps/nfua-settings-rs",
    "apps/nfua-greeter-rs",
    "apps/nfua-dm-rs",
    "apps/nfua-lockscreen-rs",
    "apps/nfua-restore-rs",
    "apps/nfua-cleanup-rs",
    "apps/nfua-install-rs",
    "apps/nfua-programs-rs",
    "apps/nfua-firewall-rs",
    "apps/nfua-latency-probe-rs",
    "apps/nfua-taskbar-rs",
    "apps/nfua-sound-rs",
    "apps/nfua-explorer-rs",
    "apps/nfua-archive-rs",
    "apps/nfua-arcworker-rs",
    "apps/nfua-capture-d",
    "apps/nfua-splash-rs",
    "apps/nfua-bootctl-rs",
    "apps/nfua-sched-rs",
    "apps/nfua-shell-bin",
    "crates/nfua-archive-core",
    "crates/nfua-capture-proto",
    "crates/nfua-mux",
    "crates/nfua-btrfs-rs",
    "crates/nfua-bpf",
    "crates/nfua-bootlogo",
];

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Native names of languages other than Russian that use those letters.
const NATIVE_NAMES: &[&str] = &["\u{411}\u{44a}\u{43b}\u{433}\u{430}\u{440}\u{441}\u{43a}\u{438}", "\u{41a}\u{44b}\u{440}\u{433}\u{44b}\u{437}\u{447}\u{430}"];

/// A line that lists the forbidden letters on purpose: a guard test, a code page table or a
/// language's own name.
fn allowed(line: &str) -> bool {
    if NATIVE_NAMES.iter().any(|n| line.contains(n)) && !line.chars().any(|c| c == '\u{44d}' || c == '\u{451}') {
        return true;
    }
    let hits = line.chars().filter(|c| FORBIDDEN.contains(c)).count();
    let guard = hits >= 3
        && ["contains", "matches!", "banned", "forbidden", "never", "any("].iter().any(|k| line.contains(k));
    let code_page = line.contains("CP866") || line.contains("const CYRILLIC");
    guard || code_page
}

#[test]
fn beta9_sources_have_no_russian_letters() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for c in CRATES {
        let dir = root.join(c);
        assert!(dir.is_dir(), "{c} is missing");
        rs_files(&dir.join("src"), &mut files);
        rs_files(&dir.join("tests"), &mut files);
    }
    assert!(files.len() > 200, "only {} files found", files.len());
    let mut bad = Vec::new();
    for f in &files {
        let text = fs::read_to_string(f).unwrap_or_default();
        for (i, line) in text.lines().enumerate() {
            if line.chars().any(|c| FORBIDDEN.contains(&c)) && !allowed(line) {
                bad.push(format!("{}:{}: {}", f.strip_prefix(&root).unwrap_or(f).display(), i + 1, line.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "Russian-only letters found:\n{}", bad.join("\n"));
}

#[test]
fn the_check_catches_a_russian_word() {
    let line = "    (\"Save\", \"\u{421}\u{43e}\u{445}\u{440}\u{430}\u{43d}\u{438}\u{442}\u{44c} \u{44d}\u{442}\u{43e}\"),";
    assert!(line.chars().any(|c| FORBIDDEN.contains(&c)));
    assert!(!allowed(line));
}
