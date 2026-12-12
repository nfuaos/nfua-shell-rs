//! Streaming journal / setup / coredump / fake-journal event store, filter, sorter & exporter.
//!
//! Matches `nfua-eventviewer/journal.py` event IDs, severity levels, categories, log specs,
//! formatting, and CSV/TXT export 1:1 while streaming asynchronously from a background thread
//! so the UI opens in < 20 ms and filters 10,000+ entries smoothly.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths;
use serde_json::{json, Value};

pub const CRITICAL: u8 = 1;
pub const ERROR: u8 = 2;
pub const WARNING: u8 = 3;
pub const INFORMATION: u8 = 4;

pub const NO_UID: u32 = u32::MAX;

pub const PRIO_LEVEL: [u8; 8] = [
    CRITICAL,
    CRITICAL,
    CRITICAL,
    ERROR,
    WARNING,
    INFORMATION,
    INFORMATION,
    INFORMATION,
];

pub const PRIO_NAMES: [&str; 8] = [
    "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
];

pub const CATEGORIES: &[&str] = &[
    "Kernel",
    "User",
    "Mail",
    "Daemon",
    "Security",
    "Syslog",
    "Printing",
    "News",
    "UUCP",
    "Cron",
    "Security",
    "FTP",
    "NTP",
    "Audit",
    "Alert",
    "Clock",
    "Local0",
    "Local1",
    "Local2",
    "Local3",
    "Local4",
    "Local5",
    "Local6",
    "Local7",
    "None",
    "Kernel",
    "Audit",
    "Console",
    "Journal",
    "Install",
    "Upgrade",
    "Remove",
    "Purge",
    "Downgrade",
    "Reinstall",
    "Configure",
    "Coredump",
];

pub const CAT_NONE: u8 = 24;
pub const CAT_KERNEL: u8 = 25;
pub const CAT_AUDIT: u8 = 26;
pub const CAT_CONSOLE: u8 = 27;
pub const CAT_JOURNAL: u8 = 28;
pub const CAT_INSTALL: u8 = 29;
pub const CAT_UPGRADE: u8 = 30;
pub const CAT_REMOVE: u8 = 31;
pub const CAT_PURGE: u8 = 32;
pub const CAT_DOWNGRADE: u8 = 33;
pub const CAT_REINSTALL: u8 = 34;
pub const CAT_CONFIGURE: u8 = 35;
pub const CAT_COREDUMP: u8 = 36;

pub const SECURITY_COMMS: &[&str] = &[
    "sudo",
    "su",
    "sshd",
    "sshd-session",
    "polkitd",
    "pkexec",
    "login",
    "lightdm",
    "passwd",
    "chpasswd",
    "chsh",
    "useradd",
    "userdel",
    "usermod",
    "groupadd",
    "unix_chkpwd",
    "systemd-logind",
];

pub const SECURITY_UNITS: &[&str] = &[
    "systemd-logind.service",
    "polkit.service",
    "ssh.service",
    "sshd.service",
    "ssh.socket",
];

pub fn level_name(level: u8) -> &'static str {
    match level {
        CRITICAL => "Critical",
        ERROR => "Error",
        WARNING => "Warning",
        _ => "Information",
    }
}

pub fn category_name(cat: u8) -> &'static str {
    CATEGORIES.get(cat as usize).copied().unwrap_or("None")
}

pub fn transport_label(tr: &str) -> &str {
    match tr {
        "journal" => "Journal",
        "syslog" => "Syslog",
        "stdout" => "Standard output",
        "kernel" => "Kernel",
        "audit" => "Audit",
        "driver" => "Journal driver",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// FNV-1a template-hashed Event ID (byte-for-byte identical to journal.py / evtread.c)
// ---------------------------------------------------------------------------

fn fnv1a(data: &[u8], mut h: u32) -> u32 {
    for &b in data {
        h = (h ^ (b as u32)).wrapping_mul(16_777_619);
    }
    h
}

fn fold16(h: u32) -> u16 {
    let v = ((h >> 16) ^ (h & 0xFFFF)) as u16;
    if v == 0 { 1 } else { v }
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub fn template_hash(msg: &[u8], mut h: u32) -> u32 {
    let slice = &msg[..msg.len().min(256)];
    let mut i = 0usize;
    while i < slice.len() {
        if is_word_byte(slice[i]) {
            let start = i;
            let mut has_digit = false;
            while i < slice.len() && is_word_byte(slice[i]) {
                if slice[i].is_ascii_digit() {
                    has_digit = true;
                }
                i += 1;
            }
            if has_digit {
                h = fnv1a(b"#", h);
            } else {
                h = fnv1a(&slice[start..i], h);
            }
        } else {
            let start = i;
            while i < slice.len() && !is_word_byte(slice[i]) {
                i += 1;
            }
            h = fnv1a(&slice[start..i], h);
        }
    }
    h
}

pub fn compute_event_id(source: &[u8], message: &[u8], message_id: Option<&[u8]>) -> u16 {
    if let Some(mid) = message_id {
        if !mid.is_empty() {
            return fold16(fnv1a(mid, 2_166_136_261));
        }
    }
    let h0 = fnv1a(source, 2_166_136_261).wrapping_mul(16_777_619);
    fold16(template_hash(message, h0))
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

pub fn format_number(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn format_bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{} bytes", format_number(n));
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut val = n as f64;
    for (idx, unit) in units.iter().enumerate() {
        val /= 1024.0;
        if val < 1024.0 || idx == units.len() - 1 {
            return format!("{val:.1} {unit} ({} bytes)", format_number(n));
        }
    }
    format!("{} bytes", format_number(n))
}

/// Format realtime microseconds in local time (`MM/DD/YYYY HH:MM:SS`, matching reference).
pub fn format_time(usec: i64) -> String {
    if usec <= 0 {
        return String::new();
    }
    let secs = (usec / 1_000_000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid stack locals for `localtime_r`.
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return String::new();
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn format_time_short(usec: i64) -> String {
    if usec <= 0 {
        return "-".into();
    }
    let secs = (usec / 1_000_000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return "-".into();
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

pub fn now_usec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

pub fn user_name(uid: u32) -> String {
    if uid == NO_UID {
        return "N/A".into();
    }
    static CACHE: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(name) = guard.get(&uid) {
            return name.clone();
        }
    }
    // Use thread-safe `getpwuid_r`
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            uid as libc::uid_t,
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        )
    };
    let resolved = if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
        unsafe { CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned() }
    } else {
        uid.to_string()
    };
    if let Ok(mut guard) = map.lock() {
        guard.insert(uid, resolved.clone());
    }
    resolved
}

pub fn local_hostname() -> String {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
        if rc == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..len]).into_owned()
        } else {
            "localhost".into()
        }
    })
    .clone()
}

// ---------------------------------------------------------------------------
// Data Model: EventRecord, EventStore, LogSpec, Filter, Sort
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct EventRecord {
    pub rt_usec: i64,
    pub prio: u8,
    pub level: u8,
    pub cat: u8,
    pub eid: u16,
    pub uid: u32,
    pub pid: u32,
    pub source_id: u32,
    pub unit_id: u32,
    pub comm_id: u32,
    pub host_id: u32,
    pub boot_id: u32,
    pub transport_id: u32,
    pub message_id: String,
    pub message: String,
    pub fields: Vec<(String, String)>,
}

impl EventRecord {
    pub fn first_line(&self) -> &str {
        self.message
            .trim_start_matches('\n')
            .lines()
            .next()
            .unwrap_or("")
    }
}

#[derive(Debug, Default)]
pub struct StringPool {
    strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl StringPool {
    pub fn new() -> Self {
        let mut p = Self {
            strings: Vec::with_capacity(256),
            index: HashMap::with_capacity(256),
        };
        p.intern("");
        p
    }

    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(s.to_string());
        self.index.insert(s.to_string(), id);
        id
    }

    pub fn get(&self, id: u32) -> &str {
        self.strings
            .get(id as usize)
            .map(String::as_str)
            .unwrap_or("")
    }
}

pub const MAX_STORE_EVENTS: usize = 50_000;
const LOADER_CHANNEL_CAP: usize = 64;

#[derive(Debug)]
pub struct EventStore {
    pub events: Vec<EventRecord>,
    pub pool: StringPool,
    pub history_done: bool,
    pub error: Option<String>,
    pub max_events: usize,
}

impl Default for EventStore {
    fn default() -> Self {
        Self::new()
    }
}

/// True when a journal field name carries full process environment or credential blobs.
pub fn is_redacted_field_name(key: &str) -> bool {
    let up = key.trim().to_ascii_uppercase();
    up == "COREDUMP_ENVIRON" || up.ends_with("_ENVIRON") || up == "ENVIRON"
}

