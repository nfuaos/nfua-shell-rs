//! Secret, token, e-mail, and agent-session UUID scrubbing (1:1 parity with `nfua-msinfo/info.py`).

use std::collections::{BTreeMap, BTreeSet};

pub const NOT_AVAILABLE: &str = "Not Available";
pub const NEEDS_ROOT: &str = "Hidden by the kernel (needs root)";
pub const HIDDEN: &str = "(hidden: looks like a secret)";
pub const HIDDEN_PART: &str = "(hidden)";
pub const EMBED_MIN: usize = 6;

const AGENT_PREFIXES: &[&str] = &["CLAUDE", "ANTIGRAVITY_", "AGY_"];

const DEVICE_PATHS: &[&str] = &[
    "/dev/",
    "/media/",
    "/run/media/",
    "/mnt/",
    "/sys/",
    "/proc/",
    "/boot/",
    "/srv/",
];

const SYSTEMD_UNIT_TLDS: &[&str] = &[
    "service",
    "socket",
    "timer",
    "target",
    "mount",
    "automount",
    "device",
    "path",
    "scope",
    "slice",
    "swap",
];

/// True when the environment variable name belongs to an automation/agent session.
/// Matches `nfua_common.automation.is_marker(name) || is_marker(name.upper())`.
pub fn session_var(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let up = name.to_ascii_uppercase();
    AGENT_PREFIXES
        .iter()
        .any(|p| name.starts_with(p) || up.starts_with(p))
}

fn contains_word_bound_underscore(hay: &str, needle: &str) -> bool {
    let hb = hay.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = hay[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || hb[abs - 1] == b'_';
        let end = abs + nb.len();
        let right_ok = end == hb.len() || hb[end] == b'_';
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_secret_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let up = name.to_ascii_uppercase();
    const SUBS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSW",
        "PASSWD",
        "COOKIE",
        "CREDENTIAL",
        "AUTH",
        "PRIVATE",
        "SESSION_ID",
        "SESSIONID",
        "API_KEY",
        "APIKEY",
        "SIGNATURE",
        "BEARER",
        "EMAIL",
    ];
    if SUBS.iter().any(|s| up.contains(s)) {
        return true;
    }
    if up == "BAGGAGE" || up == "TRACEPARENT" || up == "TRACESTATE" {
        return true;
    }
    if contains_word_bound_underscore(&up, "KEY") || contains_word_bound_underscore(&up, "UUID") {
        return true;
    }
    for prefix in ["TRACE", "SPAN", "REQUEST", "INVOCATION"] {
        let with_us = format!("{prefix}_ID");
        let without_us = format!("{prefix}ID");
        if contains_word_bound_underscore(&up, &with_us)
            || contains_word_bound_underscore(&up, &without_us)
        {
            return true;
        }
    }
    false
}

fn has_secret_hint(value: &str) -> bool {
    if value.contains("homeassistant/token") {
        return true;
    }
    let low = value.to_ascii_lowercase();
    const HINTS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "bearer",
        "public_key",
        "session_id",
        "sessionid",
        "trace_id",
        "traceid",
        "org_id",
        "orgid",
    ];
    let bytes = low.as_bytes();
    for hint in HINTS {
        let mut start = 0;
        while let Some(pos) = low[start..].find(hint) {
            let after = start + pos + hint.len();
            if after < bytes.len() && (bytes[after] == b'=' || bytes[after] == b':') {
                return true;
            }
            start = start + pos + 1;
        }
    }
    false
}

fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Detect e-mail addresses while ignoring systemd template units like `getty@tty1.service`.
pub fn contains_email(text: &str) -> bool {
    let bytes = text.as_bytes();
    let n = bytes.len();
    for i in 0..n {
        if bytes[i] != b'@' {
            continue;
        }
        // Need at least one local char before '@'
        if i == 0 || !is_email_local(bytes[i - 1]) {
            continue;
        }
        // Parse domain labels: (?:[A-Za-z0-9-]+\.)+ then TLD [A-Za-z]{2,}\b
        let mut j = i + 1;
        let mut labels: Vec<(usize, usize)> = Vec::new();
        loop {
            let start = j;
            while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                j += 1;
            }
            if j == start {
                break;
            }
            labels.push((start, j));
            if j < n && bytes[j] == b'.' {
                j += 1;
            } else {
                break;
            }
        }
        if labels.len() < 2 {
            continue;
        }
        let (tld_s, tld_e) = *labels.last().unwrap();
        let tld_len = tld_e - tld_s;
        if tld_len < 2 || !bytes[tld_s..tld_e].iter().all(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        if tld_e < n && is_word_byte(bytes[tld_e]) {
            continue;
        }
        let tld_low = text[tld_s..tld_e].to_ascii_lowercase();
        if SYSTEMD_UNIT_TLDS.contains(&tld_low.as_str()) {
            continue;
        }
        return true;
    }
    false
}

