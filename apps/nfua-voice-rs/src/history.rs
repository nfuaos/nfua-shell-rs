//! Recent voice command history parsed from `~/.cache/nfua/voice/voice.log`
//! mirroring `nfua-voice/history.py`.

use crate::wire;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub time: String,
    pub heard: String,
    pub ok: bool,
    pub say: String,
    pub dry_run: bool,
    pub kind: String,
}

/// Unquote a Python repr string literal (`'...'` or `"..."`) handling common escapes.
fn unquote_py_str(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.len() < 2 {
        return None;
    }
    let bytes = raw.as_bytes();
    let quote = bytes[0];
    if (quote != b'\'' && quote != b'"') || bytes[bytes.len() - 1] != quote {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Parse one log line written by the voice daemon:
/// `[YYYY-MM-DD HH:MM:SS] (heard|confirmed) 'text' [in N ms] [[lang]] -> (OK|NO): say`
pub fn parse_line(line: &str) -> Option<HistoryEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    if !line.starts_with('[') || line.len() < 23 {
        return None;
    }
    if line.as_bytes()[20] != b']' || line.as_bytes()[21] != b' ' {
        return None;
    }
    let time = &line[1..20];
    if !time
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | ' '))
    {
        return None;
    }
    let rest = &line[22..];
    let (kind, after_kind) = if let Some(r) = rest.strip_prefix("heard ") {
        ("heard", r)
    } else if let Some(r) = rest.strip_prefix("confirmed ") {
        ("confirmed", r)
    } else {
        return None;
    };
    let (left, right) = after_kind.rsplit_once(" -> ")?;
    let (ok, say_raw) = if let Some(s) = right.strip_prefix("OK: ") {
        (true, s)
    } else if let Some(s) = right.strip_prefix("NO: ") {
        (false, s)
    } else {
        return None;
    };

    // Strip optional trailing ` [lang]` and ` in N ms` from `left`
    let mut heard_lit = left.trim_end();
    if heard_lit.ends_with(']') {
        if let Some(open) = heard_lit.rfind(" [") {
            let tag = &heard_lit[open + 2..heard_lit.len() - 1];
            if !tag.is_empty() && tag.chars().all(|c| c.is_ascii_lowercase() || c == '?') {
                heard_lit = &heard_lit[..open];
            }
        }
    }
    if let Some(without_ms) = heard_lit.strip_suffix(" ms") {
        if let Some(idx) = without_ms.rfind(" in ") {
            let num = &without_ms[idx + 4..];
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                heard_lit = &without_ms[..idx];
            }
        }
    }

    let heard = unquote_py_str(heard_lit)?.trim().to_string();
    let dry_run = say_raw.ends_with(" (dry run)");
    let mut say = say_raw
        .strip_suffix(" (dry run)")
        .unwrap_or(say_raw)
        .to_string();
    if say.ends_with(')') {
        if let Some(idx) = say.rfind(" (fixed: ") {
            say.truncate(idx);
        }
    }

    Some(HistoryEntry {
        time: time.to_string(),
        heard,
        ok,
        say,
        dry_run,
        kind: kind.to_string(),
    })
}

pub fn read_from(path: &Path, limit: usize) -> Vec<HistoryEntry> {
    // Lossy: one corrupt / non-UTF-8 byte in the log must not hide the whole history.
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let raw = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for line in raw.lines() {
        if let Some(e) = parse_line(line) {
            out.push(e);
        }
    }
    out.reverse();
    out.truncate(limit);
    out
}

pub fn read(limit: usize) -> Vec<HistoryEntry> {
    read_from(&wire::log_path(), limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_history_lines() {
        let e1 = parse_line(
            "[2026-11-19 11:30:00] heard 'Open Paint.' in 120 ms [en] -> OK: Opening Paint",
        )
        .unwrap();
        assert_eq!(e1.time, "2026-11-19 11:30:00");
        assert_eq!(e1.heard, "Open Paint.");
        assert!(e1.ok);
        assert_eq!(e1.say, "Opening Paint");
        assert!(!e1.dry_run);
        assert_eq!(e1.kind, "heard");

        let e2 = parse_line(
            "[2026-11-19 11:31:00] confirmed 'next track' -> OK: Next track (dry run)",
        )
        .unwrap();
        assert!(e2.dry_run);
        assert_eq!(e2.say, "Next track");
        assert_eq!(e2.kind, "confirmed");

        let e3 = parse_line(
            "[2026-11-19 11:32:00] heard 'Volume Lover.' in 80 ms -> OK: Volume down 10% (fixed: 'volume lower') (dry run)",
        )
        .unwrap();
        assert_eq!(e3.say, "Volume down 10%");
        assert!(e3.dry_run);
    }

    #[test]
    fn test_parse_line_malformed_never_panics() {
        let bad = [
            "",
            "[",
            "[2026-11-19 11:30:00",
            "[2026-11-19 11:30:00]",
            "[2026-11-19 11:30:0Ж] heard 'x' -> OK: y",
            "[ЖЖЖЖЖЖЖЖЖЖЖ] heard 'x' -> OK: y",
            "[2026-11-19 11:30:00] heard 'x' -> MAYBE: y",
            "[2026-11-19 11:30:00] heard 'x -> OK: y",
            "[2026-11-19 11:30:00] heard ' -> OK: y",
            "[2026-11-19 11:30:00] heard 'x\\' -> OK: y",
            "[2026-11-19 11:30:00] heard 'x' in ms [] -> OK: y",
            "[2026-11-19 11:30:00] whispered 'x' -> OK: y",
        ];
        for line in bad {
            let _ = parse_line(line);
        }
        assert!(parse_line("[2026-11-19 11:30:00] heard 'x' -> MAYBE: y").is_none());
        let e = parse_line("[2026-11-19 11:30:00] heard 'гучніше' [uk] -> OK: Гучність 60%").unwrap();
        assert_eq!(e.heard, "гучніше");
    }

    #[test]
    fn test_read_from_survives_corrupt_log() {
        let dir = std::env::temp_dir().join(format!("nfua-voice-hist-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("voice.log");
        let mut bytes = b"[2026-11-19 11:30:00] heard 'open paint' -> OK: Opening Paint\n".to_vec();
        bytes.extend_from_slice(b"\xff\xfe garbage \x00 line\n[2026-11-19 11:3");
        bytes.extend_from_slice(b"\n[2026-11-19 11:31:00] heard 'mute' -> NO: Nothing to mute\n");
        fs::write(&path, &bytes).unwrap();
        let got = read_from(&path, 10);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].heard, "mute");
        assert_eq!(read_from(&path, 1).len(), 1);
        assert!(read_from(&dir.join("missing.log"), 10).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