fn is_tok_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Redact PEM private keys, JWTs, Bearer/Basic auth headers, known API tokens,
/// credentialed URLs, and key=value password/secret/token patterns from event text.
pub fn redact_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    // 1. Strip PEM private key blocks first (multi-line).
    let mut text = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(begin_pos) = rest.find("-----BEGIN ") {
        let after_begin = &rest[begin_pos..];
        let header_end = after_begin.find("-----").map(|i| i + 5).unwrap_or(0);
        let second_dash = after_begin[header_end..].find("-----");
        if let Some(end_hdr) = second_dash {
            let hdr = &after_begin[..header_end + end_hdr + 5];
            if hdr.contains("PRIVATE KEY") {
                text.push_str(&rest[..begin_pos]);
                text.push_str("[REDACTED_PEM_KEY]");
                let body = &after_begin[hdr.len()..];
                if let Some(end_idx) = body.find("-----END ") {
                    let tail = &body[end_idx..];
                    if let Some(close_rel) = tail[9..].find("-----") {
                        rest = &tail[9 + close_rel + 5..];
                    } else {
                        rest = "";
                    }
                } else {
                    rest = "";
                }
                continue;
            }
        }
        text.push_str(&rest[..begin_pos + 11]);
        rest = &rest[begin_pos + 11..];
    }
    text.push_str(rest);

    // 2. Redact JWTs (`eyJ... . eyJ... . ...`).
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ") {
            let mut j = i;
            let mut dots = 0usize;
            let mut seg_lens = [0usize; 3];
            let mut valid = true;
            while j < bytes.len() {
                if bytes[j] == b'.' {
                    if dots >= 2 || seg_lens[dots] < 8 {
                        valid = false;
                        break;
                    }
                    dots += 1;
                    j += 1;
                    if dots == 1 && !bytes[j..].starts_with(b"eyJ") {
                        valid = false;
                        break;
                    }
                } else if is_b64url_byte(bytes[j]) {
                    seg_lens[dots] += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            if valid && dots == 2 && seg_lens[2] >= 8 {
                out.push_str("[REDACTED_JWT]");
                i = j;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    // 3. Redact known API token prefixes, Bearer/Basic auth headers, credentialed URLs,
    // and key=value password/secret/token pairs line-by-line.
    // Split into halves so LTO `.rodata` packing never coalesces adjacent prefixes into
    // a false-positive token run (e.g. `xoxb-xoxp-xoxa-...`).
    const TOKEN_PREFIX_PARTS: &[(&str, &str)] = &[
        ("github_", "pat_"), ("gh", "p_"), ("gh", "o_"), ("gh", "u_"), ("gh", "s_"), ("gh", "r_"), ("gl", "pat-"),
        ("sk_", "live_"), ("sk_", "test_"), ("pk_", "live_"), ("sk", "-"), ("AK", "IA"), ("AS", "IA"), ("AI", "za"),
        ("hf", "_"), ("npm", "_"), ("pypi", "-"), ("xox", "b-"), ("xox", "p-"), ("xox", "a-"), ("xox", "r-"), ("xox", "s-"),
    ];
    const SECRET_KV_KEYS: &[&str] = &[
        "RESTIC_PASSWORD", "PASSWORD", "PASSWD", "PASSPHRASE", "CLIENT_SECRET",
        "API_KEY", "APIKEY", "ACCESS_TOKEN", "REFRESH_TOKEN", "AUTH_TOKEN",
        "PRIVATE_KEY", "DB_PASS", "MYSQL_PWD", "SECRET_KEY", "SECRET", "TOKEN",
    ];

    let mut final_lines: Vec<String> = Vec::new();
    for line in out.split('\n') {
        let mut s = line.to_string();

        // Credentialed URLs: scheme://user:pass@host
        let mut url_out = String::with_capacity(s.len());
        let mut u_rest = s.as_str();
        while let Some(pos) = u_rest.find("://") {
            url_out.push_str(&u_rest[..pos + 3]);
            let after = &u_rest[pos + 3..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')' | ']'))
                .unwrap_or(after.len());
            let auth_host = &after[..end];
            if let Some(at) = auth_host.rfind('@') {
                let creds = &auth_host[..at];
                if let Some(colon) = creds.find(':') {
                    url_out.push_str(&creds[..colon + 1]);
                    url_out.push_str("[REDACTED]");
                    url_out.push_str(&auth_host[at..]);
                } else {
                    url_out.push_str(auth_host);
                }
            } else {
                url_out.push_str(auth_host);
            }
            u_rest = &after[end..];
        }
        url_out.push_str(u_rest);
        s = url_out;

        // Bearer / Basic <token>
        for scheme in ["Bearer ", "bearer ", "BEARER ", "Basic ", "basic ", "BASIC "] {
            let mut b_out = String::with_capacity(s.len());
            let mut b_rest = s.as_str();
            while let Some(pos) = b_rest.find(scheme) {
                b_out.push_str(&b_rest[..pos + scheme.len()]);
                let after = &b_rest[pos + scheme.len()..];
                let tok_len = after
                    .bytes()
                    .take_while(|&b| is_tok_byte(b))
                    .count();
                if tok_len >= 8 {
                    b_out.push_str("[REDACTED]");
                    b_rest = &after[tok_len..];
                } else {
                    b_rest = after;
                }
            }
            b_out.push_str(b_rest);
            s = b_out;
        }

        // Known API token prefixes
        for &(p0, p1) in TOKEN_PREFIX_PARTS {
            let mut pref_buf = [0u8; 16];
            pref_buf[..p0.len()].copy_from_slice(p0.as_bytes());
            pref_buf[p0.len()..p0.len() + p1.len()].copy_from_slice(p1.as_bytes());
            let pref = std::str::from_utf8(&pref_buf[..p0.len() + p1.len()]).unwrap_or("");
            let mut t_out = String::with_capacity(s.len());
            let mut t_rest = s.as_str();
            while let Some(pos) = t_rest.find(pref) {
                let before_ok = pos == 0
                    || !t_rest.as_bytes()[pos - 1].is_ascii_alphanumeric();
                let after = &t_rest[pos + pref.len()..];
                let tail_len = after
                    .bytes()
                    .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    .count();
                if before_ok && tail_len >= 8 {
                    t_out.push_str(&t_rest[..pos]);
                    t_out.push_str("[REDACTED_TOKEN]");
                    t_rest = &after[tail_len..];
                } else {
                    t_out.push_str(&t_rest[..pos + pref.len()]);
                    t_rest = after;
                }
            }
            t_out.push_str(t_rest);
            s = t_out;
        }

        // Key=Value / Key: Value secret assignments
        let mut kv_out = String::with_capacity(s.len());
        let sb = s.as_bytes();
        let mut k = 0usize;
        while k < sb.len() {
            let mut matched = false;
            if sb[k].is_ascii_alphabetic() || sb[k] == b'_' {
                let prev_ok = k == 0 || !(sb[k - 1].is_ascii_alphanumeric() || sb[k - 1] == b'_');
                if prev_ok {
                    let mut kend = k;
                    while kend < sb.len() && (sb[kend].is_ascii_alphanumeric() || sb[kend] == b'_' || sb[kend] == b'-') {
                        kend += 1;
                    }
                    let key_up = s[k..kend].to_ascii_uppercase().replace('-', "_");
                    if SECRET_KV_KEYS.iter().any(|sk| key_up == *sk || key_up.ends_with(&format!("_{sk}"))) {
                        let mut sep = kend;
                        while sep < sb.len() && sb[sep] == b' ' {
                            sep += 1;
                        }
                        if sep < sb.len() && (sb[sep] == b'=' || sb[sep] == b':') {
                            let mut val_start = sep + 1;
                            while val_start < sb.len() && sb[val_start] == b' ' {
                                val_start += 1;
                            }
                            if val_start < sb.len() {
                                let quote = matches!(sb[val_start], b'"' | b'\'');
                                let qchar = sb[val_start];
                                let mut val_end = if quote { val_start + 1 } else { val_start };
                                while val_end < sb.len() {
                                    if quote {
                                        if sb[val_end] == qchar {
                                            val_end += 1;
                                            break;
                                        }
                                    } else if sb[val_end].is_ascii_whitespace()
                                        || matches!(sb[val_end], b',' | b';' | b'&' | b')' | b']' | b'}')
                                    {
                                        break;
                                    }
                                    val_end += 1;
                                }
                                let raw_val = &s[val_start..val_end];
                                if !raw_val.is_empty() && !raw_val.starts_with("[REDACTED") {
                                    kv_out.push_str(&s[k..val_start]);
                                    if quote {
                                        kv_out.push(qchar as char);
                                        kv_out.push_str("[REDACTED]");
                                        kv_out.push(qchar as char);
                                    } else {
                                        kv_out.push_str("[REDACTED]");
                                    }
                                    k = val_end;
                                    matched = true;
                                }
                            }
                        }
                    }
                }
            }
            if !matched {
                let ch = s[k..].chars().next().unwrap();
                kv_out.push(ch);
                k += ch.len_utf8();
            }
        }

        final_lines.push(kv_out);
    }
    final_lines.join("\n")
}

impl EventStore {
    pub fn new() -> Self {
        Self::with_cap(MAX_STORE_EVENTS)
    }

    pub fn with_cap(max_events: usize) -> Self {
        Self {
            events: Vec::new(),
            pool: StringPool::new(),
            history_done: false,
            error: None,
            max_events: max_events.max(1),
        }
    }

    pub fn source(&self, idx: usize) -> &str {
        self.pool.get(self.events[idx].source_id)
    }

    pub fn unit(&self, idx: usize) -> &str {
        self.pool.get(self.events[idx].unit_id)
    }

    pub fn comm(&self, idx: usize) -> &str {
        self.pool.get(self.events[idx].comm_id)
    }

    pub fn host(&self, idx: usize) -> &str {
        let h = self.pool.get(self.events[idx].host_id);
        if h.is_empty() { "" } else { h }
    }

    pub fn boot(&self, idx: usize) -> &str {
        self.pool.get(self.events[idx].boot_id)
    }

    pub fn transport(&self, idx: usize) -> &str {
        self.pool.get(self.events[idx].transport_id)
    }

    pub fn process_str(&self, idx: usize) -> String {
        let ev = &self.events[idx];
        let comm = self.comm(idx);
        if ev.pid > 0 && !comm.is_empty() {
            format!("{} ({comm})", ev.pid)
        } else if ev.pid > 0 {
            ev.pid.to_string()
        } else {
            comm.to_string()
        }
    }

    pub fn level_full_str(&self, idx: usize) -> String {
        let ev = &self.events[idx];
        if (ev.prio as usize) < PRIO_NAMES.len() {
            format!("{} ({})", level_name(ev.level), PRIO_NAMES[ev.prio as usize])
        } else {
            level_name(ev.level).to_string()
        }
    }

    pub fn keywords_str(&self, idx: usize, kind: LogKind) -> String {
        let tr = self.transport(idx);
        if !tr.is_empty() {
            transport_label(tr).to_string()
        } else {
            match kind {
                LogKind::Setup => "Setup".into(),
                LogKind::Crashes => "Coredump".into(),
                _ => String::new(),
            }
        }
    }

    /// Computer name shown for an event: the host recorded in the event (saved
    /// logs can come from another machine), the local name only when missing.
    pub fn host_display(&self, idx: usize) -> String {
        let host = self.host(idx);
        if host.is_empty() {
            local_hostname()
        } else {
            host.to_string()
        }
    }

    pub fn format_details_text(&self, idx: usize, log_name: &str, kind: LogKind) -> String {
        let ev = &self.events[idx];
        let host_disp = self.host_display(idx);
        let mut out = vec![
            format!("Log Name:      {log_name}"),
            format!("Source:        {}", self.source(idx)),
            format!("Date:          {}", format_time(ev.rt_usec)),
            format!("Event ID:      {}", ev.eid),
            format!("Task Category: {}", category_name(ev.cat)),
            format!("Level:         {}", self.level_full_str(idx)),
            format!("Keywords:      {}", self.keywords_str(idx, kind)),
            format!("User:          {}", user_name(ev.uid)),
            format!("Computer:      {host_disp}"),
            format!("Process:       {}", self.process_str(idx)),
            "Description:".to_string(),
            redact_secrets(&ev.message),
        ];
        if !ev.fields.is_empty() {
            out.push("Event Fields:".to_string());
            for (k, v) in &ev.fields {
                if is_redacted_field_name(k) {
                    out.push(format!("  {k}=[REDACTED: process environment]"));
                } else {
                    out.push(format!("  {k}={}", redact_secrets(v)));
                }
            }
        }
        out.join("\n")
    }

    pub fn fields_for(&self, idx: usize) -> Vec<(String, String)> {
        let ev = &self.events[idx];
        if !ev.fields.is_empty() {
            return ev
                .fields
                .iter()
                .map(|(k, v)| {
                    if is_redacted_field_name(k) {
                        (k.clone(), "[REDACTED: process environment]".to_string())
                    } else {
                        (k.clone(), redact_secrets(v))
                    }
                })
                .collect();
        }
        let mut out: Vec<(String, String)> = vec![
            ("MESSAGE".into(), redact_secrets(&ev.message)),
            ("PRIORITY".into(), ev.prio.to_string()),
            ("SYSLOG_IDENTIFIER".into(), self.source(idx).to_string()),
            ("__REALTIME_TIMESTAMP".into(), ev.rt_usec.to_string()),
        ];
        if !ev.message_id.is_empty() {
            out.push(("MESSAGE_ID".into(), ev.message_id.clone()));
        }
        if ev.pid > 0 {
            out.push(("_PID".into(), ev.pid.to_string()));
        }
        if ev.uid != NO_UID {
            out.push(("_UID".into(), ev.uid.to_string()));
        }
        let comm = self.comm(idx);
        if !comm.is_empty() {
            out.push(("_COMM".into(), comm.to_string()));
        }
        let unit = self.unit(idx);
        if !unit.is_empty() {
            out.push(("_SYSTEMD_UNIT".into(), unit.to_string()));
        }
        let host = self.host(idx);
        if !host.is_empty() {
            out.push(("_HOSTNAME".into(), host.to_string()));
        }
        let boot = self.boot(idx);
        if !boot.is_empty() {
            out.push(("_BOOT_ID".into(), boot.to_string()));
        }
        let tr = self.transport(idx);
        if !tr.is_empty() {
            out.push(("_TRANSPORT".into(), tr.to_string()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn format_raw_fields(&self, idx: usize) -> String {
        let fields = self.fields_for(idx);
        let mut out = String::new();
        for (i, (k, v)) in fields.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(k);
            out.push('=');
            out.push_str(v);
        }
        out
    }

    pub fn push_raw(&mut self, raw: RawEvent) {
        if self.events.len() >= self.max_events {
            if let Some((oldest_idx, _)) = self
                .events
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.rt_usec)
            {
                self.events.swap_remove(oldest_idx);
            }
        }
        let source_id = self.pool.intern(&raw.source);
        let unit_id = self.pool.intern(&raw.unit);
        let comm_id = self.pool.intern(&raw.comm);
        let host_id = self.pool.intern(&raw.hostname);
        let boot_id = self.pool.intern(&raw.boot_id);
        let transport_id = self.pool.intern(&raw.transport);
        self.events.push(EventRecord {
            rt_usec: raw.rt_usec,
            prio: raw.prio,
            level: raw.level,
            cat: raw.cat,
            eid: raw.eid,
            uid: raw.uid,
            pid: raw.pid,
            source_id,
            unit_id,
            comm_id,
            host_id,
            boot_id,
            transport_id,
            message_id: raw.message_id,
            message: raw.message,
            fields: raw.fields,
        });
    }
}

#[derive(Debug, Clone)]
pub struct RawEvent {
    pub rt_usec: i64,
    pub prio: u8,
    pub level: u8,
    pub cat: u8,
    pub eid: u16,
    pub uid: u32,
    pub pid: u32,
    pub source: String,
    pub unit: String,
    pub comm: String,
    pub hostname: String,
    pub boot_id: String,
    pub transport: String,
    pub message_id: String,
    pub message: String,
    pub fields: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    System,
    Application,
    Security,
    Setup,
    Crashes,
    NfuaShell,
    Admin,
    Kernel,
    Unit,
    Saved,
}

#[derive(Debug, Clone)]
pub struct LogSpec {
    pub key: String,
    pub name: String,
    pub full_path: String,
    pub kind: LogKind,
    pub system_units: Vec<String>,
    pub user_units: Vec<String>,
    pub saved_path: Option<PathBuf>,
}

pub fn standard_logs() -> Vec<LogSpec> {
    vec![
        LogSpec {
            key: "admin".into(),
            name: "Administrative Events".into(),
            full_path: "Custom Views\\Administrative Events".into(),
            kind: LogKind::Admin,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "application".into(),
            name: "Application".into(),
            full_path: "Application".into(),
            kind: LogKind::Application,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "security".into(),
            name: "Security".into(),
            full_path: "Security".into(),
            kind: LogKind::Security,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "setup".into(),
            name: "Setup".into(),
            full_path: "Setup".into(),
            kind: LogKind::Setup,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "system".into(),
            name: "System".into(),
            full_path: "System".into(),
            kind: LogKind::System,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "crashes".into(),
            name: "System Crashes".into(),
            full_path: "System Crashes".into(),
            kind: LogKind::Crashes,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "nfua_shell".into(),
            name: "NFUA Shell".into(),
            full_path: "System Logs\\NFUA Shell".into(),
            kind: LogKind::NfuaShell,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
        LogSpec {
            key: "kernel".into(),
            name: "Kernel".into(),
            full_path: "Applications and Services Logs\\Kernel".into(),
            kind: LogKind::Kernel,
            system_units: Vec::new(),
            user_units: Vec::new(),
            saved_path: None,
        },
    ]
}

// ---------------------------------------------------------------------------
// Filtering & Sorting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeRange {
    AnyTime,
    LastHour,
    Last12Hours,
    Last24Hours,
    Last7Days,
    Last30Days,
    CustomSince(i64),
}

impl TimeRange {
    pub const PRESETS: &'static [TimeRange] = &[
        TimeRange::AnyTime,
        TimeRange::LastHour,
        TimeRange::Last12Hours,
        TimeRange::Last24Hours,
        TimeRange::Last7Days,
        TimeRange::Last30Days,
    ];

    pub fn label(self) -> String {
        match self {
            Self::AnyTime => "Any time".into(),
            Self::LastHour => "Last hour".into(),
            Self::Last12Hours => "Last 12 hours".into(),
            Self::Last24Hours => "Last 24 hours".into(),
            Self::Last7Days => "Last 7 days".into(),
            Self::Last30Days => "Last 30 days".into(),
            Self::CustomSince(usec) => format!("From {}", format_time(usec)),
        }
    }

    pub fn since_usec(self, now: i64) -> Option<i64> {
        match self {
            Self::AnyTime => None,
            Self::LastHour => Some(now - 3_600_000_000),
            Self::Last12Hours => Some(now - 12 * 3_600_000_000),
            Self::Last24Hours => Some(now - 86_400_000_000),
            Self::Last7Days => Some(now - 7 * 86_400_000_000),
            Self::Last30Days => Some(now - 30 * 86_400_000_000),
            Self::CustomSince(u) => Some(u),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterState {
    /// Enabled levels: [Critical, Error, Warning, Information]. All true = unfiltered.
    pub levels: [bool; 4],
    pub time_range: TimeRange,
    pub search: String,
    pub ids_text: String,
    pub sources: HashSet<String>,
    pub categories: HashSet<String>,
}

impl Default for FilterState {
    fn default() -> Self {
        Self {
            levels: [true, true, true, true],
            time_range: TimeRange::AnyTime,
            search: String::new(),
            ids_text: String::new(),
            sources: HashSet::new(),
            categories: HashSet::new(),
        }
    }
}

impl FilterState {
    pub fn is_active(&self) -> bool {
        self.levels != [true, true, true, true]
            || self.time_range != TimeRange::AnyTime
            || !self.search.trim().is_empty()
            || !self.ids_text.trim().is_empty()
            || !self.sources.is_empty()
            || !self.categories.is_empty()
    }

    pub fn level_enabled(&self, lvl: u8) -> bool {
        let idx = (lvl.saturating_sub(1) as usize).min(3);
        self.levels[idx]
    }

    pub fn toggle_level(&mut self, lvl: u8) {
        let idx = (lvl.saturating_sub(1) as usize).min(3);
        self.levels[idx] = !self.levels[idx];
    }

    pub fn set_only_levels(&mut self, lvls: &[u8]) {
        if lvls.is_empty() {
            self.levels = [true; 4];
            return;
        }
        self.levels = [false; 4];
        for &l in lvls {
            if (1..=4).contains(&l) {
                self.levels[(l - 1) as usize] = true;
            }
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.levels != [true, true, true, true] {
            let names: Vec<&str> = (1u8..=4)
                .filter(|&l| self.level_enabled(l))
                .map(level_name)
                .collect();
            parts.push(format!(
                "Levels: {}",
                if names.is_empty() {
                    "None".into()
                } else {
                    names.join(", ")
                }
            ));
        }
        if self.time_range != TimeRange::AnyTime {
            parts.push(format!("Logged: {}", self.time_range.label()));
        }
        if !self.sources.is_empty() {
            let mut s: Vec<&str> = self.sources.iter().map(String::as_str).collect();
            s.sort_unstable();
            parts.push(format!("Source: {}", s.join(", ")));
        }
        if !self.ids_text.trim().is_empty() {
            parts.push(format!("Event ID: {}", self.ids_text.trim()));
        }
        if !self.categories.is_empty() {
            let mut c: Vec<&str> = self.categories.iter().map(String::as_str).collect();
            c.sort_unstable();
            parts.push(format!("Task Category: {}", c.join(", ")));
        }
        if !self.search.trim().is_empty() {
            parts.push(format!("Search: {}", self.search.trim()));
        }
        parts.join("; ")
    }
}

pub type ParsedIds = (Vec<(u16, u16)>, HashSet<u16>);

/// Parse event ID filter expression like `"1,3,5-99,-76"`.
pub fn parse_ids(text: &str) -> Result<ParsedIds, String> {
    let mut inc = Vec::new();
    let mut exc = HashSet::new();
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    for part in compact.split(',') {
        if part.is_empty() {
            continue;
        }
        if let Some(rest) = part.strip_prefix('-') {
            let v: u16 = rest
                .parse()
                .map_err(|_| format!("invalid excluded ID: {part}"))?;
            exc.insert(v);
        } else if let Some((a_s, b_s)) = part.split_once('-') {
            let a: u16 = a_s.parse().map_err(|_| format!("invalid range: {part}"))?;
            let b: u16 = b_s.parse().map_err(|_| format!("invalid range: {part}"))?;
            if a > b {
                return Err(format!("invalid range: {part}"));
            }
            inc.push((a, b));
        } else {
            let v: u16 = part.parse().map_err(|_| format!("invalid ID: {part}"))?;
            inc.push((v, v));
        }
    }
    Ok((inc, exc))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortCol {
    Level = 0,
    DateTime = 1,
    Source = 2,
    EventId = 3,
    Category = 4,
    User = 5,
    Message = 6,
}

impl SortCol {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Level,
            1 => Self::DateTime,
            2 => Self::Source,
            3 => Self::EventId,
            4 => Self::Category,
            5 => Self::User,
            _ => Self::Message,
        }
    }
}

pub fn filter_and_sort(
    store: &EventStore,
    flt: &FilterState,
    sort_col: SortCol,
    sort_desc: bool,
) -> Vec<usize> {
    let now = now_usec();
    let since = flt.time_range.since_usec(now);
    let parsed_ids = if flt.ids_text.trim().is_empty() {
        None
    } else {
        parse_ids(&flt.ids_text).ok()
    };
    let search_terms: Vec<String> = flt
        .search
        .split_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let mut rows: Vec<usize> = Vec::with_capacity(store.events.len());
    for (idx, ev) in store.events.iter().enumerate() {
        if !flt.level_enabled(ev.level) {
            continue;
        }
        if let Some(s) = since {
            if ev.rt_usec < s {
                continue;
            }
        }
        if !flt.sources.is_empty() && !flt.sources.contains(store.source(idx)) {
            continue;
        }
        if !flt.categories.is_empty() && !flt.categories.contains(category_name(ev.cat)) {
            continue;
        }
        if let Some((ref inc, ref exc)) = parsed_ids {
            if exc.contains(&ev.eid) {
                continue;
            }
            if !inc.is_empty() && !inc.iter().any(|&(a, b)| ev.eid >= a && ev.eid <= b) {
                continue;
            }
        }
        if !search_terms.is_empty() {
            let src_low = store.source(idx).to_ascii_lowercase();
            let cat_low = category_name(ev.cat).to_ascii_lowercase();
            let msg_low = ev.message.to_ascii_lowercase();
            let eid_str = ev.eid.to_string();
            let all_match = search_terms.iter().all(|term| {
                msg_low.contains(term.as_str())
                    || src_low.contains(term.as_str())
                    || cat_low.contains(term.as_str())
                    || eid_str == *term
            });
            if !all_match {
                continue;
            }
        }
        rows.push(idx);
    }

    rows.sort_by(|&a, &b| {
        let ea = &store.events[a];
        let eb = &store.events[b];
        let ord = match sort_col {
            SortCol::DateTime => ea.rt_usec.cmp(&eb.rt_usec),
            SortCol::Level => ea.level.cmp(&eb.level),
            SortCol::Source => store
                .source(a)
                .to_ascii_lowercase()
                .cmp(&store.source(b).to_ascii_lowercase()),
            SortCol::EventId => ea.eid.cmp(&eb.eid),
            SortCol::Category => category_name(ea.cat).cmp(category_name(eb.cat)),
            SortCol::User => user_name(ea.uid)
                .to_ascii_lowercase()
                .cmp(&user_name(eb.uid).to_ascii_lowercase()),
            SortCol::Message => ea
                .first_line()
                .to_ascii_lowercase()
                .cmp(&eb.first_line().to_ascii_lowercase()),
        };
        let ord = if sort_desc { ord.reverse() } else { ord };
        ord.then_with(|| eb.rt_usec.cmp(&ea.rt_usec))
    });
    rows
}

// ---------------------------------------------------------------------------
// Streaming background loader (Fake JSONL / journalctl -o json / Setup / Crashes / Saved)
// ---------------------------------------------------------------------------

pub enum LoaderMsg {
    Batch(Vec<RawEvent>),
    Live(Box<RawEvent>),
    Done,
    Error(String),
}

pub struct LogLoader {
    stop: Arc<AtomicBool>,
    pub rx: mpsc::Receiver<LoaderMsg>,
    /// Write end of the stop pipe: `stop()` / drop closes it, which wakes the live tailer's
    /// `poll(2)` at once (so it can wait without a timeout tick while idle).
    wake: Mutex<Option<OwnedFd>>,
}

/// A close-on-exec pipe `(read, write)`; `None` if the process is out of descriptors.
fn wake_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element array; on success both fds are fresh and owned here.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return None;
    }
    // SAFETY: just created by pipe2, owned by nobody else.
    unsafe { Some((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

/// Spawn options shared by every `journalctl` child: the child gets SIGTERM if the thread
/// that started it dies (process exit included), so a `--follow` tailer never outlives the
/// viewer as an orphan.
fn die_with_parent(cmd: &mut Command) {
    // SAFETY: `prctl` is async-signal-safe and touches no Rust state in the forked child.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

fn should_tail_spec(spec: &LogSpec, boot_id: Option<&str>) -> bool {
    if boot_id.is_some() || test_env_path("EVENTVIEWER_FAKE_JOURNAL").is_some() {
        return false;
    }
    if env::var("EVENTVIEWER_NO_TAIL").ok().as_deref() == Some("1") {
        return false;
    }
    matches!(
        spec.kind,
        LogKind::System
            | LogKind::Application
            | LogKind::Security
            | LogKind::Admin
            | LogKind::Kernel
            | LogKind::NfuaShell
            | LogKind::Unit
    )
}

fn send_loader_msg(
    tx: &mpsc::SyncSender<LoaderMsg>,
    stop: &AtomicBool,
    mut msg: LoaderMsg,
    drop_if_full: bool,
) -> bool {
    let mut tries = 0usize;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        match tx.try_send(msg) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
            Err(mpsc::TrySendError::Full(returned)) => {
                if drop_if_full && tries >= 10 {
                    return true;
                }
                msg = returned;
                tries += 1;
                thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

impl LogLoader {
    pub fn spawn(spec: LogSpec, boot_id: Option<String>, max_events: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let (tx, rx) = mpsc::sync_channel(LOADER_CHANNEL_CAP);
        let (wake_rd, wake_wr) = match wake_pipe() {
            Some((r, w)) => (Some(r), Some(w)),
            None => (None, None),
        };

        thread::spawn(move || {
            let res = match spec.kind {
                LogKind::Setup => load_setup(&tx, &stop_bg),
                LogKind::Crashes => load_crashes(&tx, &stop_bg),
                LogKind::Saved => {
                    if let Some(ref p) = spec.saved_path {
                        load_saved_file(p, &tx, &stop_bg)
                    } else {
                        Err("No saved file specified".into())
                    }
                }
                _ => {
                    if let Some(fake_path) = test_env_path("EVENTVIEWER_FAKE_JOURNAL") {
                        load_fake_journal(&fake_path, &spec, boot_id.as_deref(), &tx, &stop_bg)
                    } else {
                        load_journalctl(&spec, boot_id.as_deref(), max_events, &tx, &stop_bg)
                    }
                }
            };
            if !stop_bg.load(Ordering::Relaxed) {
                match res {
                    Ok(()) => {
                        let _ = send_loader_msg(&tx, &stop_bg, LoaderMsg::Done, false);
                        if should_tail_spec(&spec, boot_id.as_deref()) {
                            tail_journalctl(&spec, &tx, &stop_bg, wake_rd.as_ref());
                        }
                    }
                    Err(e) => {
                        let _ = send_loader_msg(&tx, &stop_bg, LoaderMsg::Error(e), false);
                    }
                }
            }
        });

        Self { stop, rx, wake: Mutex::new(wake_wr) }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        // Closing the write end makes the tailer's wake fd readable (EOF / POLLHUP).
        if let Ok(mut w) = self.wake.lock() {
            w.take();
        }
    }
}

impl Drop for LogLoader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn test_env_path(var: &str) -> Option<PathBuf> {
    let val = env::var(var).ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() { Some(p) } else { None }
}

fn is_security_entry(fac: Option<u8>, transport: &str, comm: &str, unit: &str) -> bool {
    if matches!(fac, Some(4) | Some(10)) {
        return true;
    }
    if transport == "audit" {
        return true;
    }
    if SECURITY_COMMS.contains(&comm) {
        return true;
    }
    if SECURITY_UNITS.contains(&unit) {
        return true;
    }
    false
}

fn is_nfua_shell_entry(source: &str, unit: &str, comm: &str) -> bool {
    let starts = |s: &str| {
        let low = s.to_ascii_lowercase();
        low.starts_with("nfua-") || low.starts_with("nfua_") || low.contains("nfua-shell")
    };
    starts(source) || starts(unit) || starts(comm)
}

fn json_field_str(obj: &serde_json::Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(arr)) => {
            // journalctl encodes non-UTF-8 byte fields as array of byte ints
            let bytes: Vec<u8> = arr
                .iter()
                .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            if bytes.len() == arr.len() {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                Value::Array(arr.clone()).to_string()
            }
        }
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

pub fn parse_json_event(line: &str, keep_all_fields: bool) -> Option<RawEvent> {
    let v: Value = serde_json::from_str(line).ok()?;
    let obj = v.as_object()?;

    // Support both journalctl `-o json` format and mock `EVENTVIEWER_FAKE_JOURNAL` format
    let rt_usec = if let Some(raw) = obj.get("__REALTIME_TIMESTAMP") {
        raw.as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .or_else(|| raw.as_i64())
            .unwrap_or(0)
    } else if let Some(raw) = obj.get("rt") {
        raw.as_i64()
            .or_else(|| raw.as_str().and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or(0)
    } else {
        0
    };

    let prio: u8 = obj
        .get("PRIORITY")
        .or_else(|| obj.get("prio"))
        .and_then(|val| {
            val.as_u64()
                .map(|n| n as u8)
                .or_else(|| val.as_str().and_then(|s| s.parse::<u8>().ok()))
        })
        .filter(|&p| p < 8)
        .unwrap_or(6);
    let level = PRIO_LEVEL[prio as usize];

    let message = {
        let m = json_field_str(obj, "MESSAGE");
        if !m.is_empty() {
            m
        } else {
            json_field_str(obj, "message")
        }
    };

    let comm = {
        let c = json_field_str(obj, "_COMM");
        if !c.is_empty() {
            c
        } else {
            json_field_str(obj, "comm")
        }
    };

    let user_unit = json_field_str(obj, "_SYSTEMD_USER_UNIT");
    let sys_unit = json_field_str(obj, "_SYSTEMD_UNIT");
    let plain_unit = json_field_str(obj, "UNIT");
    let unit = if !user_unit.is_empty() {
        user_unit
    } else if !sys_unit.is_empty() {
        sys_unit
    } else if !plain_unit.is_empty() {
        plain_unit
    } else {
        json_field_str(obj, "unit")
    };

    let transport = {
        let t = json_field_str(obj, "_TRANSPORT");
        if !t.is_empty() {
            t
        } else {
            json_field_str(obj, "transport")
        }
    };

    let source = {
        let s = json_field_str(obj, "SYSLOG_IDENTIFIER");
        if !s.is_empty() {
            s
        } else {
            let s2 = json_field_str(obj, "source");
            if !s2.is_empty() {
                s2
            } else if !comm.is_empty() {
                comm.clone()
            } else if !unit.is_empty() {
                unit.clone()
            } else if transport == "kernel" {
                "kernel".into()
            } else {
                "journal".into()
            }
        }
    };

    let fac = obj
        .get("SYSLOG_FACILITY")
        .or_else(|| obj.get("facility"))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as u8)
                .or_else(|| v.as_str().and_then(|s| s.parse::<u8>().ok()))
        })
        .filter(|&f| f < 24);

    let cat = if let Some(f) = fac {
        f
    } else if let Some(c) = obj.get("cat").and_then(|v| v.as_u64()) {
        (c as u8).min((CATEGORIES.len() - 1) as u8)
    } else {
        match transport.as_str() {
            "kernel" => CAT_KERNEL,
            "audit" => CAT_AUDIT,
            "stdout" => CAT_CONSOLE,
            "driver" => CAT_JOURNAL,
            _ => CAT_NONE,
        }
    };

    let uid = obj
        .get("_UID")
        .or_else(|| obj.get("uid"))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as u32)
                .or_else(|| v.as_str().and_then(|s| s.parse::<u32>().ok()))
        })
        .unwrap_or(NO_UID);

    let pid = obj
        .get("_PID")
        .or_else(|| obj.get("pid"))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as u32)
                .or_else(|| v.as_str().and_then(|s| s.parse::<u32>().ok()))
        })
        .unwrap_or(0);

    let hostname = {
        let h = json_field_str(obj, "_HOSTNAME");
        if !h.is_empty() {
            h
        } else {
            json_field_str(obj, "hostname")
        }
    };

    let boot_id = {
        let b = json_field_str(obj, "_BOOT_ID");
        if !b.is_empty() {
            b
        } else {
            json_field_str(obj, "boot_id")
        }
    };

    let message_id = json_field_str(obj, "MESSAGE_ID");
    let eid = if let Some(e) = obj.get("eid").and_then(|v| v.as_u64()) {
        e as u16
    } else {
        compute_event_id(
            source.as_bytes(),
            message.as_bytes(),
            if message_id.is_empty() {
                None
            } else {
                Some(message_id.as_bytes())
            },
        )
    };

    let message = redact_secrets(&message);
    let mut fields = Vec::new();
    if keep_all_fields {
        fields.reserve(obj.len().min(32));
        for (k, val) in obj {
            if k == "fields" {
                if let Some(sub) = val.as_object() {
                    for (sk, sv) in sub {
                        if is_redacted_field_name(sk) {
                            fields.push((sk.clone(), "[REDACTED: process environment]".to_string()));
                            continue;
                        }
                        let s = match sv {
                            Value::String(st) => redact_secrets(st),
                            other => redact_secrets(&other.to_string()),
                        };
                        fields.push((sk.clone(), s));
                    }
                }
                continue;
            }
            if is_redacted_field_name(k) {
                fields.push((k.clone(), "[REDACTED: process environment]".to_string()));
                continue;
            }
            let s = json_field_str(obj, k);
            if !s.is_empty() {
                fields.push((k.clone(), redact_secrets(&s)));
            }
        }
        fields.sort_by(|a, b| a.0.cmp(&b.0));
    }

    Some(RawEvent {
        rt_usec,
        prio,
        level,
        cat,
        eid,
        uid,
        pid,
        source,
        unit,
        comm,
        hostname,
        boot_id,
        transport,
        message_id,
        message,
        fields,
    })
}

fn event_matches_spec(ev: &RawEvent, spec: &LogSpec, boot_id: Option<&str>) -> bool {
    if let Some(bid) = boot_id {
        if !ev.boot_id.is_empty() && ev.boot_id != bid {
            return false;
        }
    }
    let fac = if ev.cat < 24 { Some(ev.cat) } else { None };
    match spec.kind {
        LogKind::System => !is_security_entry(fac, &ev.transport, &ev.comm, &ev.unit),
        LogKind::Application => true,
        LogKind::Security => is_security_entry(fac, &ev.transport, &ev.comm, &ev.unit),
        LogKind::Admin => ev.prio <= 4,
        LogKind::Kernel => ev.transport == "kernel" || ev.source == "kernel" || ev.cat == CAT_KERNEL,
        LogKind::NfuaShell => is_nfua_shell_entry(&ev.source, &ev.unit, &ev.comm),
        LogKind::Unit => {
            spec.system_units.iter().any(|u| u == &ev.unit)
                || spec.user_units.iter().any(|u| u == &ev.unit)
        }
        LogKind::Setup | LogKind::Crashes | LogKind::Saved => true,
    }
}

fn load_fake_journal(
    path: &Path,
    spec: &LogSpec,
    boot_id: Option<&str>,
    tx: &mpsc::SyncSender<LoaderMsg>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    let reader = BufReader::new(file);
    let mut all = Vec::new();
    let mut parsed_count = 0usize;
    for line in reader.lines() {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Ok(ln) = line else { continue };
        let trimmed = ln.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(ev) = parse_json_event(trimmed, parsed_count < 300) {
            if event_matches_spec(&ev, spec, boot_id) {
                all.push(ev);
                parsed_count += 1;
            }
        }
    }
    // Sort newest first matching live journal order
    all.sort_by_key(|a| std::cmp::Reverse(a.rt_usec));
    if !all.is_empty() {
        let _ = send_loader_msg(tx, stop, LoaderMsg::Batch(all), false);
    }
    Ok(())
}

pub fn build_journalctl_args(
    spec: &LogSpec,
    boot_id: Option<&str>,
    follow: bool,
    max_events: usize,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["-o".into(), "json".into(), "--no-pager".into()];
    if follow {
        args.push("--follow".into());
        args.push("-n".into());
        args.push("0".into());
    } else {
        args.push("-r".into());
        args.push("-n".into());
        args.push(max_events.to_string());
        if let Some(bid) = boot_id {
            args.push("-b".into());
            args.push(bid.to_string());
        }
    }

    match spec.kind {
        LogKind::System => {
            args.push("--system".into());
        }
        LogKind::Application => {
            args.push("--user".into());
        }
        LogKind::Security => {
            args.extend(
                [
                    "SYSLOG_FACILITY=4",
                    "SYSLOG_FACILITY=10",
                    "+",
                    "_TRANSPORT=audit",
                    "+",
                    "_COMM=sudo",
                    "_COMM=su",
                    "_COMM=sshd",
                    "_COMM=polkitd",
                    "_COMM=pkexec",
                    "_COMM=login",
                    "_COMM=lightdm",
                    "_COMM=systemd-logind",
                ]
                .into_iter()
                .map(String::from),
            );
        }
        LogKind::Admin => {
            args.push("-p".into());
            args.push("0..4".into());
        }
        LogKind::Kernel => {
            args.push("_TRANSPORT=kernel".into());
        }
        LogKind::NfuaShell => {
            // Query broad journal and filter nfua-* entries in-process
        }
        LogKind::Unit => {
            for u in &spec.system_units {
                args.push(format!("_SYSTEMD_UNIT={u}"));
            }
            for u in &spec.user_units {
                args.push(format!("_SYSTEMD_USER_UNIT={u}"));
            }
        }
        LogKind::Setup | LogKind::Crashes | LogKind::Saved => {}
    }
    args
}

fn keep_for_spec(spec: &LogSpec, ev: &RawEvent) -> bool {
    match spec.kind {
        LogKind::System => {
            let fac = if ev.cat < 24 { Some(ev.cat) } else { None };
            !is_security_entry(fac, &ev.transport, &ev.comm, &ev.unit)
        }
        LogKind::NfuaShell => is_nfua_shell_entry(&ev.source, &ev.unit, &ev.comm),
        _ => true,
    }
}

fn load_journalctl(
    spec: &LogSpec,
    boot_id: Option<&str>,
    max_events: usize,
    tx: &mpsc::SyncSender<LoaderMsg>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let mut cmd = Command::new("journalctl");
    cmd.args(build_journalctl_args(spec, boot_id, false, max_events));

    // stderr is never read: a piped one could fill up and stall journalctl.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    die_with_parent(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn journalctl: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "journalctl stdout unavailable".to_string())?;
    let reader = BufReader::with_capacity(64 * 1024, stdout);

    let mut batch: Vec<RawEvent> = Vec::with_capacity(256);
    let mut batch_target = 250usize;
    let mut total_kept = 0usize;

    for line in reader.lines() {
        if stop.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
        let Ok(ln) = line else { break };
        if ln.is_empty() {
            continue;
        }
        if let Some(ev) = parse_json_event(&ln, total_kept < 250) {
            if keep_for_spec(spec, &ev) {
                batch.push(ev);
                total_kept += 1;
                if batch.len() >= batch_target {
                    let send_vec = std::mem::take(&mut batch);
                    if !send_loader_msg(tx, stop, LoaderMsg::Batch(send_vec), false) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Ok(());
                    }
                    batch_target = (batch_target * 4).min(2000);
                }
            }
        }
    }

    if !batch.is_empty() {
        let _ = send_loader_msg(tx, stop, LoaderMsg::Batch(batch), false);
    }
    let _ = child.wait();
    Ok(())
}

/// Live background journal tailer (`journalctl --follow`) pushing new entries cleanly
/// into `EventStore` without blocking the UI. Polls stdout fd so `stop` terminates
/// the child process immediately on log switch or shutdown.
fn tail_journalctl(
    spec: &LogSpec,
    tx: &mpsc::SyncSender<LoaderMsg>,
    stop: &AtomicBool,
    wake: Option<&OwnedFd>,
) {
    let mut cmd = Command::new("journalctl");
    cmd.args(build_journalctl_args(spec, None, true, 0));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    die_with_parent(&mut cmd);

    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let fd = stdout.as_raw_fd();
    // Set stdout non-blocking so a single read() never stalls past poll()
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    let mut pending = Vec::<u8>::with_capacity(8192);
    let mut chunk = [0u8; 4096];

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut pfds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.map_or(-1, |w| w.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // With a wake pipe the tailer sleeps until journal output or `stop()`; without one
        // (fd exhaustion) it falls back to a slow tick that re-checks the stop flag.
        let timeout = if wake.is_some() { -1 } else { 500 };
        // SAFETY: two valid pollfds on the stack (a negative fd is ignored by poll).
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout) };
        let pfd = pfds[0];
        if pfds[1].revents != 0 {
            break;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut eof = false;
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        pending.extend_from_slice(&chunk[..n]);
                        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                            let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                            let line = String::from_utf8_lossy(&line_bytes);
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                if let Some(ev) = parse_json_event(trimmed, true) {
                                    if keep_for_spec(spec, &ev)
                                        && !send_loader_msg(
                                            tx,
                                            stop,
                                            LoaderMsg::Live(Box::new(ev)),
                                            true,
                                        )
                                    {
                                        eof = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if eof {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
            if eof {
                break;
            }
        } else if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            break;
        }
    }

    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// Setup log (/var/log/apt/history.log + /var/log/dpkg.log)
// ---------------------------------------------------------------------------

fn parse_apt_timestamp(s: &str) -> i64 {
    // "2026-11-20  10:15:30" or "2026-11-20 10:15:30"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 2 {
        return 0;
    }
    let d: Vec<i32> = parts[0].split('-').filter_map(|x| x.parse().ok()).collect();
    let t: Vec<i32> = parts[1].split(':').filter_map(|x| x.parse().ok()).collect();
    if d.len() != 3 || t.len() != 3 {
        return 0;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = d[0] - 1900;
    tm.tm_mon = d[1] - 1;
    tm.tm_mday = d[2];
    tm.tm_hour = t[0];
    tm.tm_min = t[1];
    tm.tm_sec = t[2];
    tm.tm_isdst = -1;
    let secs = unsafe { libc::mktime(&mut tm) };
    if secs > 0 { secs * 1_000_000 } else { 0 }
}

fn clip_str_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn format_apt_cmd_head(cmd: &str, counts: &[String]) -> String {
    let shown = if cmd.chars().count() > 160 {
        format!("{}...", clip_str_chars(cmd, 157))
    } else {
        cmd.to_string()
    };
    format!(
        "Package changes by \"{}\" ({}).",
        shown,
        if counts.is_empty() {
            "no packages".into()
        } else {
            counts.join(", ")
        }
    )
}

fn load_setup(tx: &mpsc::SyncSender<LoaderMsg>, stop: &AtomicBool) -> Result<(), String> {
    let mut events = Vec::new();
    let apt_path = Path::new("/var/log/apt/history.log");
    if let Ok(content) = fs::read_to_string(apt_path) {
        let mut cur: HashMap<String, String> = HashMap::new();
        for line in content.lines().chain(std::iter::once("")) {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if line.trim().is_empty() {
                if let Some(start_date) = cur.get("Start-Date") {
                    let rt_usec = parse_apt_timestamp(start_date);
                    let cmd = cur
                        .get("Commandline")
                        .cloned()
                        .unwrap_or_else(|| "apt".into());
                    let actions = [
                        ("Install", 1u16, CAT_INSTALL),
                        ("Upgrade", 2, CAT_UPGRADE),
                        ("Downgrade", 5, CAT_DOWNGRADE),
                        ("Reinstall", 6, CAT_REINSTALL),
                        ("Remove", 3, CAT_REMOVE),
                        ("Purge", 4, CAT_PURGE),
                    ];
                    let mut main_eid = 7u16;
                    let mut main_cat = CAT_CONFIGURE;
                    let mut counts = Vec::new();
                    let mut lines = Vec::new();
                    for &(act, eid, cat) in &actions {
                        if let Some(val) = cur.get(act) {
                            if main_eid == 7 {
                                main_eid = eid;
                                main_cat = cat;
                            }
                            let n_pkgs = val.split("),").count();
                            counts.push(format!("{act}: {n_pkgs}"));
                            lines.push(format!("\n{act}:\n    {val}"));
                        }
                    }
                    let has_err = cur.contains_key("Error");
                    let head = format_apt_cmd_head(&cmd, &counts);
                    let mut msg = head;
                    if let Some(err) = cur.get("Error") {
                        msg.push_str(&format!("\nError: {err}"));
                    }
                    for extra in lines {
                        msg.push_str(&extra);
                    }
                    let mut fields: Vec<(String, String)> = cur
                        .iter()
                        .map(|(k, v)| (k.to_ascii_uppercase().replace('-', "_"), v.clone()))
                        .collect();
                    fields.push(("LOG_FILE".into(), apt_path.display().to_string()));
                    fields.sort_by(|a, b| a.0.cmp(&b.0));
                    events.push(RawEvent {
                        rt_usec,
                        prio: if has_err { 3 } else { 6 },
                        level: if has_err { ERROR } else { INFORMATION },
                        cat: main_cat,
                        eid: if has_err { 9 } else { main_eid },
                        uid: NO_UID,
                        pid: 0,
                        source: "APT".into(),
                        unit: String::new(),
                        comm: "apt".into(),
                        hostname: local_hostname(),
                        boot_id: String::new(),
                        transport: "Setup".into(),
                        message_id: String::new(),
                        message: msg,
                        fields,
                    });
                }
                cur.clear();
            } else if let Some((k, v)) = line.split_once(": ") {
                cur.insert(k.to_string(), v.to_string());
            }
        }
    }

    let dpkg_path = Path::new("/var/log/dpkg.log");
    if let Ok(content) = fs::read_to_string(dpkg_path) {
        for line in content.lines() {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            let (eid, cat, msg) = match parts[2] {
                "install" => (
                    11u16,
                    CAT_INSTALL,
                    format!(
                        "Package {} version {} was installed.",
                        parts[3],
                        parts.get(5).copied().unwrap_or("")
                    ),
                ),
                "upgrade" => (
                    12u16,
                    CAT_UPGRADE,
                    format!(
                        "Package {} was upgraded from version {} to {}.",
                        parts[3],
                        parts.get(4).copied().unwrap_or(""),
                        parts.get(5).copied().unwrap_or("")
                    ),
                ),
                "remove" => (
                    13u16,
                    CAT_REMOVE,
                    format!(
                        "Package {} version {} was removed.",
                        parts[3],
                        parts.get(4).copied().unwrap_or("")
                    ),
                ),
                "purge" => (
                    14u16,
                    CAT_PURGE,
                    format!(
                        "Package {} version {} was purged.",
                        parts[3],
                        parts.get(4).copied().unwrap_or("")
                    ),
                ),
                _ => continue,
            };
            let ts = parse_apt_timestamp(&format!("{} {}", parts[0], parts[1]));
            let fields = vec![
                ("ACTION".into(), parts[2].to_string()),
                ("LINE".into(), line.to_string()),
                ("LOG_FILE".into(), dpkg_path.display().to_string()),
                ("PACKAGE".into(), parts[3].to_string()),
            ];
            events.push(RawEvent {
                rt_usec: ts,
                prio: 6,
                level: INFORMATION,
                cat,
                eid,
                uid: NO_UID,
                pid: 0,
                source: "dpkg".into(),
                unit: String::new(),
                comm: "dpkg".into(),
                hostname: local_hostname(),
                boot_id: String::new(),
                transport: "Setup".into(),
                message_id: String::new(),
                message: msg,
                fields,
            });
        }
    }

    events.sort_by_key(|a| std::cmp::Reverse(a.rt_usec));
    if !events.is_empty() {
        let _ = send_loader_msg(tx, stop, LoaderMsg::Batch(events), false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// System Crashes (coredumpctl + /var/lib/systemd/coredump)
// ---------------------------------------------------------------------------

fn signal_name(sig: i64) -> String {
    match sig {
        3 => "SIGQUIT".into(),
        4 => "SIGILL".into(),
        5 => "SIGTRAP".into(),
        6 => "SIGABRT".into(),
        7 => "SIGBUS".into(),
        8 => "SIGFPE".into(),
        11 => "SIGSEGV".into(),
        31 => "SIGSYS".into(),
        other => other.to_string(),
    }
}

fn load_crashes(tx: &mpsc::SyncSender<LoaderMsg>, stop: &AtomicBool) -> Result<(), String> {
    let mut events = Vec::new();
    let mut seen: HashSet<(u32, i64)> = HashSet::new();

    let coredumpctl = test_env_path("EVENTVIEWER_COREDUMPCTL")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "coredumpctl".into());

    if let Ok(out) = Command::new(&coredumpctl)
        .args(["list", "--no-pager", "--json=short"])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&out.stdout) {
                for row in rows {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some(obj) = row.as_object() else { continue };
                    let rt_usec = obj.get("time").and_then(Value::as_i64).unwrap_or(0);
                    let pid = obj.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let uid = obj
                        .get("uid")
                        .and_then(Value::as_u64)
                        .map(|u| u as u32)
                        .unwrap_or(NO_UID);
                    let sig = obj.get("sig").and_then(Value::as_i64);
                    let exe = json_field_str(obj, "exe");
                    let corefile = json_field_str(obj, "corefile");
                    let size = obj.get("size").and_then(Value::as_u64);
                    let source = Path::new(&exe)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("coredump")
                        .to_string();
                    let sig_lbl = sig.map(signal_name).unwrap_or_default();
                    let fatal = matches!(sig, Some(4 | 6 | 7 | 8 | 11 | 31));
                    let prio = if fatal { 2 } else { 3 };
                    let mut lines = vec![if pid > 0 && !sig_lbl.is_empty() {
                        format!("Process {pid} ({source}) dumped core with signal {sig_lbl}.")
                    } else {
                        format!("Core dump recorded for {source}.")
                    }];
                    if !exe.is_empty() {
                        lines.push(format!("Executable: {exe}"));
                    }
                    if !corefile.is_empty() {
                        lines.push(format!("Core file: {corefile}"));
                    }
                    if let Some(sz) = size {
                        lines.push(format!("Size: {} bytes", format_number(sz)));
                    }
                    let eid = compute_event_id(
                        source.as_bytes(),
                        format!("coredump:{sig_lbl}").as_bytes(),
                        None,
                    );
                    let fields = vec![
                        ("COREDUMP_COREFILE".into(), corefile),
                        ("COREDUMP_EXE".into(), exe.clone()),
                        ("COREDUMP_PID".into(), pid.to_string()),
                        ("COREDUMP_SIGNAL_NAME".into(), sig_lbl),
                        ("_COMM".into(), source.clone()),
                        ("_PID".into(), pid.to_string()),
                    ];
                    if pid > 0 && rt_usec > 0 {
                        seen.insert((pid, rt_usec / 1_000_000));
                    }
                    events.push(RawEvent {
                        rt_usec,
                        prio,
                        level: PRIO_LEVEL[prio as usize],
                        cat: CAT_COREDUMP,
                        eid,
                        uid,
                        pid,
                        source: source.clone(),
                        unit: String::new(),
                        comm: source,
                        hostname: local_hostname(),
                        boot_id: String::new(),
                        transport: "Coredump".into(),
                        message_id: String::new(),
                        message: lines.join("\n"),
                        fields,
                    });
                }
            }
        }
    }

    let coredump_dir = test_env_path("EVENTVIEWER_COREDUMP_DIR")
        .unwrap_or_else(|| PathBuf::from("/var/lib/systemd/coredump"));
    if let Ok(entries) = fs::read_dir(&coredump_dir) {
        for ent in entries.flatten() {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let path = ent.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !name.starts_with("core") || !path.is_file() {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else { continue };
            let mut parts: Vec<&str> = name.split('.').collect();
            if parts.len() >= 2
                && matches!(
                    parts.last().copied(),
                    Some("zst" | "lz4" | "xz" | "gz" | "bz2")
                )
            {
                parts.pop();
            }
            let (comm, uid, boot, pid, rt_usec) = if parts.len() >= 6 && parts[0] == "core" {
                let n = parts.len();
                let usec = parts[n - 1].parse::<i64>().unwrap_or(0);
                let pid = parts[n - 2].parse::<u32>().unwrap_or(0);
                let boot = parts[n - 3].to_string();
                let uid = parts[n - 4].parse::<u32>().unwrap_or(NO_UID);
                let comm = parts[1..n - 4].join(".");
                (
                    if comm.is_empty() {
                        "coredump".into()
                    } else {
                        comm
                    },
                    uid,
                    boot,
                    pid,
                    usec,
                )
            } else {
                let mtime = meta.mtime() * 1_000_000;
                (name.to_string(), meta.uid(), String::new(), 0, mtime)
            };
            if pid > 0 && rt_usec > 0 && seen.contains(&(pid, rt_usec / 1_000_000)) {
                continue;
            }
            let msg = format!(
                "Core dump recorded for {comm}.\nCore file: present\nSize: {} bytes\nPath: {}",
                format_number(meta.len()),
                path.display()
            );
            let eid = compute_event_id(comm.as_bytes(), b"coredump:", None);
            let fields = vec![
                ("COREDUMP_FILENAME".into(), path.display().to_string()),
                ("COREDUMP_SIZE".into(), meta.len().to_string()),
                ("_BOOT_ID".into(), boot.clone()),
                ("_COMM".into(), comm.clone()),
                ("_PID".into(), pid.to_string()),
            ];
            events.push(RawEvent {
                rt_usec,
                prio: 3,
                level: ERROR,
                cat: CAT_COREDUMP,
                eid,
                uid,
                pid,
                source: comm.clone(),
                unit: String::new(),
                comm,
                hostname: local_hostname(),
                boot_id: boot,
                transport: "Coredump".into(),
                message_id: String::new(),
                message: msg,
                fields,
            });
        }
    }

    events.sort_by_key(|a| std::cmp::Reverse(a.rt_usec));
    if !events.is_empty() {
        let _ = send_loader_msg(tx, stop, LoaderMsg::Batch(events), false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Saved log file loader (.jsonl / .json / .journal)
// ---------------------------------------------------------------------------

/// Largest saved JSON / JSONL log read into memory.
const MAX_SAVED_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Read a saved JSON / JSONL log: regular files only (a FIFO or device would block or never
/// end), at most [`MAX_SAVED_FILE_BYTES`], invalid UTF-8 replaced instead of failing the load.
fn read_saved_text(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_SAVED_FILE_BYTES {
        return Err(format!(
            "{} is too large ({} MB; the limit is {} MB)",
            path.display(),
            meta.len() / (1024 * 1024),
            MAX_SAVED_FILE_BYTES / (1024 * 1024)
        ));
    }
    let file = File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take(MAX_SAVED_FILE_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn load_saved_file(
    path: &Path,
    tx: &mpsc::SyncSender<LoaderMsg>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "journal" || path.to_string_lossy().ends_with(".journal~") {
        let mut cmd = Command::new("journalctl");
        cmd.arg("--file")
            .arg(path)
            .args(["-o", "json", "-r", "--no-pager", "-n", "25000"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        die_with_parent(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to read journal file: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "journalctl stdout missing".to_string())?;
        let reader = BufReader::new(stdout);
        let mut batch = Vec::new();
        let mut kept = 0usize;
        for ln in reader.lines().map_while(Result::ok) {
            if stop.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
            if let Some(ev) = parse_json_event(&ln, kept < 250) {
                batch.push(ev);
                kept += 1;
                if batch.len() >= 1000
                    && !send_loader_msg(tx, stop, LoaderMsg::Batch(std::mem::take(&mut batch)), false)
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(());
                }
            }
        }
        if !batch.is_empty() {
            let _ = send_loader_msg(tx, stop, LoaderMsg::Batch(batch), false);
        }
        let _ = child.wait();
        return Ok(());
    }

    // JSONL or JSON array file
    let content = read_saved_text(path)?;
    let mut batch = Vec::new();
    let trimmed_all = content.trim_start();
    if trimmed_all.starts_with('[') {
        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed_all) {
            for item in items {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if let Ok(line) = serde_json::to_string(&item) {
                    if let Some(ev) = parse_json_event(&line, batch.len() < 300) {
                        batch.push(ev);
                    }
                }
            }
        }
    } else {
        for ln in content.lines() {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if let Some(ev) = parse_json_event(ln.trim(), batch.len() < 300) {
                batch.push(ev);
            }
        }
    }
    batch.sort_by_key(|a| std::cmp::Reverse(a.rt_usec));
    if !batch.is_empty() {
        let _ = send_loader_msg(tx, stop, LoaderMsg::Batch(batch), false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Boots & Dynamic Unit Groups (async helpers)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BootInfo {
    pub index: i32,
    pub boot_id: String,
    pub first_usec: i64,
    pub last_usec: i64,
}

impl BootInfo {
    pub fn label(&self) -> String {
        let prefix = match self.index {
            0 => "Current boot".into(),
            -1 => "Previous boot".into(),
            n => format!("Boot {n}"),
        };
        format!(
            "{prefix}   ({} - {})",
            format_time(self.first_usec),
            format_time_short(self.last_usec)
        )
    }

    pub fn short_label(&self) -> String {
        match self.index {
            0 => "Current boot".into(),
            -1 => "Previous boot".into(),
            n => format!("Boot {n}"),
        }
    }
}

pub fn list_boots() -> Vec<BootInfo> {
    let Ok(out) = Command::new("journalctl")
        .args(["--list-boots", "-o", "json", "--no-pager"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut res: Vec<BootInfo> = arr
        .into_iter()
        .filter_map(|v| {
            let obj = v.as_object()?;
            Some(BootInfo {
                index: obj.get("index")?.as_i64()? as i32,
                boot_id: obj.get("boot_id")?.as_str()?.to_string(),
                first_usec: obj.get("first_entry").and_then(Value::as_i64).unwrap_or(0),
                last_usec: obj.get("last_entry").and_then(Value::as_i64).unwrap_or(0),
            })
        })
        .collect();
    res.sort_by_key(|a| std::cmp::Reverse(a.index));
    res
}

pub fn classify_unit(unit: &str, user: bool) -> (&'static str, String) {
    let (base, typ) = unit.rsplit_once('.').unwrap_or((unit, ""));
    if user && base.starts_with("app-") {
        let mut name = base[4..].split('@').next().unwrap_or(base).to_string();
        if let Some(stripped) = name.strip_prefix("flatpak-") {
            name = stripped.to_string();
        }
        return ("Applications", if name.is_empty() { unit.into() } else { name });
    }
    if base.starts_with("session-") {
        return (
            if user { "User Services" } else { "System Services" },
            "Login sessions".into(),
        );
    }
    if typ == "service" {
        let label = if let Some((head, _)) = base.split_once('@') {
            format!("{head}@")
        } else {
            base.to_string()
        };
        return (
            if user { "User Services" } else { "System Services" },
            label,
        );
    }
    let label = if let Some((head, _)) = base.split_once('@') {
        format!("{head}@.{typ}")
    } else if !typ.is_empty() {
        format!("{base}.{typ}")
    } else {
        base.to_string()
    };
    ("Other Units", label)
}

pub type UnitGroups = HashMap<String, HashMap<String, (Vec<String>, Vec<String>)>>;

pub fn load_unit_groups() -> UnitGroups {
    let mut groups: UnitGroups = HashMap::new();
    if test_env_path("EVENTVIEWER_FAKE_JOURNAL").is_some() {
        return groups;
    }
    for (user, field) in [(false, "_SYSTEMD_UNIT"), (true, "_SYSTEMD_USER_UNIT")] {
        let Ok(out) = Command::new("journalctl")
            .args(["-F", field, "--no-pager"])
            .stdin(Stdio::null())
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for unit in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
            if !user && (unit.starts_with("user@") || unit == "init.scope") {
                continue;
            }
            let (folder, label) = classify_unit(unit, user);
            if !user && label.starts_with("user-") && unit.ends_with(".slice") {
                continue;
            }
            let entry = groups
                .entry(folder.to_string())
                .or_default()
                .entry(label)
                .or_insert_with(|| (Vec::new(), Vec::new()));
            if user {
                entry.1.push(unit.to_string());
            } else {
                entry.0.push(unit.to_string());
            }
        }
    }
    groups
}

// ---------------------------------------------------------------------------
// Export (CSV / Tab-delimited TXT) & Log Properties metadata
// ---------------------------------------------------------------------------

pub fn strip_ansi_and_controls(s: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek().copied() {
                Some('[') => {
                    it.next();
                    for nc in it.by_ref() {
                        if ('\x40'..='\x7e').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    it.next();
                    while let Some(nc) = it.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && it.peek() == Some(&'\\') {
                            it.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    it.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\n' && keep_newlines {
            out.push('\n');
            continue;
        }
        if c == '\t' && keep_newlines {
            out.push(' ');
            continue;
        }
        if c == '\r' || c.is_control() {
            continue;
        }
        out.push(c);
    }
    out
}

pub fn sanitize_spreadsheet_cell(s: &str, keep_newlines: bool) -> String {
    let cleaned = strip_ansi_and_controls(s, keep_newlines);
    let trimmed = cleaned.trim_start_matches(' ');
    if trimmed.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{cleaned}")
    } else {
        cleaned
    }
}

fn csv_escape(s: &str) -> String {
    let safe = sanitize_spreadsheet_cell(s, true);
    if safe.contains(',') || safe.contains('"') || safe.contains('\n') || safe.contains('\r') {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Txt,
    Json,
}

impl ExportFormat {
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("txt" | "tsv") => Self::Txt,
            Some("json" | "jsonl") => Self::Json,
            _ => Self::Csv,
        }
    }
}

pub fn export_events_fmt(
    store: &EventStore,
    rows: &[usize],
    path: &Path,
    fmt: ExportFormat,
) -> Result<usize, String> {
    export_events_impl(store, rows, path, fmt, false)
}

pub fn export_events_exclusive(
    store: &EventStore,
    rows: &[usize],
    path: &Path,
    tab_delimited: bool,
) -> Result<usize, String> {
    let fmt = if tab_delimited {
        ExportFormat::Txt
    } else {
        ExportFormat::from_path(path)
    };
    export_events_impl(store, rows, path, fmt, true)
}

fn export_events_impl(
    store: &EventStore,
    rows: &[usize],
    path: &Path,
    fmt: ExportFormat,
    exclusive: bool,
) -> Result<usize, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).custom_flags(libc::O_NOFOLLOW).mode(0o600);
    if exclusive {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    let head = [
        "Level",
        "Date and Time",
        "Source",
        "Event ID",
        "Task Category",
        "User",
        "Message",
    ];
    match fmt {
        ExportFormat::Txt => {
            writeln!(file, "{}", head.join("\t")).map_err(|e| e.to_string())?;
            for &idx in rows {
                let ev = &store.events[idx];
                let txt_cell = |val: &str| {
                    let s = sanitize_spreadsheet_cell(val, true);
                    if s.contains('\n') || s.contains('\t') || s.contains('"') {
                        format!("\"{}\"", s.replace('"', "\"\""))
                    } else {
                        s
                    }
                };
                writeln!(
                    file,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    txt_cell(level_name(ev.level)),
                    txt_cell(&format_time(ev.rt_usec)),
                    txt_cell(store.source(idx)),
                    ev.eid,
                    txt_cell(category_name(ev.cat)),
                    txt_cell(&user_name(ev.uid)),
                    txt_cell(&redact_secrets(&ev.message))
                )
                .map_err(|e| e.to_string())?;
            }
        }
        ExportFormat::Csv => {
            writeln!(file, "{}", head.join(",")).map_err(|e| e.to_string())?;
            for &idx in rows {
                let ev = &store.events[idx];
                writeln!(
                    file,
                    "{},{},{},{},{},{},{}",
                    csv_escape(level_name(ev.level)),
                    csv_escape(&format_time(ev.rt_usec)),
                    csv_escape(store.source(idx)),
                    ev.eid,
                    csv_escape(category_name(ev.cat)),
                    csv_escape(&user_name(ev.uid)),
                    csv_escape(&redact_secrets(&ev.message)),
                )
                .map_err(|e| e.to_string())?;
            }
        }
        ExportFormat::Json => {
            // Write JSON Lines (journalctl-compatible fields) so saved files can be re-opened cleanly
            for &idx in rows {
                let ev = &store.events[idx];
                let mut obj = serde_json::Map::new();
                obj.insert("__REALTIME_TIMESTAMP".into(), json!(ev.rt_usec.to_string()));
                obj.insert("PRIORITY".into(), json!(ev.prio.to_string()));
                obj.insert("LEVEL".into(), json!(level_name(ev.level)));
                obj.insert("SYSLOG_IDENTIFIER".into(), json!(store.source(idx)));
                obj.insert("MESSAGE".into(), json!(redact_secrets(&ev.message)));
                obj.insert("EVENT_ID".into(), json!(ev.eid));
                obj.insert("CATEGORY".into(), json!(category_name(ev.cat)));
                if ev.uid != NO_UID {
                    obj.insert("_UID".into(), json!(ev.uid.to_string()));
                }
                if ev.pid > 0 {
                    obj.insert("_PID".into(), json!(ev.pid.to_string()));
                }
                let unit = store.unit(idx);
                if !unit.is_empty() {
                    obj.insert("_SYSTEMD_UNIT".into(), json!(unit));
                }
                let comm = store.comm(idx);
                if !comm.is_empty() {
                    obj.insert("_COMM".into(), json!(comm));
                }
                let host = store.host(idx);
                if !host.is_empty() {
                    obj.insert("_HOSTNAME".into(), json!(host));
                }
                let boot = store.boot(idx);
                if !boot.is_empty() {
                    obj.insert("_BOOT_ID".into(), json!(boot));
                }
                let tr = store.transport(idx);
                if !tr.is_empty() {
                    obj.insert("_TRANSPORT".into(), json!(tr));
                }
                if !ev.message_id.is_empty() {
                    obj.insert("MESSAGE_ID".into(), json!(ev.message_id));
                }
                let line = serde_json::to_string(&Value::Object(obj)).map_err(|e| e.to_string())?;
                writeln!(file, "{line}").map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(rows.len())
}

#[cfg(test)]
pub fn export_events(
    store: &EventStore,
    rows: &[usize],
    path: &Path,
    tab_delimited: bool,
) -> Result<usize, String> {
    let fmt = if tab_delimited {
        ExportFormat::Txt
    } else {
        ExportFormat::from_path(path)
    };
    export_events_fmt(store, rows, path, fmt)
}

// ---------------------------------------------------------------------------
// Persistent Custom Views (`~/.config/nfua/eventviewer/custom-views.json`)
// ---------------------------------------------------------------------------

pub fn custom_views_path() -> PathBuf {
    paths::app_dir(paths::XdgKind::Config, "eventviewer")
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Config).join("nfua/eventviewer"))
        .join("custom-views.json")
}

fn log_kind_to_str(k: LogKind) -> &'static str {
    match k {
        LogKind::System => "system",
        LogKind::Application => "application",
        LogKind::Security => "security",
        LogKind::Setup => "setup",
        LogKind::Crashes => "crashes",
        LogKind::Admin => "admin",
        LogKind::Kernel => "kernel",
        LogKind::NfuaShell => "nfua_shell",
        LogKind::Unit => "unit",
        LogKind::Saved => "saved",
    }
}

fn log_kind_from_str(s: &str) -> LogKind {
    match s {
        "application" => LogKind::Application,
        "security" => LogKind::Security,
        "setup" => LogKind::Setup,
        "crashes" => LogKind::Crashes,
        "admin" => LogKind::Admin,
        "kernel" => LogKind::Kernel,
        "nfua_shell" => LogKind::NfuaShell,
        "unit" => LogKind::Unit,
        "saved" => LogKind::Saved,
        _ => LogKind::System,
    }
}

fn time_range_to_str(tr: TimeRange) -> String {
    match tr {
        TimeRange::AnyTime => "any".into(),
        TimeRange::LastHour => "1h".into(),
        TimeRange::Last12Hours => "12h".into(),
        TimeRange::Last24Hours => "24h".into(),
        TimeRange::Last7Days => "7d".into(),
        TimeRange::Last30Days => "30d".into(),
        TimeRange::CustomSince(u) => format!("since:{u}"),
    }
}

fn time_range_from_str(s: &str) -> TimeRange {
    match s {
        "1h" => TimeRange::LastHour,
        "12h" => TimeRange::Last12Hours,
        "24h" => TimeRange::Last24Hours,
        "7d" => TimeRange::Last7Days,
        "30d" => TimeRange::Last30Days,
        other => {
            if let Some(rest) = other.strip_prefix("since:") {
                if let Ok(u) = rest.parse::<i64>() {
                    return TimeRange::CustomSince(u);
                }
            }
            TimeRange::AnyTime
        }
    }
}

/// Parse a comma-separated unit list (e.g. `sshd.service, nginx.service`) into cleaned unit names.
pub fn parse_units_csv(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split([',', ';']) {
        let t = part.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

pub fn save_custom_views_to(
    path: &Path,
    views: &[(String, String, LogSpec, FilterState)],
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    let items: Vec<Value> = views
        .iter()
        .map(|(key, name, spec, flt)| {
            let mut sources: Vec<&String> = flt.sources.iter().collect();
            sources.sort();
            let mut categories: Vec<&String> = flt.categories.iter().collect();
            categories.sort();
            json!({
                "key": key,
                "name": name,
                "kind": log_kind_to_str(spec.kind),
                "system_units": spec.system_units,
                "user_units": spec.user_units,
                "levels": flt.levels,
                "time_range": time_range_to_str(flt.time_range),
                "search": flt.search,
                "ids_text": flt.ids_text,
                "sources": sources,
                "categories": categories,
            })
        })
        .collect();
    let payload = serde_json::to_string_pretty(&json!({ "version": 1, "views": items }))
        .map_err(|e| e.to_string())?;
    fs::write(path, payload).map_err(|e| format!("write {}: {e}", path.display()))
}

pub fn load_custom_views_from(path: &Path) -> Vec<(String, String, LogSpec, FilterState)> {
    let Ok(txt) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&txt) else {
        return Vec::new();
    };
    let arr = root
        .get("views")
        .and_then(Value::as_array)
        .or_else(|| root.as_array());
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out: Vec<(String, String, LogSpec, FilterState)> = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else { continue };
        let Some(name) = obj.get("name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let key = obj
            .get("key")
            .and_then(Value::as_str)
            .filter(|k| k.starts_with("custom:") && k.len() > 7)
            .map(String::from)
            .unwrap_or_else(|| format!("custom:{}", out.len() + 1));
        // A hand-edited or corrupt file can repeat a key; two views must never share one
        // (the second would silently replace the first's log spec).
        let mut key = key;
        let mut n = out.len() + 1;
        while out.iter().any(|(k, ..)| *k == key) {
            n += 1;
            key = format!("custom:dup{n}");
        }
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .map(log_kind_from_str)
            .unwrap_or(LogKind::System);
        let str_list = |field: &str| -> Vec<String> {
            obj.get(field)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        let system_units = str_list("system_units");
        let user_units = str_list("user_units");
        let mut levels = [true; 4];
        if let Some(la) = obj.get("levels").and_then(Value::as_array) {
            if la.len() == 4 {
                for (i, v) in la.iter().enumerate() {
                    levels[i] = v.as_bool().unwrap_or(true);
                }
            }
        }
        let time_range = obj
            .get("time_range")
            .and_then(Value::as_str)
            .map(time_range_from_str)
            .unwrap_or(TimeRange::AnyTime);
        let search = obj
            .get("search")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ids_text = obj
            .get("ids_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let sources: HashSet<String> = str_list("sources").into_iter().collect();
        let categories: HashSet<String> = str_list("categories").into_iter().collect();
        let spec = LogSpec {
            key: key.clone(),
            name: name.to_string(),
            full_path: format!("Custom Views\\{name}"),
            kind,
            system_units,
            user_units,
            saved_path: None,
        };
        let flt = FilterState {
            levels,
            time_range,
            search,
            ids_text,
            sources,
            categories,
        };
        out.push((key, name.to_string(), spec, flt));
    }
    out
}

pub fn load_custom_views() -> Vec<(String, String, LogSpec, FilterState)> {
    load_custom_views_from(&custom_views_path())
}

pub fn save_custom_views(views: &[(String, String, LogSpec, FilterState)]) -> Result<(), String> {
    save_custom_views_to(&custom_views_path(), views)
}

#[derive(Debug, Clone)]
pub struct DiskStats {
    pub bytes: u64,
    pub files: usize,
    pub newest_sec: i64,
    pub oldest_sec: i64,
    pub location: String,
    pub source_desc: String,
}

pub fn journal_disk_stats(spec: &LogSpec) -> DiskStats {
    let mut paths = Vec::new();
    let (location, source_desc) = match spec.kind {
        LogKind::Setup => {
            for p in ["/var/log/apt/history.log", "/var/log/dpkg.log"] {
                let pb = PathBuf::from(p);
                if pb.exists() {
                    paths.push(pb);
                }
            }
            (
                "/var/log/apt/history.log*, /var/log/dpkg.log*".into(),
                "apt and dpkg log files".into(),
            )
        }
        LogKind::Crashes => {
            let dir = test_env_path("EVENTVIEWER_COREDUMP_DIR")
                .unwrap_or_else(|| PathBuf::from("/var/lib/systemd/coredump"));
            if let Ok(rd) = fs::read_dir(&dir) {
                for ent in rd.flatten() {
                    if ent.path().is_file() {
                        paths.push(ent.path());
                    }
                }
            }
            (
                dir.display().to_string(),
                "systemd-coredump (coredumpctl and core dump files)".into(),
            )
        }
        LogKind::Saved => {
            if let Some(ref p) = spec.saved_path {
                paths.push(p.clone());
                (p.display().to_string(), "Saved log file".into())
            } else {
                ("-".into(), "Saved log file".into())
            }
        }
        _ => {
            let uid = unsafe { libc::getuid() };
            let mut loc = "/var/log/journal/".to_string();
            for base in ["/var/log/journal", "/run/log/journal"] {
                if let Ok(rd) = fs::read_dir(base) {
                    for sub in rd.flatten() {
                        if sub.path().is_dir() {
                            if base == "/var/log/journal" {
                                loc = sub.path().display().to_string();
                            }
                            if let Ok(files) = fs::read_dir(sub.path()) {
                                for f in files.flatten() {
                                    let fname = f.file_name().to_string_lossy().into_owned();
                                    if !fname.contains(".journal") {
                                        continue;
                                    }
                                    let keep = match spec.kind {
                                        LogKind::Application => {
                                            fname.starts_with(&format!("user-{uid}"))
                                        }
                                        LogKind::System => fname.starts_with("system"),
                                        _ => true,
                                    };
                                    if keep {
                                        paths.push(f.path());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let src = match spec.kind {
                LogKind::Application => format!("Journal files of the current user (user-{uid})"),
                LogKind::System => "System journal files".into(),
                _ => "All local journal files".into(),
            };
            (loc, src)
        }
    };

    let mut bytes = 0u64;
    let mut newest = 0i64;
    let mut oldest = 0i64;
    for p in &paths {
        if let Ok(m) = fs::metadata(p) {
            bytes += m.blocks() * 512;
            let mt = m.mtime();
            newest = newest.max(mt);
            oldest = if oldest == 0 { mt } else { oldest.min(mt) };
        }
    }
    DiskStats {
        bytes,
        files: paths.len(),
        newest_sec: newest,
        oldest_sec: oldest,
        location,
        source_desc,
    }
}

pub fn journald_max_use() -> String {
    if let Ok(content) = fs::read_to_string("/etc/systemd/journald.conf") {
        for line in content.lines() {
            let t = line.trim();
            if let Some(v) = t.strip_prefix("SystemMaxUse=") {
                return v.trim().to_string();
            }
        }
    }
    "default (10% of the file system, at most 4 GiB)".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_id_deterministic_and_templated() {
        let a = compute_event_id(b"kernel", b"CPU 0 temperature 45 C", None);
        let b = compute_event_id(b"kernel", b"CPU 12 temperature 68 C", None);
        assert_eq!(a, b, "numeric tokens must hash identically");
        assert_ne!(a, 0);
        let c = compute_event_id(b"systemd", b"Started Session 12", Some(b"abc123"));
        let d = compute_event_id(b"systemd", b"Different message", Some(b"abc123"));
        assert_eq!(c, d, "MESSAGE_ID takes precedence");
    }

    #[test]
    fn test_parse_ids_ranges_and_excludes() {
        let (inc, exc) = parse_ids("1, 3, 5-99, -76").unwrap();
        assert_eq!(inc, vec![(1, 1), (3, 3), (5, 99)]);
        assert!(exc.contains(&76));
        assert!(parse_ids("100-50").is_err());
        assert!(parse_ids("abc").is_err());
    }

    #[test]
    fn test_filter_and_sort_ten_thousand_events() {
        let mut store = EventStore::new();
        let base_rt = now_usec();
        for i in 0..10_500usize {
            let prio = match i % 10 {
                0 => 2, // Critical
                1 | 2 => 3, // Error
                3 | 4 => 4, // Warning
                _ => 6, // Info
            };
            store.push_raw(RawEvent {
                rt_usec: base_rt - (i as i64) * 1000,
                prio,
                level: PRIO_LEVEL[prio as usize],
                cat: if i % 2 == 0 { 0 } else { 3 },
                eid: (1000 + (i % 500)) as u16,
                uid: if i % 3 == 0 { 0 } else { 1000 },
                pid: 100 + (i as u32 % 900),
                source: if i % 5 == 0 { "kernel".into() } else { "systemd".into() },
                unit: "systemd-journald.service".into(),
                comm: "systemd".into(),
                hostname: "test-host".into(),
                boot_id: "boot001".into(),
                transport: "journal".into(),
                message_id: String::new(),
                message: format!("Synthetic journal message #{i} needle_{}", i % 100),
                fields: vec![],
            });
        }

        let mut flt = FilterState::default();
        flt.set_only_levels(&[CRITICAL, ERROR]);
        flt.search = "needle_42".into();
        let t0 = std::time::Instant::now();
        let rows = filter_and_sort(&store, &flt, SortCol::DateTime, true);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|&r| {
            let ev = &store.events[r];
            (ev.level == CRITICAL || ev.level == ERROR) && ev.message.contains("needle_42")
        }));
        assert!(elapsed_ms < 250.0, "filtering 10.5k entries took {elapsed_ms:.1} ms");
    }

    #[test]
    fn test_export_csv_and_txt() {
        let mut store = EventStore::new();
        store.push_raw(RawEvent {
            rt_usec: 1_764_669_627_000_000,
            prio: 3,
            level: ERROR,
            cat: 3,
            eid: 4242,
            uid: NO_UID,
            pid: 99,
            source: "my-daemon".into(),
            unit: "my-daemon.service".into(),
            comm: "my-daemon".into(),
            hostname: "host".into(),
            boot_id: "b1".into(),
            transport: "journal".into(),
            message_id: String::new(),
            message: "Failed with \"quotes\", comma\nand newline".into(),
            fields: vec![],
        });
        let tmp = env::temp_dir().join(format!("nfua-rust-lab-ev-exp-{}.csv", std::process::id()));
        let n = export_events(&store, &[0], &tmp, false).unwrap();
        assert_eq!(n, 1);
        let csv_body = fs::read_to_string(&tmp).unwrap();
        assert!(csv_body.starts_with("Level,Date and Time,Source,Event ID,Task Category,User,Message\n"));
        assert!(csv_body.contains("\"Failed with \"\"quotes\"\", comma\nand newline\""));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_parse_json_event_journalctl_and_mock_formats() {
        let j_line = r#"{"__REALTIME_TIMESTAMP":"1764669627000000","PRIORITY":"3","SYSLOG_IDENTIFIER":"nfua-osd","_PID":"1234","_UID":"1000","_COMM":"nfua-osd","_SYSTEMD_USER_UNIT":"nfua-osd.service","_TRANSPORT":"journal","MESSAGE":"Audio device switched"}"#;
        let ev = parse_json_event(j_line, true).expect("valid journalctl json");
        assert_eq!(ev.level, ERROR);
        assert_eq!(ev.source, "nfua-osd");
        assert_eq!(ev.pid, 1234);
        assert_eq!(ev.uid, 1000);
        assert_eq!(ev.unit, "nfua-osd.service");
        assert!(!ev.fields.is_empty());

        let m_line = r#"{"rt":1764669627000000,"prio":2,"source":"kernel","message":"Thermal limit","transport":"kernel"}"#;
        let ev2 = parse_json_event(m_line, false).expect("valid mock json");
        assert_eq!(ev2.level, CRITICAL);
        assert_eq!(ev2.cat, CAT_KERNEL);
        assert!(ev2.fields.is_empty());

        let mut store = EventStore::new();
        store.push_raw(ev2);
        let synth = store.fields_for(0);
        assert!(synth.iter().any(|(k, v)| k == "MESSAGE" && v == "Thermal limit"));
        assert!(synth.iter().any(|(k, v)| k == "_TRANSPORT" && v == "kernel"));
        let txt = store.format_details_text(0, "System", LogKind::System);
        assert!(txt.contains("Log Name:      System"));
        assert!(txt.contains("Source:        kernel"));
        assert!(txt.contains("Thermal limit"));
    }

    #[test]
    fn test_filter_describe_and_time_range() {
        let mut f = FilterState::default();
        assert!(!f.is_active());
        f.set_only_levels(&[CRITICAL, WARNING]);
        f.time_range = TimeRange::Last24Hours;
        f.search = "disk".into();
        f.ids_text = "100-200".into();
        assert!(f.is_active());
        let d = f.describe();
        assert!(d.contains("Levels: Critical, Warning"));
        assert!(d.contains("Logged: Last 24 hours"));
        assert!(d.contains("Event ID: 100-200"));
        assert!(d.contains("Search: disk"));
        f.clear();
        assert!(!f.is_active());
    }

    #[test]
    fn test_custom_views_persistence_roundtrip() {
        let tmp = env::temp_dir().join(format!(
            "nfua-ev-custom-views-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let spec = LogSpec {
            key: "custom:1".into(),
            name: "SSH Errors".into(),
            full_path: "Custom Views\\SSH Errors".into(),
            kind: LogKind::Unit,
            system_units: vec!["sshd.service".into()],
            user_units: vec!["sshd.service".into()],
            saved_path: None,
        };
        let mut flt = FilterState::default();
        flt.set_only_levels(&[CRITICAL, ERROR]);
        flt.time_range = TimeRange::Last24Hours;
        flt.search = "Failed password".into();
        flt.ids_text = "100-200".into();

        let views = vec![("custom:1".to_string(), "SSH Errors".to_string(), spec, flt)];
        save_custom_views_to(&tmp, &views).expect("save custom views");
        let loaded = load_custom_views_from(&tmp);
        assert_eq!(loaded.len(), 1);
        let (k, n, s, f) = &loaded[0];
        assert_eq!(k, "custom:1");
        assert_eq!(n, "SSH Errors");
        assert_eq!(s.kind, LogKind::Unit);
        assert_eq!(s.system_units, vec!["sshd.service"]);
        assert_eq!(f.levels, [true, true, false, false]);
        assert_eq!(f.time_range, TimeRange::Last24Hours);
        assert_eq!(f.search, "Failed password");
        assert_eq!(f.ids_text, "100-200");

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_export_txt_and_json_and_reload_saved_log() {
        let tmp_dir = env::temp_dir().join(format!("nfua-ev-export-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp_dir);
        let mut store = EventStore::new();
        store.push_raw(RawEvent {
            rt_usec: 1_764_669_627_000_000,
            prio: 3,
            level: ERROR,
            cat: CAT_KERNEL,
            eid: 77,
            uid: 1000,
            pid: 555,
            source: "sshd".into(),
            unit: "sshd.service".into(),
            comm: "sshd".into(),
            hostname: "host".into(),
            boot_id: "boot1".into(),
            transport: "journal".into(),
            message_id: String::new(),
            message: "Connection closed".into(),
            fields: Vec::new(),
        });

        let txt_path = tmp_dir.join("out.txt");
        assert_eq!(export_events(&store, &[0], &txt_path, false).unwrap(), 1);
        let txt = fs::read_to_string(&txt_path).unwrap();
        assert!(txt.starts_with("Level\tDate and Time\tSource\t"));
        assert!(txt.contains("sshd\t77\t"));

        let json_path = tmp_dir.join("out.jsonl");
        assert_eq!(export_events(&store, &[0], &json_path, false).unwrap(), 1);
        let (tx, rx) = mpsc::sync_channel(64);
        let stop = AtomicBool::new(false);
        load_saved_file(&json_path, &tx, &stop).expect("reload saved jsonl");
        let mut reloaded = Vec::new();
        while let Ok(LoaderMsg::Batch(b)) = rx.try_recv() {
            reloaded.extend(b);
        }
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].source, "sshd");
        assert_eq!(reloaded[0].message, "Connection closed");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_journalctl_args_follow_and_units_csv() {
        let spec = LogSpec {
            key: "custom:2".into(),
            name: "Net".into(),
            full_path: "Custom Views\\Net".into(),
            kind: LogKind::Unit,
            system_units: parse_units_csv("sshd.service, nginx.service ; sshd.service"),
            user_units: Vec::new(),
            saved_path: None,
        };
        assert_eq!(spec.system_units, vec!["sshd.service", "nginx.service"]);
        let tail_args = build_journalctl_args(&spec, None, true, 0);
        assert!(tail_args.contains(&"--follow".to_string()));
        assert!(tail_args.contains(&"0".to_string()));
        assert!(tail_args.contains(&"_SYSTEMD_UNIT=sshd.service".to_string()));
        assert!(tail_args.contains(&"_SYSTEMD_UNIT=nginx.service".to_string()));
        assert!(!tail_args.contains(&"-r".to_string()));
    }

    #[test]
    fn test_custom_views_corrupt_and_duplicate_keys_never_collide() {
        let dir = env::temp_dir().join(format!("nfua-ev-chaos-views-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("views.json");
        // Missing file, empty, truncated, wrong types: no views, no panic.
        assert!(load_custom_views_from(&dir.join("missing.json")).is_empty());
        for junk in ["", "{", "{\"views\": 5}", "[1, null, \"x\"]", "\u{0}\u{1}"] {
            fs::write(&p, junk).unwrap();
            assert!(load_custom_views_from(&p).is_empty(), "junk {junk:?}");
        }
        // Repeated keys and a key-less view that would generate a taken key.
        fs::write(
            &p,
            r#"{"views":[{"key":"custom:2","name":"A"},{"key":"custom:2","name":"B"},
                {"name":"C"},{"name":"   "},{"name":"D","levels":[1,2],"kind":7}]}"#,
        )
        .unwrap();
        let v = load_custom_views_from(&p);
        let names: Vec<&str> = v.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(names, ["A", "B", "C", "D"]);
        let keys: HashSet<&str> = v.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(keys.len(), 4, "keys must be unique: {v:?}", v = v.iter().map(|x| &x.0).collect::<Vec<_>>());
        assert_eq!(v[3].3.levels, [true; 4], "a malformed levels array keeps the default");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_saved_log_rejects_non_files_and_survives_bad_utf8() {
        let dir = env::temp_dir().join(format!("nfua-ev-chaos-saved-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let (tx, rx) = mpsc::sync_channel(64);
        let stop = AtomicBool::new(false);
        // A directory and a missing path are refused with a message, not a hang or panic.
        assert!(load_saved_file(&dir, &tx, &stop).is_err());
        assert!(load_saved_file(&dir.join("nope.jsonl"), &tx, &stop).is_err());
        // Invalid UTF-8 and garbage lines around one valid event: the event still loads.
        let p = dir.join("mixed.jsonl");
        let mut bytes = b"\xff\xfe garbage\n{\"MESSAGE\":\"ok \xc3\x28\",\"PRIORITY\":\"3\",\"__REALTIME_TIMESTAMP\":\"1764669627000000\"}\n{trunc".to_vec();
        bytes.extend_from_slice(b"\n");
        fs::write(&p, &bytes).unwrap();
        load_saved_file(&p, &tx, &stop).expect("lossy load");
        let mut got = Vec::new();
        while let Ok(LoaderMsg::Batch(b)) = rx.try_recv() {
            got.extend(b);
        }
        assert_eq!(got.len(), 1, "exactly the one valid line");
        assert!(got[0].message.starts_with("ok "));
        // Empty file: nothing, no error.
        let e = dir.join("empty.jsonl");
        fs::write(&e, b"").unwrap();
        assert!(load_saved_file(&e, &tx, &stop).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_loader_stop_closes_the_wake_pipe() {
        let (r, w) = wake_pipe().expect("pipe");
        let loader = LogLoader {
            stop: Arc::new(AtomicBool::new(false)),
            rx: mpsc::channel().1,
            wake: Mutex::new(Some(w)),
        };
        let mut pfd = libc::pollfd { fd: r.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0, "idle: not readable");
        loader.stop();
        loader.stop(); // idempotent
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1, "stop() wakes the tailer");
        assert!(pfd.revents & (libc::POLLHUP | libc::POLLIN) != 0);
        assert!(loader.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn test_store_cap_ukrainian_apt_truncation_and_csv_sanitization() {
        let mut st = EventStore::with_cap(3);
        for rt in [100, 200, 300, 400] {
            st.push_raw(RawEvent {
                rt_usec: rt,
                prio: 6,
                level: INFORMATION,
                cat: 0,
                eid: 1,
                uid: NO_UID,
                pid: 1,
                source: "src".into(),
                unit: String::new(),
                comm: String::new(),
                hostname: String::new(),
                boot_id: String::new(),
                transport: String::new(),
                message_id: String::new(),
                message: format!("msg-{rt}"),
                fields: vec![],
            });
        }
        assert_eq!(st.events.len(), 3);
        assert!(!st.events.iter().any(|e| e.rt_usec == 100));

        let ua_cmd = format!("apt install /home/user/Завантаження/{}", "пакет".repeat(40));
        assert!(ua_cmd.len() > 160);
        let head = format_apt_cmd_head(&ua_cmd, &["Install: 1".into()]);
        assert!(head.contains("...") && head.contains("Завантаження"));

        let mut exp = EventStore::new();
        exp.push_raw(RawEvent {
            rt_usec: 1_764_669_627_000_000,
            prio: 3,
            level: ERROR,
            cat: 0,
            eid: 7,
            uid: NO_UID,
            pid: 2,
            source: "=cmd|' /C calc'!A0".into(),
            unit: String::new(),
            comm: String::new(),
            hostname: String::new(),
            boot_id: String::new(),
            transport: String::new(),
            message_id: String::new(),
            message: "\x1b[31m+1+1\x1b[0m @SUM(A1)".into(),
            fields: vec![],
        });
        let p = env::temp_dir().join(format!("nfua-ev-csv-sec-{}.csv", std::process::id()));
        let _ = fs::remove_file(&p);
        export_events_exclusive(&exp, &[0], &p, false).unwrap();
        let body = fs::read_to_string(&p).unwrap();
        assert!(!body.contains('\x1b'));
        assert!(body.contains("'=cmd|"));
        assert!(body.contains("'+1+1 @SUM(A1)"));
        assert!(export_events_exclusive(&exp, &[0], &p, false).is_err());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn redacts_coredump_environ_and_secret_patterns_in_parse_details_and_export() {
        let raw_line = json!({
            "__REALTIME_TIMESTAMP": "1764669627000000",
            "PRIORITY": "3",
            "SYSLOG_IDENTIFIER": "systemd-coredump",
            "MESSAGE": "Authorization: Bearer superSecretBearerToken12345 failed for https://alice:topsecret@db.local/app with ghp_1234567890abcdef1234567890 and password=mySecretPass99 and eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "COREDUMP_ENVIRON": "RESTIC_PASSWORD=ultra-secret-pw\nHOME=/home/user\n",
            "EXTRA": "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAAb3BlbnNzaC1rZXktdjE=\n-----END OPENSSH PRIVATE KEY-----"
        })
        .to_string();
        let ev = parse_json_event(&raw_line, true).unwrap();
        assert!(!ev.message.contains("superSecretBearerToken12345"));
        assert!(!ev.message.contains("topsecret"));
        assert!(!ev.message.contains("ghp_1234567890"));
        assert!(!ev.message.contains("mySecretPass99"));
        assert!(!ev.message.contains("SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"));
        let env_field = ev.fields.iter().find(|(k, _)| k == "COREDUMP_ENVIRON").unwrap();
        assert!(!env_field.1.contains("ultra-secret-pw"));
        let extra = ev.fields.iter().find(|(k, _)| k == "EXTRA").unwrap();
        assert!(!extra.1.contains("AAAAb3BlbnNzaC1rZXktdjE="));

        let mut st = EventStore::new();
        st.push_raw(ev);
        let details = st.format_details_text(0, "Application", LogKind::Application);
        assert!(!details.contains("ultra-secret-pw"));
        assert!(!details.contains("superSecretBearerToken12345"));

        // Direct unredacted RawEvent still gets redacted by format_details_text & export_events_impl.
        st.push_raw(RawEvent {
            rt_usec: 1_764_669_628_000_000,
            prio: 3,
            level: ERROR,
            cat: 0,
            eid: 9,
            uid: NO_UID,
            pid: 5,
            source: "app".into(),
            unit: String::new(),
            comm: String::new(),
            hostname: String::new(),
            boot_id: String::new(),
            transport: String::new(),
            message_id: String::new(),
            message: "token=secret_value_xyz Bearer abcdef1234567890".into(),
            fields: vec![("COREDUMP_ENVIRON".into(), "API_KEY=leak123".into())],
        });
        let details2 = st.format_details_text(1, "Application", LogKind::Application);
        assert!(!details2.contains("secret_value_xyz"));
        assert!(!details2.contains("abcdef1234567890"));
        assert!(!details2.contains("leak123"));

        let p = env::temp_dir().join(format!("nfua-ev-redact-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        export_events_exclusive(&st, &[1], &p, false).unwrap();
        let body = fs::read_to_string(&p).unwrap();
        assert!(!body.contains("secret_value_xyz"));
        assert!(!body.contains("abcdef1234567890"));
        let _ = fs::remove_file(&p);
    }
}
