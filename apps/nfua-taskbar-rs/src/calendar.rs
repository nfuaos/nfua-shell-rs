//! Native Rust iCalendar (`.ics`) feed store, RFC 5545 parser, recurrence engine, and modal
//! calendar manager for `nfua-taskbar-rs` (1:1 compatible with `nfua-taskbar/cal.py` and `ics.py`).
//!
//! Privacy invariant:
//! - Private iCal URLs live ONLY in `~/.config/nfua/taskbar/calendars.json` (mode `0600`).
//! - URLs are NEVER written to `config.json`, `--status`, or stdout/stderr logs.
//! - Cache files live in `~/.cache/nfua/taskbar/calendar-<sha256[:20]>.ics` (mode `0600`).
//! - In dry-run / test mode (`is_dryrun()`), network fetches (`curl`) and external browsers are
//!   NEVER spawned.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::window_geom;
use nfua_common_rs::xkb::{self, CoreKeymap};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::config::{config_dir, is_dryrun};
use crate::glyphs::{draw_text_centered_hv, draw_text_centered_v, Rgb};
use crate::palette::parse_hex_color;

/// Default feed color palette matching Python `cal.py`.
pub const FEED_COLORS: &[&str] = &[
    "#3a96dd", "#e8a33d", "#6cc24a", "#d86bd0", "#e0605a", "#4ac2b8",
];

const DEFAULT_FEED_RGB: Rgb = (0x3a, 0x96, 0xdd);
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_RRULE_STEPS: usize = 40_000;
const REFRESH_MIN_INTERVAL_SECS: u64 = 600;
const WEB_CALENDAR_SETTINGS_URL: &str = "https://calendar.google.com/calendar/u/0/r/settings";

const XK_BACKSPACE: u32 = 0xff08;
const XK_KP_ENTER: u32 = 0xff8d;

// ---------------------------------------------------------------------------
// Paths & URL Validation
// ---------------------------------------------------------------------------

pub fn feeds_path() -> PathBuf {
    config_dir().join("calendars.json")
}

pub fn cache_dir() -> PathBuf {
    if let Ok(d) = env::var("NFUA_TASKBAR_CACHE_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    paths::xdg_base(XdgKind::Cache).join("nfua").join("taskbar")
}

pub fn clean_url(raw: &str) -> Option<String> {
    let mut url = raw.trim().to_string();
    if url.is_empty() || url.len() > 2000 {
        return None;
    }
    if url
        .chars()
        .any(|ch| ch.is_whitespace() || (ch as u32) < 33 || (ch as u32) == 127)
    {
        return None;
    }
    if let Some(rest) = url
        .get(..9)
        .filter(|p| p.eq_ignore_ascii_case("webcal://"))
        .and_then(|_| url.get(9..))
    {
        url = format!("https://{rest}");
    } else if url.starts_with('/') {
        url = format!("file://{url}");
    }
    let (scheme, _) = url.split_once(':')?;
    match scheme.to_ascii_lowercase().as_str() {
        "https" | "http" | "file" => Some(url),
        _ => None,
    }
}

/// Safe non-secret label for displaying a feed's source host in the UI (never reveals secret path).
pub fn safe_feed_host(url: &str) -> String {
    if url.starts_with("file://") {
        return "Local .ics file".to_string();
    }
    if let Some((_, rest)) = url.split_once("://") {
        let host = rest.split('/').next().unwrap_or("").trim();
        if !host.is_empty() {
            return host.to_string();
        }
    }
    "Private iCal feed".to_string()
}

// ---------------------------------------------------------------------------
// Minimal FIPS 180-4 SHA-256 (exact parity with cal.py cache filenames)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(out, "{word:08x}");
    }
    out
}

pub fn feed_hash20(url: &str) -> String {
    sha256_hex(url.as_bytes())[..20].to_string()
}

pub fn cache_path_for(dir: &Path, url: &str) -> PathBuf {
    dir.join(format!("calendar-{}.ics", feed_hash20(url)))
}

// ---------------------------------------------------------------------------
// calendars.json Persistence (0600, atomic, Python cal.py compatible)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarFeed {
    pub name: String,
    pub url: String,
    pub color: String,
}

impl CalendarFeed {
    pub fn rgb(&self) -> Rgb {
        parse_hex_color(&self.color).unwrap_or(DEFAULT_FEED_RGB)
    }
}

fn default_color_hex(idx: usize) -> String {
    FEED_COLORS[idx % FEED_COLORS.len()].to_string()
}

fn sanitize_color(raw: Option<&str>, idx: usize) -> String {
    if let Some(s) = raw {
        if let Some((r, g, b)) = parse_hex_color(s) {
            return format!("#{r:02x}{g:02x}{b:02x}");
        }
    }
    default_color_hex(idx)
}

fn parse_feed_items(items: &[Value], meta: Option<&Map<String, Value>>) -> Vec<CalendarFeed> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let (raw_url, obj_name, obj_color) = match item {
            Value::String(s) => (s.as_str(), None, None),
            Value::Object(map) => {
                let u = map.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let n = map.get("name").and_then(|v| v.as_str());
                let c = map.get("color").and_then(|v| v.as_str());
                (u, n, c)
            }
            _ => continue,
        };
        let Some(url) = clean_url(raw_url) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let idx = out.len();
        let h20 = feed_hash20(&url);
        let meta_obj = meta.and_then(|m| m.get(&h20)).and_then(|v| v.as_object());
        let name = obj_name
            .or_else(|| meta_obj.and_then(|m| m.get("name")).and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .chars()
            .take(80)
            .collect::<String>();
        let color = sanitize_color(
            obj_color.or_else(|| {
                meta_obj
                    .and_then(|m| m.get("color"))
                    .and_then(|v| v.as_str())
            }),
            idx,
        );
        out.push(CalendarFeed { name, url, color });
    }
    out
}

/// Read feeds from `calendars.json`, accepting Python `cal.py`'s `{"feeds": ["url", ...]}`
/// (with optional `"meta"` map), rich `{"feeds": [{"name", "url", "color"}]}`, or bare JSON array.
pub fn read_feeds_from(path: &Path) -> Vec<CalendarFeed> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    match val {
        Value::Object(ref map) => {
            let Some(Value::Array(arr)) = map.get("feeds") else {
                return Vec::new();
            };
            let meta = map.get("meta").and_then(|v| v.as_object());
            parse_feed_items(arr, meta)
        }
        Value::Array(ref arr) => parse_feed_items(arr, None),
        _ => Vec::new(),
    }
}

