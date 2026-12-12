//! Privacy sanitization for hardware summaries, exported JSON, and Flex Cards.
//!
//! Strictly strips usernames, hostnames, home paths, IPv4/IPv6 addresses, PCI slots,
//! filesystem mount paths, UUIDs, and device serial numbers.

use crate::scoring;
use crate::settings::{INDEX_VERSION, SEASON};
use serde_json::{json, Map, Value};
use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const GENERIC_TOKENS: &[&str] = &[
    "user", "users", "root", "localhost", "nfua", "nfua-os", "linux", "desktop", "ram", "amd",
    "cpu", "gpu", "ssd", "hdd", "pro", "max", "nvme", "intel",
];

fn is_generic(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    GENERIC_TOKENS.iter().any(|&g| g == low)
}

fn identity_tokens(extra: &[&str]) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    // SAFETY: POSIX `getpwuid(getuid())` for current user.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            if !(*pw).pw_dir.is_null() {
                let d = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
                if !d.is_empty() && d != "/" {
                    tokens.push(d);
                }
            }
            if !(*pw).pw_name.is_null() {
                let n = CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
                if n.len() >= 3 && !is_generic(&n) {
                    tokens.push(n);
                }
            }
        }
    }
    for env_k in ["USER", "USERNAME", "LOGNAME", "HOME", "HOSTNAME", "HOST"] {
        if let Ok(val) = env::var(env_k) {
            let trimmed = val.trim();
            if trimmed.len() >= 3 && trimmed != "/" && !is_generic(trimmed) {
                tokens.push(trimmed.to_string());
                if matches!(env_k, "HOSTNAME" | "HOST") {
                    if let Some(short) = trimmed.split('.').next().map(str::trim) {
                        if short.len() >= 3 && !is_generic(short) {
                            tokens.push(short.to_string());
                        }
                    }
                }
            }
        }
    }
    let etc_host_path = crate::sysinfo::sysroot_path("/etc/hostname");
    if let Ok(raw_host) = fs::read_to_string(etc_host_path) {
        let full = raw_host.trim();
        if full.len() >= 3 && !is_generic(full) {
            tokens.push(full.to_string());
            if let Some(short) = full.split('.').next().map(str::trim) {
                if short.len() >= 3 && !is_generic(short) {
                    tokens.push(short.to_string());
                }
            }
        }
    }
    let mut hbuf = [0u8; 256];
    // SAFETY: `gethostname` writes NUL-terminated hostname into `hbuf`.
    if unsafe { libc::gethostname(hbuf.as_mut_ptr().cast(), hbuf.len()) } == 0 {
        if let Ok(cs) = CStr::from_bytes_until_nul(&hbuf) {
            let host = cs.to_string_lossy();
            let full = host.trim();
            if full.len() >= 3 && !is_generic(full) {
                tokens.push(full.to_string());
            }
            let short = full.split('.').next().unwrap_or("").trim();
            if short.len() >= 3 && !is_generic(short) {
                tokens.push(short.to_string());
            }
        }
    }
    for &item in extra {
        let s = item.trim();
        if s.len() >= 3 && !is_generic(s) {
            tokens.push(s.to_string());
        }
    }
    tokens.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    tokens.dedup();
    tokens
}