fn is_long_secret_value(value: &str) -> bool {
    if value.len() < 32 || value.contains('/') {
        return false;
    }
    value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'=' | b'.' | b'-')
    })
}

/// True when an environment variable name or value looks like a secret.
pub fn is_secret(name: &str, value: &str) -> bool {
    if is_secret_name(name) {
        return true;
    }
    if has_secret_hint(value) || contains_email(value) {
        return true;
    }
    is_long_secret_value(value)
}

/// Check if `slice` starts with a 36-byte canonical UUID (`8-4-4-4-12` hex).
fn is_uuid_at(bytes: &[u8], pos: usize) -> bool {
    if pos + 36 > bytes.len() {
        return false;
    }
    let s = &bytes[pos..pos + 36];
    if s[8] != b'-' || s[13] != b'-' || s[18] != b'-' || s[23] != b'-' {
        return false;
    }
    for (idx, &b) in s.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            continue;
        }
        if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Find all canonical 36-char UUID substrings inside `text`.
pub fn find_uuids(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 36 <= bytes.len() {
        if is_uuid_at(bytes, i) {
            out.push(text[i..i + 36].to_string());
            i += 36;
        } else {
            i += 1;
        }
    }
    out
}

/// Replace non-hex-bounded UUIDs inside a single path token with `(hidden)`.
fn scrub_uuids_in_path_token(tok: &str) -> String {
    let bytes = tok.as_bytes();
    let mut out = String::with_capacity(tok.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 36 <= bytes.len() && is_uuid_at(bytes, i) {
            let left_hex = i > 0 && bytes[i - 1].is_ascii_hexdigit();
            let right_hex = i + 36 < bytes.len() && bytes[i + 36].is_ascii_hexdigit();
            if !left_hex && !right_hex {
                out.push_str(HIDDEN_PART);
                i += 36;
                continue;
            }
        }
        let ch = tok[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_path_stop(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\'' | '"' | '<' | '>' | '|' | ',' | ';')
}

/// Cut per-session UUIDs out of paths in `text` (keeping device and mount paths intact).
pub fn scrub_paths(text: &str) -> String {
    if !text.contains('/') || find_uuids(text).is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut idx = 0;
    while idx < text.len() {
        let rest = &text[idx..];
        if rest.starts_with('/') {
            let end_rel = rest.find(is_path_stop).unwrap_or(rest.len());
            let token = &rest[..end_rel];
            if DEVICE_PATHS.iter().any(|p| token.starts_with(p)) {
                out.push_str(token);
            } else {
                out.push_str(&scrub_uuids_in_path_token(token));
            }
            idx += end_rel;
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    out
}

/// Hide secret-looking environment variables and cut embedded secret values out of neighbors.
pub fn hide_secrets(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut hidden = BTreeSet::new();
    let mut part_set = BTreeSet::new();
    for (k, v) in env {
        if is_secret(k, v) {
            hidden.insert(k.clone());
            if v.len() >= EMBED_MIN {
                part_set.insert(v.clone());
            }
        }
    }
    let mut parts: Vec<String> = part_set.into_iter().collect();
    parts.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut out = BTreeMap::new();
    for (k, v) in env {
        if hidden.contains(k) {
            out.insert(k.clone(), HIDDEN.to_string());
        } else {
            let mut val = v.clone();
            for part in &parts {
                if val.contains(part.as_str()) {
                    val = val.replace(part.as_str(), HIDDEN_PART);
                }
            }
            out.insert(k.clone(), val);
        }
    }
    out
}

/// All strings cut out of EVERY page and export: hidden secret values (>= 6 chars) and
/// every UUID inside agent-session variables, sorted longest first.
pub fn hidden_parts(env: &BTreeMap<String, String>) -> Vec<String> {
    let mut set = BTreeSet::new();
    for (k, v) in env {
        if is_secret(k, v) && v.len() >= EMBED_MIN {
            set.insert(v.clone());
        }
        if session_var(k) {
            for u in find_uuids(v) {
                set.insert(u);
            }
        }
    }
    let mut parts: Vec<String> = set.into_iter().collect();
    parts.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    parts
}

/// Scrub hidden values and non-device path UUIDs out of any cell text.
pub fn scrub(text: &str, parts: &[String]) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut s = text.to_string();
    for part in parts {
        if !part.is_empty() && s.contains(part.as_str()) {
            s = s.replace(part.as_str(), HIDDEN_PART);
        }
    }
    scrub_paths(&s)
}