/// Atomically write `calendars.json` with strict `0600` permissions.
/// Keeps `"feeds"` as an array of URL strings so Python `cal.py` remains 100% compatible,
/// and stores custom display names & colors under `"meta"` keyed by the 20-char SHA-256 hash.
pub fn write_feeds_to(path: &Path, feeds: &[CalendarFeed]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut urls = Vec::new();
    let mut meta = Map::new();
    let mut seen = HashSet::new();
    for f in feeds {
        let Some(url) = clean_url(&f.url) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let idx = urls.len();
        let name = f.name.trim().chars().take(80).collect::<String>();
        let color = sanitize_color(Some(&f.color), idx);
        let def_color = default_color_hex(idx);
        if !name.is_empty() || color != def_color {
            let mut entry = Map::new();
            if !name.is_empty() {
                entry.insert("name".into(), json!(name));
            }
            entry.insert("color".into(), json!(color));
            meta.insert(feed_hash20(&url), Value::Object(entry));
        }
        urls.push(Value::String(url));
    }

    let mut root = Map::new();
    root.insert("feeds".into(), Value::Array(urls));
    if !meta.is_empty() {
        root.insert("meta".into(), Value::Object(meta));
    }

    let mut body = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    body.push('\n');

    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(body.as_bytes())?;
        f.flush()?;
    }
    fs::rename(&tmp, path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn write_cache_atomic(dir: &Path, url: &str, bytes: &[u8]) -> io::Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let dst = cache_path_for(dir, url);
    let tmp = dst.with_extension(format!("ics.{}.tmp", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)?;
        f.flush()?;
    }
    fs::rename(&tmp, &dst)?;
    let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn read_capped(path: &Path) -> io::Result<Vec<u8>> {
    let f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take((MAX_BYTES + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "calendar file is too large",
        ));
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Civil Date / Time Math + UTC -> Local Conversion via libc::localtime_r
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NaiveDateTime {
    pub year: i32,
    pub month: i32,  // 1..=12
    pub day: i32,    // 1..=31
    pub hour: i32,   // 0..=23
    pub minute: i32, // 0..=59
    pub second: i32, // 0..=59
}

impl NaiveDateTime {
    pub const fn new(year: i32, month: i32, day: i32, hour: i32, minute: i32, second: i32) -> Self {
        Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    pub const fn from_ymd(year: i32, month: i32, day: i32) -> Self {
        Self::new(year, month, day, 0, 0, 0)
    }

    pub const fn ymd(self) -> (i32, i32, i32) {
        (self.year, self.month, self.day)
    }

    pub fn to_epoch_secs(self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400
            + i64::from(self.hour) * 3_600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    pub fn from_epoch_secs(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400) as i32;
        let (year, month, day) = civil_from_days(days);
        let hour = rem / 3_600;
        let minute = (rem % 3_600) / 60;
        let second = rem % 60;
        Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    pub fn add_seconds(self, delta: i64) -> Self {
        Self::from_epoch_secs(self.to_epoch_secs().saturating_add(delta))
    }
}

pub fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

pub fn days_in_month(y: i32, m: i32) -> i32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Howard Hinnant's civil-to-days algorithm (1970-01-01 == 0).
pub fn days_from_civil(y: i32, m: i32, d: i32) -> i64 {
    let y = i64::from(y) - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let mp = i64::from(m) + if m > 2 { -3 } else { 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (0 == 1970-01-01).
pub fn civil_from_days(z: i64) -> (i32, i32, i32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as i32, d as i32)
}

/// Monday = 0 .. Sunday = 6 (1970-01-01 was Thursday = 3).
pub fn weekday_mon0(y: i32, m: i32, d: i32) -> u8 {
    (days_from_civil(y, m, d) + 3).rem_euclid(7) as u8
}

pub fn add_days_ymd(ymd: (i32, i32, i32), delta: i64) -> (i32, i32, i32) {
    civil_from_days(days_from_civil(ymd.0, ymd.1, ymd.2) + delta)
}

/// Convert a UTC `NaiveDateTime` into local wall-clock time via `libc::localtime_r`.
pub fn utc_to_local(dt: NaiveDateTime) -> NaiveDateTime {
    let ts = dt.to_epoch_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&ts, &mut tm) };
    if ptr.is_null() {
        return dt;
    }
    NaiveDateTime {
        year: tm.tm_year + 1900,
        month: tm.tm_mon + 1,
        day: tm.tm_mday,
        hour: tm.tm_hour,
        minute: tm.tm_min,
        second: tm.tm_sec,
    }
}

// ---------------------------------------------------------------------------
// Native RFC 5545 .ics Parser & Recurrence Expander
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RRule {
    pub freq: Freq,
    pub interval: u32,
    pub count: Option<u32>,
    pub until: Option<NaiveDateTime>,
    pub until_is_utc: bool,
    pub byday: Vec<(i32, u8)>, // (nth: 0=any, 1..5, -1..-5; weekday: 0=MO..6=SU)
    pub bymonthday: Vec<i32>,
    pub bymonth: Vec<i32>,
}

#[derive(Debug, Clone)]
pub struct CalEvent {
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub cal: String,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub all_day: bool,
    pub is_utc: bool,
    pub rrule: Option<RRule>,
    pub exdates: Vec<NaiveDateTime>,
    pub exdate_days: HashSet<(i32, i32, i32)>,
    pub recurrence_id: Option<NaiveDateTime>,
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalOccurrence {
    pub title: String,
    pub location: String,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub all_day: bool,
    pub color: Rgb,
    #[allow(dead_code)]
    pub cal: String,
}

fn unfold_ics(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            if matches!(chars.peek(), Some(&' ') | Some(&'\t')) {
                chars.next();
            } else {
                out.push('\n');
            }
        } else if ch == '\n' {
            if matches!(chars.peek(), Some(&' ') | Some(&'\t')) {
                chars.next();
            } else {
                out.push('\n');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unescape_ics_text(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut chars = val.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn split_content_line(line: &str) -> Option<(String, HashMap<String, String>, &str)> {
    let mut quoted = false;
    let mut colon_idx = None;
    for (i, ch) in line.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch == ':' && !quoted {
            colon_idx = Some(i);
            break;
        }
    }
    let idx = colon_idx?;
    let head = &line[..idx];
    let value = &line[idx + 1..];

    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut q = false;
    for (i, ch) in head.char_indices() {
        if ch == '"' {
            q = !q;
        } else if ch == ';' && !q {
            parts.push(&head[start..i]);
            start = i + 1;
        }
    }
    parts.push(&head[start..]);

    let name = parts.first()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let mut params = HashMap::new();
    for p in &parts[1..] {
        if let Some((k, v)) = p.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim().trim_matches('"').to_string();
            params.insert(key, val);
        }
    }
    Some((name, params, value))
}

fn parse_ics_when(
    value: &str,
    params: &HashMap<String, String>,
) -> Option<(NaiveDateTime, bool, bool)> {
    let s = value.trim();
    if s.len() < 8 {
        return None;
    }
    let y: i32 = s.get(0..4)?.parse().ok()?;
    let mo: i32 = s.get(4..6)?.parse().ok()?;
    let d: i32 = s.get(6..8)?.parse().ok()?;
    if !(1..=9999).contains(&y) || !(1..=12).contains(&mo) || !(1..=days_in_month(y, mo)).contains(&d)
    {
        return None;
    }

    let force_date = params
        .get("VALUE")
        .is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    if s.len() == 8 || force_date {
        return Some((NaiveDateTime::from_ymd(y, mo, d), true, false));
    }

    let rest = s.get(8..)?;
    if !rest.starts_with('T') && !rest.starts_with('t') {
        return None;
    }
    let tpart = &rest[1..];
    let is_z = tpart.ends_with('Z') || tpart.ends_with('z');
    let digits = if is_z {
        &tpart[..tpart.len() - 1]
    } else {
        tpart
    };
    let h: i32 = digits.get(0..2)?.parse().ok()?;
    let mi: i32 = digits.get(2..4)?.parse().ok()?;
    let sec: i32 = if digits.len() >= 6 {
        digits.get(4..6)?.parse().ok()?
    } else {
        0
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&sec) {
        return None;
    }
    let tz_is_utc = is_z
        || params.get("TZID").is_some_and(|tz| {
            tz.eq_ignore_ascii_case("UTC")
                || tz.eq_ignore_ascii_case("Etc/UTC")
                || tz.eq_ignore_ascii_case("GMT")
        });
    Some((NaiveDateTime::new(y, mo, d, h, mi, sec.min(59)), false, tz_is_utc))
}

fn parse_ics_duration_secs(value: &str) -> i64 {
    let s = value.trim();
    let (neg, mut rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let Some(r) = rest.strip_prefix('P').or_else(|| rest.strip_prefix('p')) else {
        return 0;
    };
    rest = r;
    let mut in_time = false;
    let mut total: i64 = 0;
    let mut num: i64 = 0;
    let mut has_num = false;
    for ch in rest.chars() {
        if ch.is_ascii_digit() {
            num = num.saturating_mul(10).saturating_add(i64::from(ch as u8 - b'0'));
            has_num = true;
        } else {
            let c = ch.to_ascii_uppercase();
            if c == 'T' {
                in_time = true;
            } else if has_num {
                match (in_time, c) {
                    (false, 'W') => total = total.saturating_add(num.saturating_mul(7 * 86_400)),
                    (false, 'D') => total = total.saturating_add(num.saturating_mul(86_400)),
                    (true, 'H') => total = total.saturating_add(num.saturating_mul(3_600)),
                    (true, 'M') => total = total.saturating_add(num.saturating_mul(60)),
                    (true, 'S') => total = total.saturating_add(num),
                    _ => {}
                }
            }
            num = 0;
            has_num = false;
        }
    }
    if neg { -total } else { total }
}

fn parse_weekday_token(tok: &str) -> Option<(i32, u8)> {
    let t = tok.trim().to_ascii_uppercase();
    if t.len() < 2 {
        return None;
    }
    let (prefix, code) = t.split_at(t.len() - 2);
    let wd = match code {
        "MO" => 0,
        "TU" => 1,
        "WE" => 2,
        "TH" => 3,
        "FR" => 4,
        "SA" => 5,
        "SU" => 6,
        _ => return None,
    };
    let nth = if prefix.is_empty() {
        0
    } else {
        prefix.parse::<i32>().ok()?
    };
    Some((nth, wd))
}

fn parse_rrule(value: &str) -> Option<RRule> {
    let mut map: HashMap<String, String> = HashMap::new();
    for part in value.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            map.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }
    }
    let freq = match map.get("FREQ")?.to_ascii_uppercase().as_str() {
        "DAILY" => Freq::Daily,
        "WEEKLY" => Freq::Weekly,
        "MONTHLY" => Freq::Monthly,
        "YEARLY" => Freq::Yearly,
        _ => return None,
    };
    let interval = map
        .get("INTERVAL")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let count = map.get("COUNT").and_then(|v| v.parse::<u32>().ok());
    let (until, until_is_utc) = if let Some(u) = map.get("UNTIL") {
        if let Some((dt, allday, is_utc)) = parse_ics_when(u, &HashMap::new()) {
            let eff = if allday {
                NaiveDateTime::new(dt.year, dt.month, dt.day, 23, 59, 59)
            } else {
                dt
            };
            (Some(eff), is_utc)
        } else {
            (None, false)
        }
    } else {
        (None, false)
    };
    let mut byday = Vec::new();
    if let Some(bd) = map.get("BYDAY") {
        for item in bd.split(',') {
            if let Some(pair) = parse_weekday_token(item) {
                byday.push(pair);
            }
        }
    }
    let mut bymonthday = Vec::new();
    if let Some(bmd) = map.get("BYMONTHDAY") {
        for item in bmd.split(',') {
            if let Ok(d) = item.trim().parse::<i32>() {
                if d != 0 {
                    bymonthday.push(d);
                }
            }
        }
    }
    let mut bymonth = Vec::new();
    if let Some(bm) = map.get("BYMONTH") {
        for item in bm.split(',') {
            if let Ok(m) = item.trim().parse::<i32>() {
                if (1..=12).contains(&m) {
                    bymonth.push(m);
                }
            }
        }
    }
    Some(RRule {
        freq,
        interval,
        count,
        until,
        until_is_utc,
        byday,
        bymonthday,
        bymonth,
    })
}

struct RawEvent {
    props: HashMap<String, (HashMap<String, String>, String)>,
    exdates: Vec<(HashMap<String, String>, String)>,
}

fn finish_event(raw: &RawEvent, cal: &str) -> Option<CalEvent> {
    let (dtstart_params, dtstart_val) = raw.props.get("DTSTART")?;
    let (start, all_day, is_utc) = parse_ics_when(dtstart_val, dtstart_params)?;

    let mut end = if let Some((p, v)) = raw.props.get("DTEND") {
        let (e, _e_allday, e_utc) = parse_ics_when(v, p)?;
        if !all_day && !is_utc && e_utc {
            utc_to_local(e)
        } else {
            e
        }
    } else if let Some((_, v)) = raw.props.get("DURATION") {
        start.add_seconds(parse_ics_duration_secs(v))
    } else if all_day {
        start.add_seconds(86_400)
    } else {
        start
    };

    if end < start {
        end = start;
    }
    if all_day && end == start {
        end = start.add_seconds(86_400);
    }

    let uid = raw
        .props
        .get("UID")
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default();
    let summary_raw = raw
        .props
        .get("SUMMARY")
        .map(|(_, v)| unescape_ics_text(v))
        .unwrap_or_default();
    let summary: String = if summary_raw.is_empty() {
        i18n::tr("(No title)").to_string()
    } else {
        summary_raw.chars().take(300).collect()
    };
    let location: String = raw
        .props
        .get("LOCATION")
        .map(|(_, v)| unescape_ics_text(v).chars().take(300).collect())
        .unwrap_or_default();
    let cancelled = raw
        .props
        .get("STATUS")
        .is_some_and(|(_, v)| v.trim().eq_ignore_ascii_case("CANCELLED"));

    let mut rrule = raw.props.get("RRULE").and_then(|(_, v)| parse_rrule(v));
    if let Some(ref mut r) = rrule {
        if let Some(u) = r.until {
            if !all_day && !is_utc && r.until_is_utc {
                r.until = Some(utc_to_local(u));
            }
        }
    }

    let mut exdates = Vec::new();
    let mut exdate_days = HashSet::new();
    for (params, val) in &raw.exdates {
        for one in val.split(',') {
            if let Some((dt, ex_allday, ex_utc)) = parse_ics_when(one, params) {
                if all_day || ex_allday {
                    exdate_days.insert(dt.ymd());
                } else {
                    let norm = if !is_utc && ex_utc {
                        utc_to_local(dt)
                    } else {
                        dt
                    };
                    exdates.push(norm);
                }
            }
        }
    }

    let recurrence_id = raw.props.get("RECURRENCE-ID").and_then(|(p, v)| {
        let (dt, r_allday, r_utc) = parse_ics_when(v, p)?;
        Some(if r_allday || !r_utc {
            dt
        } else {
            utc_to_local(dt)
        })
    });

    Some(CalEvent {
        uid,
        summary,
        location,
        cal: cal.to_string(),
        start,
        end,
        all_day,
        is_utc,
        rrule,
        exdates,
        exdate_days,
        recurrence_id,
        cancelled,
    })
}

/// Parse RFC 5545 iCalendar text into a list of `CalEvent`s. Malformed entries are skipped.
#[allow(dead_code)]
pub fn parse_ics(text: &str) -> Vec<CalEvent> {
    parse_ics_with_name(text).1
}

/// Parse RFC 5545 iCalendar text, returning `(calendar_name, events)`.
pub fn parse_ics_with_name(text: &str) -> (String, Vec<CalEvent>) {
    let unfolded = unfold_ics(text);
    let mut events = Vec::new();
    let mut cal_name = String::new();
    let mut current: Option<RawEvent> = None;
    let mut depth: usize = 0;

    for line in unfolded.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Some((name, params, value)) = split_content_line(line) else {
            continue;
        };
        if name == "BEGIN" {
            if value.trim().eq_ignore_ascii_case("VEVENT") && current.is_none() {
                current = Some(RawEvent {
                    props: HashMap::new(),
                    exdates: Vec::new(),
                });
                depth = 0;
            } else if current.is_some() {
                depth += 1;
            }
            continue;
        }
        if name == "END" {
            if current.is_some() && depth > 0 {
                depth -= 1;
            } else if current.is_some() && value.trim().eq_ignore_ascii_case("VEVENT") {
                if let Some(raw) = current.take() {
                    if let Some(ev) = finish_event(&raw, &cal_name) {
                        events.push(ev);
                    }
                }
            }
            continue;
        }
        if name == "X-WR-CALNAME" && current.is_none() && cal_name.is_empty() {
            cal_name = unescape_ics_text(value);
            continue;
        }
        let Some(ref mut raw) = current else {
            continue;
        };
        if depth > 0 {
            continue;
        }
        if name == "EXDATE" {
            raw.exdates.push((params, value.to_string()));
        } else {
            raw.props.insert(name, (params, value.to_string()));
        }
    }

    (cal_name, events)
}

fn nth_weekday_days(year: i32, month: i32, nth: i32, wd: u8) -> Vec<i32> {
    let last = days_in_month(year, month);
    let mut days = Vec::new();
    for d in 1..=last {
        if weekday_mon0(year, month, d) == wd {
            days.push(d);
        }
    }
    if nth == 0 {
        return days;
    }
    if nth > 0 {
        days.get((nth - 1) as usize).copied().into_iter().collect()
    } else {
        let rev = (-nth) as usize;
        if rev <= days.len() {
            vec![days[days.len() - rev]]
        } else {
            Vec::new()
        }
    }
}

fn month_candidate_days(year: i32, month: i32, rule: &RRule, start_day: i32) -> Vec<i32> {
    let last = days_in_month(year, month);
    if !rule.byday.is_empty() {
        let mut set = HashSet::new();
        for &(nth, wd) in &rule.byday {
            for d in nth_weekday_days(year, month, nth, wd) {
                set.insert(d);
            }
        }
        if !rule.bymonthday.is_empty() {
            let allowed: HashSet<i32> = rule
                .bymonthday
                .iter()
                .map(|&d| if d > 0 { d } else { last + 1 + d })
                .collect();
            set.retain(|d| allowed.contains(d));
        }
        let mut out: Vec<i32> = set.into_iter().collect();
        out.sort_unstable();
        return out;
    }
    if !rule.bymonthday.is_empty() {
        let mut set = HashSet::new();
        for &d in &rule.bymonthday {
            let resolved = if d > 0 { d } else { last + 1 + d };
            if (1..=last).contains(&resolved) {
                set.insert(resolved);
            }
        }
        let mut out: Vec<i32> = set.into_iter().collect();
        out.sort_unstable();
        return out;
    }
    if start_day <= last {
        vec![start_day]
    } else {
        Vec::new()
    }
}

fn generate_starts(ev: &CalEvent, not_before: NaiveDateTime, not_after: NaiveDateTime) -> Vec<NaiveDateTime> {
    let Some(ref rule) = ev.rrule else {
        return vec![ev.start];
    };
    let s = ev.start;
    let step = i64::from(rule.interval.max(1));
    let mut first: i64 = 0;

    if rule.count.is_none() && not_before > s {
        let gap_days = (days_from_civil(not_before.year, not_before.month, not_before.day)
            - days_from_civil(s.year, s.month, s.day))
        .max(0);
        first = match rule.freq {
            Freq::Daily => gap_days / step,
            Freq::Weekly => gap_days / (7 * step),
            Freq::Monthly => {
                let dm = i64::from((not_before.year - s.year) * 12 + (not_before.month - s.month));
                dm.max(0) / step
            }
            Freq::Yearly => i64::from(not_before.year - s.year).max(0) / step,
        };
        first = (first - 1).max(0);
    }

    let s_days = days_from_civil(s.year, s.month, s.day);
    let week0_days = s_days - i64::from(weekday_mon0(s.year, s.month, s.day));

    let mut out = Vec::new();
    let mut made: u32 = 0;
    let mut cands: Vec<(i32, i32, i32)> = Vec::new();

    for offset in 0..MAX_RRULE_STEPS {
        let n = first + offset as i64;
        let k = n.saturating_mul(step);
        cands.clear();
        let period_ymd: (i32, i32, i32);

        match rule.freq {
            Freq::Daily => {
                let d = civil_from_days(s_days + k);
                period_ymd = d;
                let wd_ok = rule.byday.is_empty()
                    || rule
                        .byday
                        .iter()
                        .any(|&(_, wd)| wd == weekday_mon0(d.0, d.1, d.2));
                let mo_ok = rule.bymonth.is_empty() || rule.bymonth.contains(&d.1);
                if wd_ok && mo_ok {
                    cands.push(d);
                }
            }
            Freq::Weekly => {
                let p_days = week0_days + 7 * k;
                period_ymd = civil_from_days(p_days);
                let mut wds: Vec<u8> = if rule.byday.is_empty() {
                    vec![weekday_mon0(s.year, s.month, s.day)]
                } else {
                    rule.byday.iter().map(|&(_, wd)| wd).collect()
                };
                wds.sort_unstable();
                wds.dedup();
                for wd in wds {
                    cands.push(civil_from_days(p_days + i64::from(wd)));
                }
            }
            Freq::Monthly => {
                let m = i64::from(s.month - 1) + k;
                let y = s.year as i64 + m.div_euclid(12);
                let mo = (m.rem_euclid(12) + 1) as i32;
                if y > 9000 {
                    break;
                }
                let yi = y as i32;
                period_ymd = (yi, mo, 1);
                for d in month_candidate_days(yi, mo, rule, s.day) {
                    cands.push((yi, mo, d));
                }
            }
            Freq::Yearly => {
                let y = i64::from(s.year) + k;
                if y > 9000 {
                    break;
                }
                let yi = y as i32;
                period_ymd = (yi, 1, 1);
                let mut months: Vec<i32> = if rule.bymonth.is_empty() {
                    vec![s.month]
                } else {
                    let mut ms = rule.bymonth.clone();
                    ms.sort_unstable();
                    ms.dedup();
                    ms
                };
                for mo in months.drain(..) {
                    if !rule.byday.is_empty() || !rule.bymonthday.is_empty() {
                        for d in month_candidate_days(yi, mo, rule, s.day) {
                            cands.push((yi, mo, d));
                        }
                    } else if s.day <= days_in_month(yi, mo) {
                        cands.push((yi, mo, s.day));
                    }
                }
            }
        }

        if NaiveDateTime::from_ymd(period_ymd.0, period_ymd.1, period_ymd.2) > not_after {
            break;
        }

        for &(cy, cm, cd) in &cands {
            let cand = NaiveDateTime::new(cy, cm, cd, s.hour, s.minute, s.second);
            if cand < s {
                continue;
            }
            if let Some(u) = rule.until {
                if cand > u {
                    return out;
                }
            }
            if cand > not_after {
                return out;
            }
            if cand >= not_before {
                out.push(cand);
            }
            made += 1;
            if let Some(cnt) = rule.count {
                if made >= cnt {
                    return out;
                }
            }
        }
    }

    out
}

pub fn expand_range_with_color(
    events: &[CalEvent],
    first_ymd: (i32, i32, i32),
    last_ymd: (i32, i32, i32),
    color: Rgb,
    out: &mut HashMap<(i32, i32, i32), Vec<CalOccurrence>>,
) {
    let lo = NaiveDateTime::from_ymd(first_ymd.0, first_ymd.1, first_ymd.2);
    let hi = NaiveDateTime::new(last_ymd.0, last_ymd.1, last_ymd.2, 23, 59, 59);
    let first_days = days_from_civil(first_ymd.0, first_ymd.1, first_ymd.2);
    let last_days = days_from_civil(last_ymd.0, last_ymd.1, last_ymd.2);

    let mut replaced: HashMap<&str, HashSet<NaiveDateTime>> = HashMap::new();
    for ev in events {
        if let Some(rid) = ev.recurrence_id {
            if !ev.uid.is_empty() {
                replaced.entry(ev.uid.as_str()).or_default().insert(rid);
            }
        }
    }

    for ev in events {
        if ev.cancelled {
            continue;
        }
        let len_secs = (ev.end.to_epoch_secs() - ev.start.to_epoch_secs()).max(0);
        let margin_secs = len_secs.saturating_add(2 * 86_400);
        let nb = lo.add_seconds(-margin_secs);
        let na = hi.add_seconds(margin_secs);
        let skip = if ev.recurrence_id.is_none() && !ev.uid.is_empty() {
            replaced.get(ev.uid.as_str())
        } else {
            None
        };

        for s in generate_starts(ev, nb, na) {
            if ev.all_day {
                if ev.exdate_days.contains(&s.ymd()) {
                    continue;
                }
            } else if ev.exdate_days.contains(&s.ymd()) || ev.exdates.contains(&s) {
                continue;
            }

            let raw_end = s.add_seconds(len_secs);
            let (start, end) = if ev.all_day || !ev.is_utc {
                (s, raw_end)
            } else {
                (utc_to_local(s), utc_to_local(raw_end))
            };

            if skip.is_some_and(|set| set.contains(&start)) {
                continue;
            }
            if end < lo || start > hi {
                continue;
            }

            let start_days = days_from_civil(start.year, start.month, start.day);
            let mut cur_days = start_days.max(first_days);
            while cur_days <= last_days {
                let ymd = civil_from_days(cur_days);
                let day_start = NaiveDateTime::from_ymd(ymd.0, ymd.1, ymd.2);
                if cur_days > start_days && end <= day_start {
                    break;
                }
                out.entry(ymd).or_default().push(CalOccurrence {
                    title: ev.summary.clone(),
                    location: ev.location.clone(),
                    start,
                    end,
                    all_day: ev.all_day,
                    color,
                    cal: ev.cal.clone(),
                });
                cur_days += 1;
            }
        }
    }
}

fn sort_occurrence_map(map: &mut HashMap<(i32, i32, i32), Vec<CalOccurrence>>) {
    for list in map.values_mut() {
        list.sort_by(|a, b| {
            (!a.all_day)
                .cmp(&(!b.all_day))
                .then_with(|| a.start.cmp(&b.start))
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });
    }
}

/// Expand all events falling in `(year, month)` into a map keyed by `(year, month, day)`.
#[allow(dead_code)]
pub fn expand_month(
    events: &[CalEvent],
    year: i32,
    month: i32,
) -> HashMap<(i32, i32, i32), Vec<CalOccurrence>> {
    let mut out = HashMap::new();
    let last_day = days_in_month(year, month);
    expand_range_with_color(
        events,
        (year, month, 1),
        (year, month, last_day),
        DEFAULT_FEED_RGB,
        &mut out,
    );
    sort_occurrence_map(&mut out);
    out
}

// ---------------------------------------------------------------------------
// CalendarStore: Instant Cached Reads + Non-Blocking Background curl Refresh
// ---------------------------------------------------------------------------

struct RefreshResult {
    fetched: HashMap<String, (String, Vec<CalEvent>)>,
    errors: HashMap<String, String>,
}

type YmdTuple = (i32, i32, i32);
type RangeCacheKey = (u64, YmdTuple, YmdTuple);

pub struct CalendarStore {
    feeds: Vec<CalendarFeed>,
    events_by_url: HashMap<String, Vec<CalEvent>>,
    cal_names: HashMap<String, String>,
    errors: HashMap<String, String>,
    last_updated: Option<SystemTime>,
    last_refresh_attempt: Option<Instant>,
    busy: bool,
    rx: Option<Receiver<RefreshResult>>,
    version: u64,
    range_cache_key: Option<RangeCacheKey>,
    range_cache: HashMap<YmdTuple, Vec<CalOccurrence>>,
}

impl CalendarStore {
    /// Load configured feeds + any cached `.ics` files from disk immediately (0 ms flyout open).
    pub fn load() -> Self {
        let feeds = read_feeds_from(&feeds_path());
        let cdir = cache_dir();
        let mut events_by_url = HashMap::new();
        let mut cal_names = HashMap::new();

        for f in &feeds {
            let path = cache_path_for(&cdir, &f.url);
            if let Ok(bytes) = read_capped(&path) {
                let text = String::from_utf8_lossy(&bytes);
                let (cname, evs) = parse_ics_with_name(&text);
                if !cname.is_empty() {
                    cal_names.insert(f.url.clone(), cname);
                }
                events_by_url.insert(f.url.clone(), evs);
            }
        }

        Self {
            feeds,
            events_by_url,
            cal_names,
            errors: HashMap::new(),
            last_updated: None,
            last_refresh_attempt: None,
            busy: false,
            rx: None,
            version: 1,
            range_cache_key: None,
            range_cache: HashMap::new(),
        }
    }

    pub fn feeds(&self) -> &[CalendarFeed] {
        &self.feeds
    }

    pub fn feed_count(&self) -> usize {
        self.feeds.len()
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn display_name_for(&self, idx: usize) -> String {
        let Some(f) = self.feeds.get(idx) else {
            return String::new();
        };
        if !f.name.trim().is_empty() {
            return f.name.clone();
        }
        if let Some(cn) = self.cal_names.get(&f.url) {
            if !cn.is_empty() {
                return cn.clone();
            }
        }
        format!("Calendar {}", idx + 1)
    }

    /// Save updated feed list to `~/.config/nfua/taskbar/calendars.json` (`0600`), purge caches
    /// for removed feeds, and kick off a forced background refresh (unless dry-run).
    pub fn set_feeds(&mut self, next: Vec<CalendarFeed>) -> io::Result<()> {
        let path = feeds_path();
        write_feeds_to(&path, &next)?;
        let saved = read_feeds_from(&path);
        let keep: HashSet<&str> = saved.iter().map(|f| f.url.as_str()).collect();
        let cdir = cache_dir();
        for old in &self.feeds {
            if !keep.contains(old.url.as_str()) {
                self.events_by_url.remove(&old.url);
                self.cal_names.remove(&old.url);
                self.errors.remove(&old.url);
                let _ = fs::remove_file(cache_path_for(&cdir, &old.url));
            }
        }
        self.feeds = saved;
        self.bump_version();
        self.maybe_refresh(true);
        Ok(())
    }

    /// Start a non-blocking background refresh via `curl` (rate-limited to >= 10 min unless
    /// `force == true`). Strictly a no-op in `is_dryrun()` mode.
    pub fn maybe_refresh(&mut self, force: bool) {
        if is_dryrun() || self.busy || self.feeds.is_empty() {
            return;
        }
        if !force {
            if let Some(last) = self.last_refresh_attempt {
                if last.elapsed() < Duration::from_secs(REFRESH_MIN_INTERVAL_SECS) {
                    return;
                }
            }
        }
        let urls: Vec<String> = self.feeds.iter().map(|f| f.url.clone()).collect();
        let cdir = cache_dir();
        let (tx, rx) = mpsc::channel();
        self.busy = true;
        self.last_refresh_attempt = Some(Instant::now());
        self.rx = Some(rx);

        thread::spawn(move || {
            let mut fetched = HashMap::new();
            let mut errors = HashMap::new();

            for url in urls {
                match fetch_one_ics(&url) {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        let head_len = text.len().min(4096);
                        let head = &text[..text.floor_char_boundary(head_len)];
                        if !head.to_ascii_uppercase().contains("BEGIN:VCALENDAR") {
                            errors.insert(url, "Not a valid iCalendar file".to_string());
                            continue;
                        }
                        let (cname, evs) = parse_ics_with_name(&text);
                        let _ = write_cache_atomic(&cdir, &url, &bytes);
                        fetched.insert(url, (cname, evs));
                    }
                    Err(msg) => {
                        errors.insert(url, msg);
                    }
                }
            }

            let _ = tx.send(RefreshResult { fetched, errors });
        });
    }

    /// Non-blocking poll for background refresh completion; returns `true` when new data arrived.
    pub fn poll_refresh(&mut self) -> bool {
        let Some(ref rx) = self.rx else {
            return false;
        };
        match rx.try_recv() {
            Ok(res) => {
                self.rx = None;
                self.busy = false;
                self.last_updated = Some(SystemTime::now());
                let keep: HashSet<String> = self.feeds.iter().map(|f| f.url.clone()).collect();
                for (url, (cname, evs)) in res.fetched {
                    if keep.contains(&url) {
                        self.events_by_url.insert(url.clone(), evs);
                        if !cname.is_empty() {
                            self.cal_names.insert(url.clone(), cname);
                        }
                        self.errors.remove(&url);
                    }
                }
                for (url, err) in res.errors {
                    if keep.contains(&url) {
                        self.errors.insert(url, err);
                    }
                }
                self.bump_version();
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                self.busy = false;
                false
            }
        }
    }

    pub fn status_text(&self) -> String {
        if self.feeds.is_empty() {
            return String::new();
        }
        if self.busy {
            return i18n::tr("Syncing…").to_string();
        }
        for f in &self.feeds {
            if let Some(err) = self.errors.get(&f.url) {
                let has_old = self
                    .events_by_url
                    .get(&f.url)
                    .is_some_and(|v| !v.is_empty());
                return if has_old {
                    let suffix = i18n::tr("Updated (cached)")
                        .split_once(' ')
                        .map_or("(cached)", |(_, s)| s);
                    format!("{err} {suffix}")
                } else {
                    err.clone()
                };
            }
        }
        if let Some(t) = self.last_updated {
            if let Ok(d) = t.duration_since(UNIX_EPOCH) {
                let secs = d.as_secs() as libc::time_t;
                let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::localtime_r(&secs, &mut tm);
                }
                let updated = i18n::tr("Updated (cached)")
                    .split_whitespace()
                    .next()
                    .unwrap_or("Updated");
                return format!("{updated} {:02}:{:02}", tm.tm_hour, tm.tm_min);
            }
        }
        String::new()
    }

    /// Cached occurrence map for any visible calendar range (0 ms on repeated paints).
    pub fn occurrences_between(
        &mut self,
        first_ymd: (i32, i32, i32),
        last_ymd: (i32, i32, i32),
    ) -> &HashMap<(i32, i32, i32), Vec<CalOccurrence>> {
        let key = (self.version, first_ymd, last_ymd);
        if self.range_cache_key != Some(key) {
            let mut out = HashMap::new();
            for feed in &self.feeds {
                if let Some(evs) = self.events_by_url.get(&feed.url) {
                    expand_range_with_color(evs, first_ymd, last_ymd, feed.rgb(), &mut out);
                }
            }
            sort_occurrence_map(&mut out);
            self.range_cache = out;
            self.range_cache_key = Some(key);
        }
        &self.range_cache
    }

    pub fn occurrences_on(&mut self, ymd: (i32, i32, i32)) -> Vec<CalOccurrence> {
        if let Some((_, first, last)) = self.range_cache_key {
            if ymd >= first && ymd <= last {
                return self.range_cache.get(&ymd).cloned().unwrap_or_default();
            }
        }
        let mut out = HashMap::new();
        for feed in &self.feeds {
            if let Some(evs) = self.events_by_url.get(&feed.url) {
                expand_range_with_color(evs, ymd, ymd, feed.rgb(), &mut out);
            }
        }
        sort_occurrence_map(&mut out);
        out.remove(&ymd).unwrap_or_default()
    }

    fn bump_version(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.range_cache_key = None;
        self.range_cache.clear();
    }
}

/// One-line curl config (`-K -`) carrying `url`, quoted per curl's config syntax.
fn curl_config_for_url(url: &str) -> String {
    let mut q = String::with_capacity(url.len() + 10);
    for ch in url.chars() {
        match ch {
            '\\' => q.push_str("\\\\"),
            '"' => q.push_str("\\\""),
            '\n' | '\r' | '\t' => {}
            c => q.push(c),
        }
    }
    format!("url = \"{q}\"\n")
}

fn fetch_one_ics(url: &str) -> Result<Vec<u8>, String> {
    if let Some(local_path) = url.strip_prefix("file://") {
        return read_capped(Path::new(local_path))
            .map_err(|_| i18n::tr("Cannot read local calendar").into());
    }
    // The secret iCal address is a bearer token: hand it to curl through a config on stdin,
    // never in argv (any local user can read `/proc/<pid>/cmdline`).
    let mut child = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "15",
            "--max-filesize",
            "33554432",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "-A",
            "nfua-taskbar-calendar",
            "-K",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "curl unavailable".to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(curl_config_for_url(url).as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|_| "curl unavailable".to_string())?;
    if !out.status.success() {
        return Err(i18n::tr("Can't reach calendar server").to_string());
    }
    if out.stdout.len() > MAX_BYTES {
        return Err(i18n::tr("Calendar file too large").to_string());
    }
    Ok(out.stdout)
}

// ---------------------------------------------------------------------------
// Native Zero-Flicker Modal Dialog: "Calendars" Manager
// ---------------------------------------------------------------------------

pub struct CalendarDialogResult {
    pub saved_feeds: Option<Vec<CalendarFeed>>,
    pub sync_now: bool,
}

#[derive(Clone, Copy)]
struct DlgPal {
    bg: Rgb,
    panel_bg: Rgb,
    input_bg: Rgb,
    border: Rgb,
    fg: Rgb,
    dim: Rgb,
    accent: Rgb,
    on_accent: Rgb,
    btn_bg: Rgb,
    btn_hover: Rgb,
    danger: Rgb,
}

fn dlg_palette(mode: ThemeMode, accent: Rgb) -> DlgPal {
    if mode == ThemeMode::Dark {
        let bg = (0x20, 0x20, 0x20);
        let safe_accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
        DlgPal {
            bg,
            panel_bg: (0x29, 0x29, 0x29),
            input_bg: (0x16, 0x16, 0x16),
            border: (0x4a, 0x4a, 0x4a),
            fg: (0xf4, 0xf4, 0xf4),
            dim: (0xa6, 0xa6, 0xa6),
            accent: safe_accent,
            on_accent: theme::contrast_ink(safe_accent),
            btn_bg: (0x33, 0x33, 0x33),
            btn_hover: (0x44, 0x44, 0x44),
            danger: (0xe0, 0x60, 0x5a),
        }
    } else {
        let bg = (0xf4, 0xf4, 0xf4);
        let safe_accent = theme::ensure_visible_on_bg(accent, bg, 3.5);
        DlgPal {
            bg,
            panel_bg: (0xff, 0xff, 0xff),
            input_bg: (0xff, 0xff, 0xff),
            border: (0xb8, 0xb8, 0xb8),
            fg: (0x14, 0x14, 0x14),
            dim: (0x5c, 0x5c, 0x5c),
            accent: safe_accent,
            on_accent: theme::contrast_ink(safe_accent),
            btn_bg: (0xe6, 0xe6, 0xe6),
            btn_hover: (0xd8, 0xd8, 0xd8),
            danger: (0xc4, 0x2b, 0x1c),
        }
    }
}

#[derive(Default)]
struct DlgHits {
    name_box: [i32; 4],
    url_box: [i32; 4],
    swatches: [[i32; 4]; 6],
    paste_btn: [i32; 4],
    add_btn: [i32; 4],
    row_colors: Vec<[i32; 4]>,
    row_removes: Vec<[i32; 4]>,
    web_btn: [i32; 4],
    sync_btn: [i32; 4],
    cancel_btn: [i32; 4],
    save_btn: [i32; 4],
}

fn rect_hit(r: [i32; 4], x: i32, y: i32) -> bool {
    r[2] > 0 && r[3] > 0 && x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

fn draw_dot_circle(surf: &mut ShmSurface, cx: i32, cy: i32, radius: i32, rgb: Rgb) {
    let r = radius.max(2);
    let r2 = r * r;
    for dy in -r..=r {
        for dx in -r..=r {
            if dx * dx + dy * dy <= r2 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, rgb);
            }
        }
    }
}

/// Printable character typed into the Calendars dialog's Name field: layout-aware through
/// `nfua_common_rs::xkb` (active XKB `group`, AltGr, Caps Lock), so Ukrainian names work.
fn name_field_char(km: &CoreKeymap, level3: u16, keycode: u8, state: u16, group: usize) -> Option<char> {
    let st = (state & !0x6000) | (((group & 0x3) as u16) << 13);
    xkb::keysym_to_char(km.lookup_with_level3(keycode, st, level3))
}

/// Open the crisp native X11 "Calendars" modal dialog where the user can paste an online calendar's
/// secret iCal URL, set a name & color, open the web calendar settings in a browser, remove feeds,
/// or click Sync now.
#[allow(clippy::too_many_arguments)]
pub fn show_calendars_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    engine: &mut Option<TextEngine>,
    scale: f32,
    mode: ThemeMode,
    accent: Rgb,
    store: &CalendarStore,
    on_parent_expose: &mut dyn FnMut(),
) -> CalendarDialogResult {
    if is_dryrun() {
        return CalendarDialogResult {
            saved_feeds: None,
            sync_now: false,
        };
    }
    let _ = i18n::reload_active_locale();

    let eff_scale = scale.max(0.5);
    let log_w = 560;
    let log_h = 468;
    let screen = &conn.setup().roots[screen_num];
    let want_w = ((log_w as f32) * eff_scale).round() as u32;
    let want_h = ((log_h as f32) * eff_scale).round() as u32;
    let want_x = (i32::from(screen.width_in_pixels) - want_w as i32) / 2;
    let want_y = (i32::from(screen.height_in_pixels) - want_h as i32) / 2;
    let (x, y, cw, ch) = window_geom::clamp_client_to_workarea(
        conn, screen_num, want_x, want_y, want_w, want_h, 360, 320,
    );

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let Ok(zfw) = window_geom::create_zero_flicker_window(
        conn,
        screen_num,
        x,
        y,
        cw,
        ch,
        cw,
        ch,
        Some((cw, ch)),
        mask,
    ) else {
        return CalendarDialogResult {
            saved_feeds: None,
            sync_now: false,
        };
    };

    window_geom::set_window_title(conn, zfw.window, i18n::tr("Calendars"));
    window_geom::set_wm_class(conn, zfw.window, "nfua-taskbar-calendar", "nfua-taskbar-calendar");
    if let (Ok(Ok(wt)), Ok(Ok(wd))) = (
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DIALOG")
            .map(|c| c.reply()),
    ) {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            zfw.window,
            wt.atom,
            AtomEnum::ATOM,
            &[wd.atom],
        );
    }

    let mut surf = ShmSurface::new(conn);
    surf.ensure_size(conn, cw, ch);
    let pkeys = PhysicalKeys::from_connection(conn);
    // Layout-aware decoding for the free-text Name field (Ukrainian, AltGr, Caps Lock); the URL
    // field stays on the Latin group-0 keysyms.
    let keymap = CoreKeymap::from_connection(conn);
    let level3 = xkb::level3_mask(conn, &keymap);
    let xkb_state = crate::sysinfo::XkbHandle::open();
    let clipboard = ClipboardManager::new(conn).ok();
    let pal = dlg_palette(mode, accent);

    let mut feeds: Vec<CalendarFeed> = store.feeds().to_vec();
    let cal_names_snapshot: HashMap<String, String> = store
        .feeds()
        .iter()
        .enumerate()
        .map(|(i, f)| (f.url.clone(), store.display_name_for(i)))
        .collect();
    let mut name_buf = String::new();
    let mut url_buf = String::new();
    let mut focus_field: u8 = 1; // 0 = name, 1 = url
    let mut sel_all: bool = false;
    let mut selected_color: usize = feeds.len() % FEED_COLORS.len();
    let mut scroll_off: usize = 0;
    let mut note: String = String::new();
    let mut note_is_err = false;
    let mut hover_id: u16 = 0;
    let mut sync_now = false;
    let mut saved_feeds: Option<Vec<CalendarFeed>> = None;
    let status_hint = store.status_text();

    let mut hits = render_calendars_dialog(
        &mut surf,
        engine,
        eff_scale,
        &pal,
        &feeds,
        &cal_names_snapshot,
        &name_buf,
        &url_buf,
        focus_field,
        sel_all,
        selected_color,
        scroll_off,
        &status_hint,
        &note,
        note_is_err,
        hover_id,
    );

    let _ = conn.map_window(zfw.window);
    let _ = surf.present(conn, zfw.window, zfw.gc, zfw.depth);
    let _ = conn.flush();

    let mut open = true;
    while open {
        let mut dirty = false;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zfw.window && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == parent && e.count == 0 => {
                    on_parent_expose();
                }
                Event::ClientMessage(cm) if cm.window == zfw.window => {
                    if cm.type_ == zfw.wm_protocols
                        && cm.data.as_data32()[0] == zfw.wm_delete_window
                    {
                        open = false;
                    }
                }
                Event::LeaveNotify(ln) if ln.event == zfw.window => {
                    if hover_id != 0 {
                        hover_id = 0;
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == zfw.window => {
                    let mx = i32::from(m.event_x);
                    let my = i32::from(m.event_y);
                    let nh = compute_dlg_hover(&hits, mx, my);
                    if nh != hover_id {
                        hover_id = nh;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == zfw.window => {
                    let mx = i32::from(bp.event_x);
                    let my = i32::from(bp.event_y);
                    if bp.detail == 4 && scroll_off > 0 {
                        scroll_off -= 1;
                        dirty = true;
                    } else if bp.detail == 5 && scroll_off + 4 < feeds.len() {
                        scroll_off += 1;
                        dirty = true;
                    } else if bp.detail == 2 {
                        // Middle-click paste PRIMARY into hovered input field
                        if rect_hit(hits.name_box, mx, my) {
                            focus_field = 0;
                        } else if rect_hit(hits.url_box, mx, my) {
                            focus_field = 1;
                        }
                        if let Some(ref cb) = clipboard {
                            if let Some(clip) =
                                cb.read_text(conn, zfw.window, true, Duration::from_millis(350))
                            {
                                paste_into_field(
                                    focus_field,
                                    &mut name_buf,
                                    &mut url_buf,
                                    &mut sel_all,
                                    &clip,
                                );
                                dirty = true;
                            }
                        }
                    } else if bp.detail == 1 {
                        if rect_hit(hits.name_box, mx, my) {
                            focus_field = 0;
                            sel_all = false;
                            dirty = true;
                        } else if rect_hit(hits.url_box, mx, my) {
                            focus_field = 1;
                            sel_all = false;
                            dirty = true;
                        } else if let Some(ci) =
                            hits.swatches.iter().position(|r| rect_hit(*r, mx, my))
                        {
                            selected_color = ci;
                            dirty = true;
                        } else if rect_hit(hits.paste_btn, mx, my) {
                            focus_field = 1;
                            if let Some(ref cb) = clipboard {
                                if let Some(clip) = cb.read_text(
                                    conn,
                                    zfw.window,
                                    false,
                                    Duration::from_millis(400),
                                ) {
                                    url_buf = clip.trim().replace(['\r', '\n'], "");
                                    sel_all = false;
                                    note.clear();
                                    note_is_err = false;
                                } else {
                                    note = i18n::tr("Clipboard is empty").to_string();
                                    note_is_err = true;
                                }
                            }
                            dirty = true;
                        } else if rect_hit(hits.add_btn, mx, my) {
                            add_feed_from_inputs(
                                &mut feeds,
                                &mut name_buf,
                                &mut url_buf,
                                &mut selected_color,
                                &mut note,
                                &mut note_is_err,
                            );
                            sel_all = false;
                            dirty = true;
                        } else if rect_hit(hits.web_btn, mx, my) {
                            let mut cmd = Command::new("xdg-open");
                            cmd.arg(WEB_CALENDAR_SETTINGS_URL)
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null());
                            let _ = paths::spawn_reaped(&mut cmd);
                        } else if rect_hit(hits.sync_btn, mx, my) {
                            if !url_buf.trim().is_empty() {
                                add_feed_from_inputs(
                                    &mut feeds,
                                    &mut name_buf,
                                    &mut url_buf,
                                    &mut selected_color,
                                    &mut note,
                                    &mut note_is_err,
                                );
                            }
                            saved_feeds = Some(feeds.clone());
                            sync_now = true;
                            open = false;
                        } else if rect_hit(hits.cancel_btn, mx, my) {
                            open = false;
                        } else if rect_hit(hits.save_btn, mx, my) {
                            if !url_buf.trim().is_empty()
                                && !add_feed_from_inputs(
                                    &mut feeds,
                                    &mut name_buf,
                                    &mut url_buf,
                                    &mut selected_color,
                                    &mut note,
                                    &mut note_is_err,
                                )
                            {
                                dirty = true;
                            } else {
                                saved_feeds = Some(feeds.clone());
                                open = false;
                            }
                        } else if let Some(ri) =
                            hits.row_removes.iter().position(|r| rect_hit(*r, mx, my))
                        {
                            let idx = scroll_off + ri;
                            if idx < feeds.len() {
                                feeds.remove(idx);
                                if scroll_off > 0 && scroll_off >= feeds.len() {
                                    scroll_off = feeds.len().saturating_sub(1);
                                }
                                note = i18n::tr("Calendar removed (click Save to apply)").to_string();
                                note_is_err = false;
                                dirty = true;
                            }
                        } else if let Some(ri) =
                            hits.row_colors.iter().position(|r| rect_hit(*r, mx, my))
                        {
                            let idx = scroll_off + ri;
                            if let Some(feed) = feeds.get_mut(idx) {
                                let cur = FEED_COLORS
                                    .iter()
                                    .position(|c| c.eq_ignore_ascii_case(&feed.color))
                                    .unwrap_or(0);
                                feed.color =
                                    FEED_COLORS[(cur + 1) % FEED_COLORS.len()].to_string();
                                dirty = true;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == zfw.window => {
                    let ctrl = (kp.state.bits() & u16::from(KeyButMask::CONTROL)) != 0;
                    let shift = (kp.state.bits() & u16::from(KeyButMask::SHIFT)) != 0;
                    let base = pkeys.group0_keysym(kp.detail);
                    if base == XK_ESCAPE {
                        open = false;
                    } else if base == XK_TAB {
                        focus_field = if focus_field == 0 { 1 } else { 0 };
                        sel_all = false;
                        dirty = true;
                    } else if base == XK_RETURN || base == XK_KP_ENTER {
                        if !url_buf.trim().is_empty() {
                            add_feed_from_inputs(
                                &mut feeds,
                                &mut name_buf,
                                &mut url_buf,
                                &mut selected_color,
                                &mut note,
                                &mut note_is_err,
                            );
                            sel_all = false;
                            dirty = true;
                        } else {
                            saved_feeds = Some(feeds.clone());
                            open = false;
                        }
                    } else if ctrl && (base == b'a' as u32 || base == b'A' as u32) {
                        sel_all = true;
                        dirty = true;
                    } else if ctrl && (base == b'v' as u32 || base == b'V' as u32) {
                        if let Some(ref cb) = clipboard {
                            if let Some(clip) =
                                cb.read_text(conn, zfw.window, false, Duration::from_millis(400))
                            {
                                paste_into_field(
                                    focus_field,
                                    &mut name_buf,
                                    &mut url_buf,
                                    &mut sel_all,
                                    &clip,
                                );
                                note.clear();
                                note_is_err = false;
                                dirty = true;
                            }
                        }
                    } else if base == XK_BACKSPACE || base == XK_DELETE {
                        let buf = if focus_field == 0 {
                            &mut name_buf
                        } else {
                            &mut url_buf
                        };
                        if sel_all {
                            buf.clear();
                            sel_all = false;
                        } else {
                            buf.pop();
                        }
                        dirty = true;
                    } else if matches!(base, XK_LEFT | XK_RIGHT | XK_HOME | XK_END) {
                        sel_all = false;
                        dirty = true;
                    } else if !ctrl {
                        let typed = if focus_field == 0 && !keymap.is_empty() {
                            let group = xkb_state
                                .as_ref()
                                .map(|x| x.active_group())
                                .unwrap_or_else(|| xkb::active_group(kp.state.bits()));
                            name_field_char(&keymap, level3, kp.detail, kp.state.bits(), group)
                        } else {
                            let sym = pkeys.shifted_keysym(kp.detail, shift);
                            (0x20..=0x7e).contains(&sym).then(|| char::from_u32(sym)).flatten()
                        };
                        if let Some(ch) = typed {
                            let (buf, limit) = if focus_field == 0 {
                                (&mut name_buf, 64)
                            } else {
                                (&mut url_buf, 1990)
                            };
                            if sel_all {
                                buf.clear();
                                sel_all = false;
                            }
                            if buf.chars().count() < limit {
                                buf.push(ch);
                            }
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if !open {
            break;
        }
        if dirty {
            hits = render_calendars_dialog(
                &mut surf,
                engine,
                eff_scale,
                &pal,
                &feeds,
                &cal_names_snapshot,
                &name_buf,
                &url_buf,
                focus_field,
                sel_all,
                selected_color,
                scroll_off,
                &status_hint,
                &note,
                note_is_err,
                hover_id,
            );
            let _ = surf.present(conn, zfw.window, zfw.gc, zfw.depth);
            let _ = conn.flush();
        }

        let mut pfd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut pfd, 1, 25);
        }
    }

    let _ = conn.unmap_window(zfw.window);
    surf.release(conn);
    let _ = conn.free_gc(zfw.gc);
    let _ = conn.destroy_window(zfw.window);
    let _ = conn.sync();

    CalendarDialogResult {
        saved_feeds,
        sync_now,
    }
}

fn paste_into_field(
    focus_field: u8,
    name_buf: &mut String,
    url_buf: &mut String,
    sel_all: &mut bool,
    clip: &str,
) {
    let cleaned = clip.trim().replace(['\r', '\n'], "");
    let (buf, limit): (&mut String, usize) = if focus_field == 0 {
        (name_buf, 64)
    } else {
        (url_buf, 1990)
    };
    if *sel_all {
        buf.clear();
        *sel_all = false;
    }
    let rem = limit.saturating_sub(buf.len());
    for ch in cleaned.chars().take(rem) {
        buf.push(ch);
    }
}

fn add_feed_from_inputs(
    feeds: &mut Vec<CalendarFeed>,
    name_buf: &mut String,
    url_buf: &mut String,
    selected_color: &mut usize,
    note: &mut String,
    note_is_err: &mut bool,
) -> bool {
    let Some(cleaned) = clean_url(url_buf) else {
        *note = i18n::tr("Enter a valid https://, http://, or webcal:// iCal URL").to_string();
        *note_is_err = true;
        return false;
    };
    let color = FEED_COLORS[*selected_color % FEED_COLORS.len()].to_string();
    let name = name_buf.trim().chars().take(64).collect::<String>();
    if let Some(existing) = feeds.iter_mut().find(|f| f.url == cleaned) {
        if !name.is_empty() {
            existing.name = name;
        }
        existing.color = color;
        *note = i18n::tr("Updated existing calendar").to_string();
    } else {
        feeds.push(CalendarFeed {
            name,
            url: cleaned,
            color,
        });
        *note = i18n::tr("Calendar added (click Save or Sync now)").to_string();
    }
    *note_is_err = false;
    name_buf.clear();
    url_buf.clear();
    *selected_color = feeds.len() % FEED_COLORS.len();
    true
}

fn compute_dlg_hover(hits: &DlgHits, mx: i32, my: i32) -> u16 {
    if rect_hit(hits.paste_btn, mx, my) {
        1
    } else if rect_hit(hits.add_btn, mx, my) {
        2
    } else if rect_hit(hits.web_btn, mx, my) {
        3
    } else if rect_hit(hits.sync_btn, mx, my) {
        4
    } else if rect_hit(hits.cancel_btn, mx, my) {
        5
    } else if rect_hit(hits.save_btn, mx, my) {
        6
    } else if let Some(i) = hits.row_removes.iter().position(|r| rect_hit(*r, mx, my)) {
        100 + i as u16
    } else {
        0
    }
}

#[allow(clippy::too_many_arguments)]
fn render_calendars_dialog(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    scale: f32,
    pal: &DlgPal,
    feeds: &[CalendarFeed],
    cal_names: &HashMap<String, String>,
    name_buf: &str,
    url_buf: &str,
    focus_field: u8,
    sel_all: bool,
    selected_color: usize,
    scroll_off: usize,
    status_hint: &str,
    note: &str,
    note_is_err: bool,
    hover_id: u16,
) -> DlgHits {
    let mut hits = DlgHits::default();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let p = |l: f32| (l * scale).round() as i32;
    let bdr = p(1.0).max(1);
    let pad = p(18.0);
    let inner_w = w - pad * 2;

    surf.clear(pal.bg);

    let btn_w_for = |eng: &mut Option<TextEngine>, label: &str, min_lp: f32| -> i32 {
        let tw = eng
            .as_mut()
            .map_or(p(min_lp), |e| e.measure_width(label, 11.0, scale, FontRole::UiRegular));
        (tw + p(20.0)).max(p(min_lp))
    };

    // Header + help text
    draw_text_centered_v(
        surf,
        engine,
        pad,
        p(14.0),
        p(24.0),
        w - pad,
        i18n::tr("Online Calendar / iCal Feeds"),
        14.0,
        scale,
        FontRole::UiBold,
        pal.fg,
    );
    draw_text_centered_v(
        surf,
        engine,
        pad,
        p(42.0),
        p(16.0),
        w - pad,
        i18n::tr("In your calendar's web settings, find its private iCal address:"),
        10.5,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );
    draw_text_centered_v(
        surf,
        engine,
        pad,
        p(58.0),
        p(16.0),
        w - pad,
        i18n::tr("copy the \"Secret address in iCal format\" and paste below. Stored privately (0600)."),
        10.5,
        scale,
        FontRole::UiRegular,
        pal.dim,
    );

    // Row 1: Name + Color swatches
    let y_lbl1 = p(84.0);
    let name_w = p(240.0).min(inner_w / 2);
    draw_text_centered_v(
        surf,
        engine,
        pad,
        y_lbl1,
        p(16.0),
        pad + name_w,
        i18n::tr("Display name (optional)"),
        10.5,
        scale,
        FontRole::UiBold,
        pal.fg,
    );
    let col_x = pad + name_w + p(16.0);
    draw_text_centered_v(
        surf,
        engine,
        col_x,
        y_lbl1,
        p(16.0),
        w - pad,
        i18n::tr("Color"),
        10.5,
        scale,
        FontRole::UiBold,
        pal.fg,
    );

    let y_inp1 = p(104.0);
    let inp_h = p(28.0);
    hits.name_box = [pad, y_inp1, name_w, inp_h];
    draw_text_input(
        surf,
        engine,
        hits.name_box,
        name_buf,
        i18n::tr("Work, Personal…"),
        focus_field == 0,
        sel_all && focus_field == 0,
        scale,
        pal,
    );

    let sw_sz = p(22.0);
    let sw_gap = p(10.0);
    for (i, hex) in FEED_COLORS.iter().enumerate() {
        let sx = col_x + (i as i32) * (sw_sz + sw_gap);
        let sy = y_inp1 + (inp_h - sw_sz) / 2;
        hits.swatches[i] = [sx, sy, sw_sz, sw_sz];
        let rgb = parse_hex_color(hex).unwrap_or(DEFAULT_FEED_RGB);
        if i == selected_color {
            surf.stroke_rect(sx - p(2.0), sy - p(2.0), sw_sz + p(4.0), sw_sz + p(4.0), p(2.0).max(2), pal.fg);
        }
        draw_dot_circle(surf, sx + sw_sz / 2, sy + sw_sz / 2, sw_sz / 2 - p(2.0), rgb);
    }

    // Row 2: Secret iCal URL + Paste + Add
    let y_lbl2 = p(142.0);
    draw_text_centered_v(
        surf,
        engine,
        pad,
        y_lbl2,
        p(16.0),
        w - pad,
        i18n::tr("Secret iCal URL (https:// or webcal://)"),
        10.5,
        scale,
        FontRole::UiBold,
        pal.fg,
    );
    let y_inp2 = p(162.0);
    let paste_lbl = i18n::t(MsgKey::Paste);
    let add_lbl = i18n::tr("Add");
    let paste_w = btn_w_for(engine, paste_lbl, 64.0).min(p(112.0));
    let add_w = btn_w_for(engine, add_lbl, 64.0).min(p(112.0));
    let btn_gap = p(6.0);
    let url_w = (inner_w - paste_w - add_w - btn_gap * 2).max(p(140.0));
    hits.url_box = [pad, y_inp2, url_w, inp_h];
    hits.paste_btn = [pad + url_w + btn_gap, y_inp2, paste_w, inp_h];
    hits.add_btn = [hits.paste_btn[0] + paste_w + btn_gap, y_inp2, add_w, inp_h];

    let url_display = tail_for_input(url_buf, 54);
    draw_text_input(
        surf,
        engine,
        hits.url_box,
        &url_display,
        "https://example.com/calendar/ical/.../basic.ics",
        focus_field == 1,
        sel_all && focus_field == 1,
        scale,
        pal,
    );
    draw_dlg_button(surf, engine, hits.paste_btn, paste_lbl, false, hover_id == 1, scale, pal);
    draw_dlg_button(surf, engine, hits.add_btn, add_lbl, true, hover_id == 2, scale, pal);

    // Connected feeds list
    let y_list_hdr = p(204.0);
    let list_hdr = format!("{} ({})", i18n::tr("Calendars"), feeds.len());
    draw_text_centered_v(
        surf,
        engine,
        pad,
        y_list_hdr,
        p(18.0),
        pad + inner_w / 2 + p(40.0),
        &list_hdr,
        11.0,
        scale,
        FontRole::UiBold,
        pal.fg,
    );
    if !status_hint.is_empty() {
        draw_text_centered_v(
            surf,
            engine,
            w - pad - p(180.0),
            y_list_hdr,
            p(18.0),
            w - pad,
            status_hint,
            10.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    }

    let list_y = p(226.0);
    let list_h = p(148.0);
    surf.fill_rect(pad, list_y, inner_w, list_h, pal.panel_bg);
    surf.stroke_rect(pad, list_y, inner_w, list_h, bdr, pal.border);

    if feeds.is_empty() {
        draw_text_centered_hv(
            surf,
            engine,
            pad,
            list_y,
            inner_w,
            list_h,
            i18n::tr("No calendars connected yet. Paste an iCal URL above and click Add."),
            11.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    } else {
        let rm_lbl = i18n::tr("Remove");
        let rm_w = btn_w_for(engine, rm_lbl, 68.0).min(p(120.0));
        let row_h = p(36.0);
        for (vi, feed) in feeds.iter().skip(scroll_off).take(4).enumerate() {
            let ry = list_y + p(2.0) + (vi as i32) * row_h;
            if vi > 0 {
                surf.fill_rect(pad + bdr, ry, inner_w - bdr * 2, bdr, pal.border);
            }
            let dot_r = [pad + p(10.0), ry + p(6.0), p(22.0), p(24.0)];
            draw_dot_circle(
                surf,
                dot_r[0] + dot_r[2] / 2,
                dot_r[1] + dot_r[3] / 2,
                p(6.0),
                feed.rgb(),
            );
            hits.row_colors.push(dot_r);

            let rm_r = [pad + inner_w - rm_w - p(8.0), ry + p(5.0), rm_w, p(26.0)];
            draw_dlg_button(
                surf,
                engine,
                rm_r,
                rm_lbl,
                false,
                hover_id == 100 + vi as u16,
                scale,
                pal,
            );
            hits.row_removes.push(rm_r);

            let label = if !feed.name.trim().is_empty() {
                feed.name.clone()
            } else if let Some(cn) = cal_names.get(&feed.url) {
                cn.clone()
            } else {
                format!("{} {}", i18n::tr("Calendars"), scroll_off + vi + 1)
            };
            let host = safe_feed_host(&feed.url);
            let tx = pad + p(38.0);
            let max_tx = rm_r[0] - p(8.0);
            draw_text_centered_v(
                surf,
                engine,
                tx,
                ry + p(3.0),
                p(16.0),
                max_tx,
                &label,
                11.0,
                scale,
                FontRole::UiBold,
                pal.fg,
            );
            draw_text_centered_v(
                surf,
                engine,
                tx,
                ry + p(19.0),
                p(14.0),
                max_tx,
                &host,
                9.5,
                scale,
                FontRole::UiRegular,
                pal.dim,
            );
        }
    }

    // Inline feedback note
    if !note.is_empty() {
        draw_text_centered_v(
            surf,
            engine,
            pad,
            p(382.0),
            p(18.0),
            w - pad,
            note,
            10.5,
            scale,
            FontRole::UiRegular,
            if note_is_err { pal.danger } else { pal.accent },
        );
    }

    // Footer bar
    let foot_y = h - p(52.0);
    surf.fill_rect(0, foot_y, w, bdr, pal.border);
    let by = foot_y + p(11.0);
    let bh = p(30.0);
    let web_lbl = i18n::tr("Web calendar settings");
    let sync_lbl = i18n::tr("Sync now");
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let save_lbl = i18n::t(MsgKey::Save);
    let save_w = btn_w_for(engine, save_lbl, 74.0).min(p(116.0));
    let cancel_w = btn_w_for(engine, cancel_lbl, 74.0).min(p(116.0));
    let right_reserved = save_w + cancel_w + p(24.0);
    let sync_w = btn_w_for(engine, sync_lbl, 88.0).min(p(140.0));
    let web_max = (inner_w - right_reserved - sync_w - p(16.0)).max(p(140.0));
    let web_w = btn_w_for(engine, web_lbl, 170.0).min(web_max);
    hits.web_btn = [pad, by, web_w, bh];
    hits.sync_btn = [pad + web_w + p(8.0), by, sync_w, bh];
    hits.save_btn = [w - pad - save_w, by, save_w, bh];
    hits.cancel_btn = [hits.save_btn[0] - cancel_w - p(8.0), by, cancel_w, bh];

    draw_dlg_button(
        surf,
        engine,
        hits.web_btn,
        web_lbl,
        false,
        hover_id == 3,
        scale,
        pal,
    );
    draw_dlg_button(
        surf,
        engine,
        hits.sync_btn,
        sync_lbl,
        false,
        hover_id == 4,
        scale,
        pal,
    );
    draw_dlg_button(
        surf,
        engine,
        hits.cancel_btn,
        cancel_lbl,
        false,
        hover_id == 5,
        scale,
        pal,
    );
    draw_dlg_button(
        surf,
        engine,
        hits.save_btn,
        save_lbl,
        true,
        hover_id == 6,
        scale,
        pal,
    );

    hits
}

fn tail_for_input(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let skip = count - max_chars + 1;
        format!("…{}", s.chars().skip(skip).collect::<String>())
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_input(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    r: [i32; 4],
    text: &str,
    placeholder: &str,
    focused: bool,
    selected_all: bool,
    scale: f32,
    pal: &DlgPal,
) {
    let p = |l: f32| (l * scale).round() as i32;
    let bdr = if focused { p(2.0).max(2) } else { p(1.0).max(1) };
    surf.fill_rect(r[0], r[1], r[2], r[3], pal.input_bg);
    surf.stroke_rect(
        r[0],
        r[1],
        r[2],
        r[3],
        bdr,
        if focused { pal.accent } else { pal.border },
    );

    let tx = r[0] + p(8.0);
    let max_x = r[0] + r[2] - p(8.0);
    if text.is_empty() {
        draw_text_centered_v(
            surf,
            engine,
            tx,
            r[1],
            r[3],
            max_x,
            placeholder,
            10.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    } else {
        if selected_all {
            surf.fill_rect(
                r[0] + p(4.0),
                r[1] + p(4.0),
                r[2] - p(8.0),
                r[3] - p(8.0),
                pal.accent,
            );
        }
        let fg = if selected_all { pal.on_accent } else { pal.fg };
        let shown = if focused && !selected_all {
            format!("{text}|")
        } else {
            text.to_string()
        };
        draw_text_centered_v(
            surf,
            engine,
            tx,
            r[1],
            r[3],
            max_x,
            &shown,
            10.5,
            scale,
            FontRole::UiRegular,
            fg,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dlg_button(
    surf: &mut ShmSurface,
    engine: &mut Option<TextEngine>,
    r: [i32; 4],
    label: &str,
    primary: bool,
    hovered: bool,
    scale: f32,
    pal: &DlgPal,
) {
    let bdr = (1.0 * scale).round().max(1.0) as i32;
    let (bg, border, fg) = if primary {
        let b = if hovered {
            (
                pal.accent.0.saturating_add(16),
                pal.accent.1.saturating_add(16),
                pal.accent.2.saturating_add(16),
            )
        } else {
            pal.accent
        };
        (b, pal.accent, theme::contrast_ink(b))
    } else {
        (
            if hovered { pal.btn_hover } else { pal.btn_bg },
            if hovered { pal.accent } else { pal.border },
            pal.fg,
        )
    };
    surf.fill_rect(r[0], r[1], r[2], r[3], bg);
    surf.stroke_rect(r[0], r[1], r[2], r[3], bdr, border);
    draw_text_centered_hv(
        surf,
        engine,
        r[0],
        r[1],
        r[2],
        r[3],
        label,
        10.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_curl_config_quotes_the_url() {
        assert_eq!(
            curl_config_for_url("https://h.example/a?b=1&c=\"x\"\\y"),
            "url = \"https://h.example/a?b=1&c=\\\"x\\\"\\\\y\"\n"
        );
        assert_eq!(curl_config_for_url("http://a\nurl = \"b\""), "url = \"http://aurl = \\\"b\\\"\"\n");
    }

    #[test]
    fn test_fetch_keeps_the_secret_url_out_of_argv_and_still_downloads() {
        use std::net::TcpListener;
        if Command::new("curl").arg("--version").stdout(Stdio::null()).status().is_err() {
            return; // curl not installed: nothing to check
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = [0u8; 2048];
            let n = sock.read(&mut req).unwrap_or(0);
            let body = "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n";
            let _ = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            String::from_utf8_lossy(&req[..n]).into_owned()
        });
        let url = format!("http://127.0.0.1:{port}/private/s3cr3t-token/basic.ics");
        let got = fetch_one_ics(&url).expect("loopback fetch");
        assert!(String::from_utf8_lossy(&got).starts_with("BEGIN:VCALENDAR"));
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /private/s3cr3t-token/basic.ics "), "{req}");
    }

    #[test]
    fn test_clean_url_never_panics_on_multibyte_prefix() {
        // Byte 9 falls inside a multibyte char: used to panic on `url[..9]`.
        assert_eq!(clean_url("webcal:/\u{e9}x.example/a.ics"), None);
        assert_eq!(clean_url("\u{0436}\u{0436}\u{0436}\u{0436}\u{0436}"), None);
        assert_eq!(
            clean_url("WEBCAL://cal.example.org/basic.ics").as_deref(),
            Some("https://cal.example.org/basic.ics")
        );
        for raw in ["", "webcal://", "webcal:/", "\u{1f600}\u{1f600}\u{1f600}", "://", ":"] {
            let _ = clean_url(raw);
        }
    }

    #[test]
    fn test_name_field_types_ukrainian_with_the_shared_xkb_decoder() {
        // keycode 41 ('f'), us,ua: G1L1 G1L2 G2L1 G2L2 = f F U+0430 U+0410 (legacy Cyrillic keysyms).
        let km = CoreKeymap::from_parts(41, 4, vec![0x66, 0x46, 0x06c1, 0x06e1]);
        let l3 = xkb::DEFAULT_LEVEL3_MASK;
        assert_eq!(name_field_char(&km, l3, 41, 0, 0), Some('f'));
        assert_eq!(name_field_char(&km, l3, 41, 1, 0), Some('F'));
        assert_eq!(name_field_char(&km, l3, 41, 0, 1), Some('\u{0430}'));
        assert_eq!(name_field_char(&km, l3, 41, 1, 1), Some('\u{0410}'));
        // Stale group bits in the event state are replaced by the live group.
        assert_eq!(name_field_char(&km, l3, 41, 1 << 13, 0), Some('f'));
        // Unknown keycodes and empty maps never panic.
        assert_eq!(name_field_char(&km, l3, 8, 0, 0), None);
        assert_eq!(name_field_char(&km, l3, 255, 0, 3), None);
        assert_eq!(name_field_char(&CoreKeymap::default(), l3, 41, 0, 0), None);
    }

    #[test]
    fn test_sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_parse_ics_allday_timed_utc_folded_and_cancelled() {
        let sample = "\
BEGIN:VCALENDAR\r\n\
X-WR-CALNAME:My Team\\, Core\r\n\
BEGIN:VEVENT\r\n\
UID:allday-1\r\n\
DTSTART;VALUE=DATE:20261202\r\n\
DTEND;VALUE=DATE:20261203\r\n\
SUMMARY:Release Day\\; V1\r\n\
LOCATION:HQ\\, Room 4\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:timed-1\r\n\
DTSTART:20261202T143000\r\n\
DURATION:PT1H30M\r\n\
SUMMARY:Design Review \r\n\x20with Engineering\r\n\
BEGIN:VALARM\r\n\
SUMMARY:Alarm should be ignored\r\n\
DURATION:PT15M\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:utc-1\r\n\
DTSTART:20261202T120000Z\r\n\
DTEND:20261202T130000Z\r\n\
SUMMARY:UTC Sync\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:cancelled-1\r\n\
DTSTART:20261202T090000\r\n\
DTEND:20261202T100000\r\n\
SUMMARY:Cancelled Meeting\r\n\
STATUS:CANCELLED\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let events = parse_ics(sample);
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].cal, "My Team, Core");
        assert!(events[0].all_day);
        assert_eq!(events[0].summary, "Release Day; V1");
        assert_eq!(events[0].location, "HQ, Room 4");

        // Folded summary line unfolded cleanly & VALARM did not clobber SUMMARY/DURATION
        assert_eq!(events[1].summary, "Design Review with Engineering");
        assert_eq!(events[1].end, NaiveDateTime::new(2026, 12, 2, 16, 0, 0));

        // UTC event parsed as UTC and converted to local time on expansion
        assert!(events[2].is_utc);
        let expected_utc_local = utc_to_local(NaiveDateTime::new(2026, 12, 2, 12, 0, 0));

        let month = expand_month(&events, 2026, 12);
        let dec2 = month.get(&(2026, 12, 2)).expect("expected Dec 2 occurrences");
        // Cancelled event must be excluded; all-day + timed + utc = 3 events
        assert!(!dec2.iter().any(|o| o.title == "Cancelled Meeting"));
        assert!(dec2[0].all_day);
        assert_eq!(dec2[0].title, "Release Day; V1");
        assert!(dec2.iter().any(|o| o.title == "Design Review with Engineering"));
        let utc_occ = month
            .get(&expected_utc_local.ymd())
            .and_then(|v| v.iter().find(|o| o.title == "UTC Sync"))
            .expect("UTC event must appear on its local date");
        assert_eq!(utc_occ.start, expected_utc_local);
        // All-day event ending 2026-12-03 midnight must NOT spill onto Dec 3
        assert!(
            month
                .get(&(2026, 12, 3))
                .is_none_or(|v| !v.iter().any(|o| o.title == "Release Day; V1"))
        );
    }

    #[test]
    fn test_parse_ics_rrule_weekly_and_exdate() {
        let sample = "\
BEGIN:VCALENDAR\n\
BEGIN:VEVENT\n\
UID:weekly-standup\n\
DTSTART:20261201T100000\n\
DTEND:20261201T103000\n\
SUMMARY:Standup\n\
RRULE:FREQ=WEEKLY;BYDAY=TU,TH;COUNT=6\n\
EXDATE:20261208T100000\n\
END:VEVENT\n\
END:VCALENDAR\n";

        let events = parse_ics(sample);
        assert_eq!(events.len(), 1);
        let month = expand_month(&events, 2026, 12);
        // Dec 1 2026 is Tuesday: TU/TH occurrences with COUNT=6 are Dec 1, 3, 8, 10, 15, 17.
        // Dec 8 is excluded by EXDATE -> 5 occurrences remain.
        for day in [1, 3, 10, 15, 17] {
            assert!(
                month
                    .get(&(2026, 12, day))
                    .is_some_and(|v| v.iter().any(|o| o.title == "Standup")),
                "expected Standup on 2026-12-{day:02}"
            );
        }
        assert!(
            !month
                .get(&(2026, 12, 8))
                .is_some_and(|v| v.iter().any(|o| o.title == "Standup")),
            "EXDATE 2026-12-08 must be excluded"
        );
        assert!(!month.contains_key(&(2026, 12, 22)));
    }

    #[test]
    fn test_calendars_json_roundtrip_and_0600_permissions() {
        let dir = env::temp_dir().join(format!("nfua-cal-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("calendars.json");

        let feeds = vec![
            CalendarFeed {
                name: "Work".to_string(),
                url: "https://example.invalid/ical/secret1/basic.ics".to_string(),
                color: "#e8a33d".to_string(),
            },
            CalendarFeed {
                name: "Personal".to_string(),
                url: "webcal://example.invalid/ical/secret2/basic.ics".to_string(),
                color: "#6cc24a".to_string(),
            },
        ];

        write_feeds_to(&path, &feeds).expect("write calendars.json");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "calendars.json must be chmod 0600");

        // Verify Python cal.py compatibility: top-level "feeds" is an array of URL strings
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let arr = raw.get("feeds").and_then(|v| v.as_array()).unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(
            arr[0].as_str(),
            Some("https://example.invalid/ical/secret1/basic.ics")
        );
        assert_eq!(
            arr[1].as_str(),
            Some("https://example.invalid/ical/secret2/basic.ics")
        );

        let loaded = read_feeds_from(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "Work");
        assert_eq!(loaded[0].color, "#e8a33d");
        assert_eq!(loaded[1].name, "Personal");
        assert_eq!(loaded[1].color, "#6cc24a");
        assert_eq!(
            loaded[1].url,
            "https://example.invalid/ical/secret2/basic.ics"
        );

        // Also verify rich object schema {"feeds": [{"name", "url", "color"}]} loads cleanly
        fs::write(
            &path,
            r##"{"feeds":[{"name":"Team","url":"https://example.invalid/team.ics","color":"#4ac2b8"}]}"##,
        )
        .unwrap();
        let rich = read_feeds_from(&path);
        assert_eq!(rich.len(), 1);
        assert_eq!(rich[0].name, "Team");
        assert_eq!(rich[0].color, "#4ac2b8");

        let _ = fs::remove_dir_all(&dir);
    }
}