fn is_word_ch(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_path_token_ci(input: &str, tok: &str) -> String {
    let low_in = input.to_ascii_lowercase();
    let low_tok = tok.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < input.len() {
        if low_in[i..].starts_with(&low_tok) {
            let mut end = i + tok.len();
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'`' | b',' | b';' | b')'
                )
            {
                end += 1;
            }
            i = end;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn strip_word_token_ci(input: &str, tok: &str) -> String {
    let low_in = input.to_ascii_lowercase();
    let low_tok = tok.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if low_in[i..].starts_with(&low_tok) {
            let before_ok = i == 0 || !is_word_ch(bytes[i - 1]);
            let after_idx = i + tok.len();
            let after_ok = after_idx >= bytes.len() || !is_word_ch(bytes[after_idx]);
            if before_ok && after_ok {
                i = after_idx;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_mounts(input: &str) -> String {
    const ROOTS: &[&str] = &[
        "/run/media/",
        "/home/",
        "/Users/",
        "/mnt/",
        "/media/",
        "/tmp/",
        "/var/",
        "/opt/",
        "/srv/",
        "/Volumes/",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let matched = ROOTS.iter().find(|&&r| input[i..].starts_with(r));
        if let Some(&r) = matched {
            let mut end = i + r.len();
            while end < bytes.len() {
                if bytes[end] == b'\\' && end + 1 < bytes.len() {
                    end += 2;
                    continue;
                }
                if matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'`' | b',' | b';' | b')'
                ) {
                    break;
                }
                end += 1;
            }
            i = end;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn strip_pci_slots(input: &str) -> String {
    // Pattern: \b[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-9]\b (len 12)
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < b.len() {
        if i + 12 <= b.len()
            && (i == 0 || !is_word_ch(b[i - 1]))
            && (i + 12 == b.len() || !is_word_ch(b[i + 12]))
            && b[i..i + 4].iter().all(|&c| is_hex(c))
            && b[i + 4] == b':'
            && is_hex(b[i + 5])
            && is_hex(b[i + 6])
            && b[i + 7] == b':'
            && is_hex(b[i + 8])
            && is_hex(b[i + 9])
            && b[i + 10] == b'.'
            && b[i + 11].is_ascii_digit()
        {
            i += 12;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_ipv4_at(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    for oct in 0..4 {
        let mut digits = 0usize;
        while i < b.len() && b[i].is_ascii_digit() && digits < 3 {
            i += 1;
            digits += 1;
        }
        if digits == 0 {
            return None;
        }
        if oct < 3 {
            if i >= b.len() || b[i] != b'.' {
                return None;
            }
            i += 1;
        }
    }
    if i < b.len() && b[i].is_ascii_digit() {
        return None;
    }
    Some(i)
}

fn strip_ipv4_mapped(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < b.len() {
        let prev_ok = i == 0 || (!b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b':');
        if prev_ok && i + 2 <= b.len() && &b[i..i + 2] == b"::" {
            let mut p = i + 2;
            if p + 5 <= b.len()
                && b[p..p + 4].iter().all(|&c| c == b'f' || c == b'F')
                && b[p + 4] == b':'
            {
                p += 5;
            }
            if let Some(end) = match_ipv4_at(b, p) {
                if end == b.len() || !is_word_ch(b[end]) {
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_ipv6(input: &str) -> String {
    // Strip IPv6 literals containing at least two colons or `::` with hex groups.
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < b.len() {
        let prev_ok = i == 0 || (!b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b':');
        if prev_ok && (is_hex(b[i]) || b[i] == b':') {
            let mut end = i;
            let mut colons = 0usize;
            let mut has_double_colon = false;
            while end < b.len() && (is_hex(b[end]) || b[end] == b':') {
                if b[end] == b':' {
                    colons += 1;
                    if end + 1 < b.len() && b[end + 1] == b':' {
                        has_double_colon = true;
                    }
                }
                end += 1;
            }
            let next_ok = end == b.len() || (!b[end].is_ascii_alphanumeric() && b[end] != b':');
            let seg = &input[i..end];
            let valid_groups = seg.split(':').all(|g| g.len() <= 4);
            if next_ok && colons >= 2 && (has_double_colon || colons >= 2) && valid_groups {
                // Ensure it actually matches one of the IPv6 forms (has `::` or at least 2 colons of hex groups)
                let non_empty_hex = seg.split(':').filter(|g| !g.is_empty()).count();
                if has_double_colon || non_empty_hex >= 3 {
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_ipv4(input: &str) -> String {
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < b.len() {
        if (i == 0 || !is_word_ch(b[i - 1])) && b[i].is_ascii_digit() {
            if let Some(end) = match_ipv4_at(b, i) {
                if end == b.len() || !is_word_ch(b[end]) {
                    i = end;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_uuids(input: &str) -> String {
    // 8-4-4-4-12 hex (len 36)
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < b.len() {
        if i + 36 <= b.len()
            && (i == 0 || !is_word_ch(b[i - 1]))
            && (i + 36 == b.len() || !is_word_ch(b[i + 36]))
            && b[i + 8] == b'-'
            && b[i + 13] == b'-'
            && b[i + 18] == b'-'
            && b[i + 23] == b'-'
            && b[i..i + 8].iter().all(|&c| is_hex(c))
            && b[i + 9..i + 13].iter().all(|&c| is_hex(c))
            && b[i + 14..i + 18].iter().all(|&c| is_hex(c))
            && b[i + 19..i + 23].iter().all(|&c| is_hex(c))
            && b[i + 24..i + 36].iter().all(|&c| is_hex(c))
        {
            i += 36;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_serials(input: &str) -> String {
    // \b(?:S/N|SN|Serial(?:\s*No\.?)?)\s*[:=#]?\s*[A-Za-z0-9_-]{5,}\b (case-insensitive)
    let low = input.to_ascii_lowercase();
    let b = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < b.len() {
        let before_ok = i == 0 || !is_word_ch(b[i - 1]);
        if before_ok {
            let pref_len = if low[i..].starts_with("serial") {
                let mut p = i + 6;
                let mut q = p;
                while q < b.len() && b[q].is_ascii_whitespace() {
                    q += 1;
                }
                if low[q..].starts_with("no") {
                    q += 2;
                    if q < b.len() && b[q] == b'.' {
                        q += 1;
                    }
                    p = q;
                }
                Some(p - i)
            } else if low[i..].starts_with("s/n") {
                Some(3)
            } else if low[i..].starts_with("sn") {
                Some(2)
            } else {
                None
            };
            if let Some(pl) = pref_len {
                let mut p = i + pl;
                while p < b.len() && b[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p < b.len() && matches!(b[p], b':' | b'=' | b'#') {
                    p += 1;
                }
                while p < b.len() && b[p].is_ascii_whitespace() {
                    p += 1;
                }
                let val_start = p;
                while p < b.len() && (b[p].is_ascii_alphanumeric() || b[p] == b'_' || b[p] == b'-')
                {
                    p += 1;
                }
                let after_ok = p == b.len() || !is_word_ch(b[p]);
                if p - val_start >= 5 && after_ok {
                    i = p;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn collapse_empty_parens_and_spaces(input: &str) -> String {
    // Strip `(\s*)`
    let mut s = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '(' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == ')' {
                i = j + 1;
                continue;
            }
        }
        s.push(chars[i]);
        i += 1;
    }
    // Collapse multiple spaces
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim_matches(|c: char| matches!(c, ' ' | '·' | ',' | '-' | ':' | '/'))
        .to_string()
}

/// Strip personal paths, usernames, hostnames, IPs, mounts, PCI slots, UUIDs, and serial numbers.
pub fn sanitize_text(text: &str, extra_redact: &[&str]) -> String {
    let mut out = text.to_string();
    for tok in identity_tokens(extra_redact) {
        if tok.contains('/') {
            out = strip_path_token_ci(&out, &tok);
        } else {
            out = strip_word_token_ci(&out, &tok);
        }
    }
    out = strip_mounts(&out);
    out = strip_pci_slots(&out);
    out = strip_ipv4_mapped(&out);
    out = strip_ipv6(&out);
    out = strip_ipv4(&out);
    out = strip_uuids(&out);
    out = strip_serials(&out);
    collapse_empty_parens_and_spaces(&out)
}

pub fn sanitize_specs(specs: &Map<String, Value>, extra_redact: &[&str]) -> Map<String, Value> {
    let mut clean = Map::new();
    for k in ["cpu", "gpu", "ram", "storage", "display", "os"] {
        let val = specs.get(k).and_then(Value::as_str).unwrap_or("");
        let cleaned = sanitize_text(val, extra_redact);
        clean.insert(
            k.to_string(),
            Value::String(if cleaned.is_empty() {
                "Unknown".to_string()
            } else {
                cleaned
            }),
        );
    }
    if let Some(v) = specs.get("ram_gb") {
        if !v.is_null() {
            clean.insert("ram_gb".into(), v.clone());
        }
    }
    if let Some(v) = specs.get("is_vm") {
        clean.insert("is_vm".into(), json!(v.as_bool().unwrap_or(false)));
    }
    if let Some(v) = specs.get("virt").and_then(Value::as_str) {
        let c = sanitize_text(v, extra_redact);
        clean.insert(
            "virt".into(),
            Value::String(if c.is_empty() { "none".into() } else { c }),
        );
    }
    if let Some(v) = specs.get("form_factor").and_then(Value::as_str) {
        let c = sanitize_text(v, extra_redact);
        clean.insert(
            "form_factor".into(),
            Value::String(if c.is_empty() { "Desktop".into() } else { c }),
        );
    }
    clean
}

pub fn build_leaderboard_payload(result: &Value, extra_redact: &[&str]) -> Value {
    let total_elo = result
        .get("total_elo")
        .or_else(|| result.get("total_points"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tier_name = result
        .get("tier")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| scoring::tier_for(total_elo).to_string());
    let w_pct = result
        .get("world_percentile")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| scoring::world_percentile(total_elo));

    let cats_in = result.get("categories").and_then(Value::as_object);
    let mut cats_out = Map::new();
    for k in scoring::CATEGORY_ORDER {
        let row = cats_in.and_then(|c| c.get(k)).and_then(Value::as_object);
        let elo = row
            .and_then(|r| r.get("elo").or_else(|| r.get("points")))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tier = row
            .and_then(|r| r.get("tier"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| scoring::tier_for(elo).to_string());
        let summary = row
            .and_then(|r| r.get("summary"))
            .and_then(Value::as_str)
            .unwrap_or("");
        cats_out.insert(
            k.to_string(),
            json!({
                "elo": elo,
                "points": elo,
                "tier": tier,
                "summary": sanitize_text(summary, extra_redact),
            }),
        );
    }

    let weak = result.get("weakest").and_then(Value::as_object);
    let w_key = weak.and_then(|w| w.get("key")).cloned().unwrap_or(Value::Null);
    let w_balanced = weak
        .and_then(|w| w.get("balanced"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| w_key.is_null());
    let w_elo = weak
        .and_then(|w| w.get("elo").or_else(|| w.get("points")))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let w_label_raw = weak
        .and_then(|w| w.get("label"))
        .and_then(Value::as_str)
        .unwrap_or("Balanced System");
    let w_label = {
        let s = sanitize_text(w_label_raw, extra_redact);
        if s.is_empty() {
            "Balanced System".to_string()
        } else {
            s
        }
    };
    let w_tip = sanitize_text(
        weak.and_then(|w| w.get("tip"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        extra_redact,
    );

    let mut flex_tags: Vec<Value> = Vec::new();
    if let Some(arr) = result.get("flex_tags").and_then(Value::as_array) {
        for t in arr {
            if let Some(obj) = t.as_object() {
                if let Some(lbl) = obj.get("label").and_then(Value::as_str) {
                    if !lbl.is_empty() {
                        flex_tags.push(json!({
                            "id": sanitize_text(obj.get("id").and_then(Value::as_str).unwrap_or(""), extra_redact),
                            "label": sanitize_text(lbl, extra_redact),
                            "tone": obj.get("tone").and_then(Value::as_str).unwrap_or("flex"),
                        }));
                    }
                }
            }
        }
    }

    let idx_ver = {
        let s = sanitize_text(
            result
                .get("index_version")
                .and_then(Value::as_str)
                .unwrap_or(INDEX_VERSION),
            extra_redact,
        );
        if s.is_empty() {
            INDEX_VERSION.to_string()
        } else {
            s
        }
    };
    let season = {
        let s = sanitize_text(
            result
                .get("season")
                .and_then(Value::as_str)
                .unwrap_or(SEASON),
            extra_redact,
        );
        if s.is_empty() {
            SEASON.to_string()
        } else {
            s
        }
    };
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let ts = result
        .get("timestamp")
        .and_then(Value::as_i64)
        .unwrap_or(now_ts);

    let specs_in = result
        .get("specs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let specs_clean = sanitize_specs(&specs_in, extra_redact);

    let load_warn = result
        .get("load_warning")
        .and_then(Value::as_str)
        .map(|s| sanitize_text(s, extra_redact))
        .filter(|s| !s.is_empty());

    json!({
        "index_version": idx_ver,
        "season": season,
        "timestamp": ts,
        "overall": {
            "elo": total_elo,
            "points": total_elo,
            "tier": tier_name,
            "world_percentile": w_pct,
            "flex_tags": flex_tags,
        },
        "categories": Value::Object(cats_out),
        "limiting_factor": {
            "key": w_key,
            "balanced": w_balanced,
            "label": w_label,
            "elo": w_elo,
            "points": w_elo,
            "tip": w_tip,
        },
        "specs": Value::Object(specs_clean),
        "background_cpu_pct": result.get("background_cpu_pct").cloned().unwrap_or(Value::Null),
        "load_warning": load_warn,
        "build_hash": result.get("build_hash").and_then(Value::as_str).unwrap_or(""),
    })
}

pub fn save_export_json(
    result: &Value,
    out_path: &Path,
    extra_redact: &[&str],
) -> Result<PathBuf, String> {
    let payload = build_leaderboard_payload(result, extra_redact);
    let abs_out = if out_path.is_absolute() {
        out_path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|e| e.to_string())?
            .join(out_path)
    };
    if let Some(parent) = abs_out.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut text = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    text.push('\n');
    nfua_common_rs::config::atomic_write_text(&abs_out, &text).map_err(|e| e.to_string())?;
    Ok(abs_out)
}
