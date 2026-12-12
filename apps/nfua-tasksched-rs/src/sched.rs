//! Schedules in plain wording & regional formatting (1:1 parity with `sched.py`).
//!
//! Converts systemd time spans, `OnCalendar=` expressions, monotonic timer settings
//! (`OnBootSec=`, `OnStartupSec=`, `OnActiveSec=`, `OnUnitActiveSec=`, `OnUnitInactiveSec=`),
//! and cron schedules into classic Task Scheduler wording, plus computes next cron run times
//! (standard cron OR rule when both day-of-month and day-of-week are restricted).

use nfua_common_rs::{config, paths};
use std::collections::BTreeSet;
use std::env;
use std::path::PathBuf;

pub const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

pub const DAY_ABBR: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

// ---------------------------------------------------------------------------
// Regional date/time/number formatting (mirrors nfua_common.fmt)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RegionFmt {
    dates_locale: String,
    numbers_locale: String,
    clock: String, // "system" | "12" | "24"
}

fn read_region_fmt() -> RegionFmt {
    if let Ok(pin) = env::var("NFUA_SHELL_REGION") {
        let trimmed = pin.trim();
        if !trimmed.is_empty() {
            let parts: Vec<&str> = trimmed.split(':').collect();
            let numbers = parts.first().copied().unwrap_or("en_US").to_string();
            let dates = parts
                .get(1)
                .copied()
                .filter(|s| !s.is_empty())
                .unwrap_or(&numbers)
                .to_string();
            let clock = parts
                .get(2)
                .copied()
                .filter(|s| !s.is_empty())
                .unwrap_or("system")
                .to_string();
            return RegionFmt {
                dates_locale: dates,
                numbers_locale: numbers,
                clock,
            };
        }
    }
    let path = env::var_os("NFUA_SHELL_REGION_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::shell_file("region.json"));
    let cfg = config::read(&path);
    let numbers = cfg
        .get("numbers")
        .and_then(|v| v.as_str())
        .unwrap_or("system")
        .to_string();
    let dates = cfg
        .get("dates")
        .and_then(|v| v.as_str())
        .unwrap_or("system")
        .to_string();
    let clock = cfg
        .get("clock")
        .and_then(|v| v.as_str())
        .unwrap_or("system")
        .to_string();
    RegionFmt {
        dates_locale: resolve_system_locale(&dates, "LC_TIME"),
        numbers_locale: resolve_system_locale(&numbers, "LC_NUMERIC"),
        clock,
    }
}

fn resolve_system_locale(val: &str, env_key: &str) -> String {
    if val != "system" && !val.is_empty() {
        return val.to_string();
    }
    let raw = env::var("LC_ALL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var(env_key).ok().filter(|s| !s.is_empty()))
        .or_else(|| env::var("LANG").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "en_US".to_string());
    raw.split('.').next().unwrap_or("en_US").to_string()
}

fn is_12h(r: &RegionFmt) -> bool {
    match r.clock.as_str() {
        "12" => true,
        "24" => false,
        _ => r.dates_locale.starts_with("en_US"),
    }
}

/// Convert UNIX epoch seconds to local `libc::tm`.
pub fn local_tm(epoch_secs: f64) -> Option<libc::tm> {
    if !epoch_secs.is_finite() {
        return None;
    }
    let t = epoch_secs.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
    if ptr.is_null() {
        None
    } else {
        Some(tm)
    }
}

/// Convert local calendar `(year, month 1..=12, day 1..=31, hour, min, sec)` to UNIX epoch seconds.
pub fn mktime_local(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<f64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    if day > days_in_month(year, month) {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = (month - 1) as i32;
    tm.tm_mday = day as i32;
    tm.tm_hour = hour as i32;
    tm.tm_min = min as i32;
    tm.tm_sec = sec as i32;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 && year != 1969 {
        None
    } else {
        Some(t as f64)
    }
}

pub fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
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

/// Format an integer with regional thousands separator (mirrors `fmt.num(n, 0)`).
pub fn format_num(n: i64) -> String {
    let r = read_region_fmt();
    let sep = if r.numbers_locale == "C" || r.numbers_locale == "POSIX" {
        ""
    } else if r.numbers_locale.starts_with("uk_") {
        "\u{202f}"
    } else {
        ","
    };
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    if sep.is_empty() || digits.len() <= 3 {
        return if neg {
            format!("-{digits}")
        } else {
            digits
        };
    }
    let mut out = String::new();
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push_str(sep);
        }
        out.push(ch);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

/// Format date according to region (`11/28/2026`, `28.11.2026`, `28/11/2026`).
pub fn format_date(epoch_secs: f64) -> String {
    let Some(tm) = local_tm(epoch_secs) else {
        return String::new();
    };
    let y = tm.tm_year + 1900;
    let mo = tm.tm_mon + 1;
    let d = tm.tm_mday;
    let r = read_region_fmt();
    if r.dates_locale.starts_with("uk_") {
        format!("{d:02}.{mo:02}.{y:04}")
    } else if r.dates_locale.starts_with("en_GB") {
        format!("{d:02}/{mo:02}/{y:04}")
    } else {
        format!("{mo:02}/{d:02}/{y:04}")
    }
}

/// Format time of day according to region.
pub fn format_clock_hms(h: u32, m: u32, s: u32, long: bool) -> String {
    let r = read_region_fmt();
    if is_12h(&r) {
        let ampm = if h < 12 { "AM" } else { "PM" };
        let h12 = match h % 12 {
            0 => 12,
            v => v,
        };
        if long {
            format!("{h12}:{m:02}:{s:02} {ampm}")
        } else {
            format!("{h12}:{m:02} {ampm}")
        }
    } else if long {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}")
    }
}

pub fn format_time(epoch_secs: f64, long: bool) -> String {
    let Some(tm) = local_tm(epoch_secs) else {
        return String::new();
    };
    format_clock_hms(tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32, long)
}

/// Format date and time with seconds (`11/28/2026 3:00:00 AM` or `28.11.2026 03:00:00`).
pub fn format_datetime(epoch_secs: Option<f64>) -> String {
    let Some(t) = epoch_secs else {
        return String::new();
    };
    if t <= 0.0 {
        return String::new();
    }
    format!("{} {}", format_date(t), format_time(t, true))
}

/// Format a timestamp as `YYYY-MM-DD HH:MM:SS` (for logs and headers).
pub fn format_iso_local(epoch_secs: f64) -> String {
    let Some(tm) = local_tm(epoch_secs) else {
        return "1970-01-01 00:00:00".to_string();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Format a timestamp as `YYYYMMDD-HHMMSS` (for backup folders).
pub fn format_stamp_local(epoch_secs: f64) -> String {
    let Some(tm) = local_tm(epoch_secs) else {
        return "19700101-000000".to_string();
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn today_ymd() -> (i32, u32, u32) {
    if let Some(tm) = local_tm(now_epoch()) {
        (tm.tm_year + 1900, (tm.tm_mon + 1) as u32, tm.tm_mday as u32)
    } else {
        (2026, 1, 1)
    }
}

// ---------------------------------------------------------------------------
// systemd time spans
// ---------------------------------------------------------------------------

fn span_unit_mult(unit: &str) -> Option<f64> {
    match unit {
        "usec" | "us" | "µs" => Some(1e-6),
        "msec" | "ms" => Some(1e-3),
        "seconds" | "second" | "sec" | "s" | "" => Some(1.0),
        "minutes" | "minute" | "min" | "m" => Some(60.0),
        "hours" | "hour" | "hr" | "h" => Some(3600.0),
        "days" | "day" | "d" => Some(86400.0),
        "weeks" | "week" | "w" => Some(604800.0),
        "months" | "month" | "M" => Some(2629800.0),
        "years" | "year" | "y" => Some(31557600.0),
        _ => None,
    }
}

/// Parse a systemd time span into seconds (`"infinity"` or invalid -> `None`).
pub fn parse_span(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() || t == "infinity" {
        return None;
    }
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    let chars: Vec<char> = compact.chars().collect();
    let mut i = 0;
    let mut total = 0.0_f64;
    while i < chars.len() {
        let num_start = i;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while i < chars.len() {
            let c = chars[i];
            if c.is_ascii_digit() {
                saw_digit = true;
                i += 1;
            } else if c == '.' && !saw_dot && saw_digit {
                saw_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            return None;
        }
        let num_str: String = chars[num_start..i].iter().collect();
        if num_str.ends_with('.') {
            return None;
        }
        let val: f64 = num_str.parse().ok()?;
        let unit_start = i;
        while i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == 'µ') {
            i += 1;
        }
        let unit_str: String = chars[unit_start..i].iter().collect();
        let mult = span_unit_mult(&unit_str)?;
        total += val * mult;
    }
    Some(total)
}

/// `3600.0 -> "1 hour"`, `5400.0 -> "1 hour 30 minutes"`.
pub fn span_words(seconds: Option<f64>) -> String {
    let Some(secs) = seconds else {
        return String::new();
    };
    let mut s = secs.round() as i64;
    if s <= 0 {
        return "0 seconds".to_string();
    }
    let mut out = Vec::new();
    for (name, size) in [
        ("day", 86400_i64),
        ("hour", 3600),
        ("minute", 60),
        ("second", 1),
    ] {
        let n = s / size;
        s %= size;
        if n > 0 {
            out.push(format!("{} {}{}", n, name, if n == 1 { "" } else { "s" }));
        }
    }
    out.join(" ")
}

/// `seconds -> "1h 30min"`, `"5min"`, `"45s"`, `"2d"`, `"0"`.
pub fn span_text(seconds: f64) -> String {
    let mut s = seconds.round() as i64;
    if s <= 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    for (name, size) in [("d", 86400_i64), ("h", 3600), ("min", 60), ("s", 1)] {
        let n = s / size;
        s %= size;
        if n > 0 {
            out.push(format!("{n}{name}"));
        }
    }
    out.join(" ")
}

pub fn day_list(nums: &[usize]) -> String {
    nums.iter()
        .filter_map(|&i| DAYS.get(i).copied())
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// OnCalendar expressions
// ---------------------------------------------------------------------------

fn calendar_shortcut(lower: &str) -> Option<&'static str> {
    match lower {
        "minutely" => Some("*-*-* *:*:00"),
        "hourly" => Some("*-*-* *:00:00"),
        "daily" => Some("*-*-* 00:00:00"),
        "weekly" => Some("Mon *-*-* 00:00:00"),
        "monthly" => Some("*-*-01 00:00:00"),
        "yearly" | "annually" => Some("*-01-01 00:00:00"),
        "quarterly" => Some("*-01,04,07,10-01 00:00:00"),
        "semiannually" => Some("*-01,07-01 00:00:00"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedValues {
    Wild,
    List(Vec<u32>),
    Complex,
}

fn parse_values(field: &str, lo: u32, hi: u32) -> ParsedValues {
    if field == "*" {
        return ParsedValues::Wild;
    }
    let mut out = BTreeSet::new();
    for part in field.split(',') {
        if part.contains('/') || part.contains('~') || part.is_empty() {
            return ParsedValues::Complex;
        }
        if let Some((a, b)) = part.split_once("..") {
            let (Ok(av), Ok(bv)) = (a.parse::<u32>(), b.parse::<u32>()) else {
                return ParsedValues::Complex;
            };
            if av > bv || av < lo || bv > hi {
                return ParsedValues::Complex;
            }
            for v in av..=bv {
                out.insert(v);
            }
        } else if let Ok(v) = part.parse::<u32>() {
            if v < lo || v > hi {
                return ParsedValues::Complex;
            }
            out.insert(v);
        } else {
            return ParsedValues::Complex;
        }
    }
    ParsedValues::List(out.into_iter().collect())
}

fn dow_index(word: &str) -> Option<usize> {
    let prefix: String = word.chars().take(3).collect();
    if prefix.len() < 3 {
        return None;
    }
    let cap = format!(
        "{}{}",
        prefix.chars().next()?.to_ascii_uppercase(),
        prefix.chars().skip(1).collect::<String>().to_ascii_lowercase()
    );
    DAY_ABBR.iter().position(|&d| d == cap)
}

fn parse_dow(field: &str) -> Option<Vec<usize>> {
    let mut out = BTreeSet::new();
    for part in field.split(',') {
        let names: Vec<&str> = part.split("..").collect();
        if names.len() == 1 {
            out.insert(dow_index(names[0])?);
        } else if names.len() == 2 {
            let a = dow_index(names[0])?;
            let b = dow_index(names[1])?;
            if a <= b {
                for d in a..=b {
                    out.insert(d);
                }
            } else {
                for d in a..7 {
                    out.insert(d);
                }
                for d in 0..=b {
                    out.insert(d);
                }
            }
        } else {
            return None;
        }
    }
    Some(out.into_iter().collect())
}

#[derive(Debug, Clone)]
pub struct CalendarParts {
    pub dow: Option<String>,
    pub date: String,
    pub time: String,
    pub tz: Option<String>,
}

pub fn split_calendar(expr: &str) -> Option<CalendarParts> {
    let normalized = expr.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    let effective = calendar_shortcut(&normalized.to_ascii_lowercase())
        .map(str::to_string)
        .unwrap_or(normalized);
    let mut dow: Option<String> = None;
    let mut date: Option<String> = None;
    let mut tm: Option<String> = None;
    let mut tz: Option<String> = None;

    for p in effective.split(' ') {
        let starts_alpha = p.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false);
        if dow.is_none() && date.is_none() && tm.is_none() && starts_alpha && !p.contains(':') {
            dow = Some(p.to_string());
        } else if p.contains(':') && tm.is_none() {
            tm = Some(p.to_string());
        } else if (p.contains('-') || p.contains('~')) && date.is_none() && tm.is_none() {
            date = Some(p.to_string());
        } else if starts_alpha {
            tz = Some(p.to_string());
        } else {
            return None;
        }
    }
    Some(CalendarParts {
        dow,
        date: date.unwrap_or_else(|| "*-*-*".to_string()),
        time: tm.unwrap_or_else(|| "00:00:00".to_string()),
        tz,
    })
}

fn repeat_step(f: &str, unit_max: u32) -> Option<u32> {
    if f == "*" {
        return Some(1);
    }
    let (a, b) = f.split_once('/')?;
    let av: u32 = a.parse().ok()?;
    let bv: u32 = b.parse().ok()?;
    if bv > 0 && av < bv && unit_max.is_multiple_of(bv) {
        Some(bv)
    } else {
        None
    }
}

fn repeat_text(hh: &str, mm: &str, ss: &str) -> Option<String> {
    if hh.chars().all(|c| c.is_ascii_digit()) && !hh.is_empty() {
        return None;
    }
    let hs = repeat_step(hh, 24)?;
    if mm.chars().all(|c| c.is_ascii_digit()) && !mm.is_empty() && (ss == "00" || ss == "0") {
        let mv: u32 = mm.parse().ok()?;
        if hs == 1 {
            return Some(if mv == 0 {
                "Every hour".to_string()
            } else {
                format!("Every hour at {mv} minutes past")
            });
        }
        return if mv == 0 {
            Some(format!("Every {hs} hours"))
        } else {
            None
        };
    }
    if hh == "*" {
        let ms = repeat_step(mm, 60)?;
        if ss == "00" || ss == "0" {
            return Some(if ms == 1 {
                "Every minute".to_string()
            } else {
                format!("Every {ms} minutes")
            });
        }
    }
    None
}

/// Plain wording of an `OnCalendar=` expression (1:1 with `sched.calendar_text`).
pub fn calendar_text(expr: &str) -> String {
    let raw = expr.trim();
    let fallback = || format!("On a schedule: {raw}");
    let Some(p) = split_calendar(raw) else {
        return fallback();
    };
    let mut tparts: Vec<&str> = p.time.split(':').collect();
    if tparts.len() == 2 {
        tparts.push("00");
    }
    if tparts.len() != 3 {
        return fallback();
    }
    let hh = tparts[0];
    let mm = tparts[1];
    let ss = tparts[2].split('.').next().unwrap_or("00");
    let tail = p
        .tz
        .as_deref()
        .map(|z| format!(" ({z})"))
        .unwrap_or_default();

    let every = repeat_text(hh, mm, ss);
    let mut last_day = false;
    let (y, mo, d): (String, String, String) = if p.date.contains('~') {
        let Some((lhs, rhs)) = p.date.split_once('~') else {
            return fallback();
        };
        if rhs.trim_start_matches('0') != "1" {
            return fallback();
        }
        last_day = true;
        if let Some((yp, mp)) = lhs.split_once('-') {
            if !is_date_token(yp) || !is_date_token(mp) {
                return fallback();
            }
            (yp.to_string(), mp.to_string(), "*".to_string())
        } else if is_date_token(lhs) {
            ("*".to_string(), lhs.to_string(), "*".to_string())
        } else {
            return fallback();
        }
    } else {
        let mut dparts: Vec<&str> = p.date.split('-').collect();
        if dparts.len() == 2 {
            dparts.insert(0, "*");
        }
        if dparts.len() != 3 {
            return fallback();
        }
        (
            dparts[0].to_string(),
            dparts[1].to_string(),
            dparts[2].to_string(),
        )
    };

    let dow = if let Some(ref dow_str) = p.dow {
        match parse_dow(dow_str) {
            Some(v) => Some(v),
            None => return fallback(),
        }
    } else {
        None
    };

    if let Some(ev) = every {
        if y == "*" && mo == "*" && d == "*" && !last_day && dow.is_none() {
            return format!("{ev}{tail}");
        }
        return fallback();
    }

    let hours: Vec<u32> = if !hh.is_empty() && hh.chars().all(|c| c.is_ascii_digit()) {
        match hh.parse::<u32>() {
            Ok(h) if h <= 23 => vec![h],
            _ => return fallback(),
        }
    } else {
        match parse_values(hh, 0, 23) {
            ParsedValues::List(v) => v,
            _ => return fallback(),
        }
    };
    let (Ok(mv), Ok(sv)) = (mm.parse::<u32>(), ss.parse::<u32>()) else {
        return fallback();
    };
    if mv > 59 || sv > 59 {
        return fallback();
    }

    let mut clock = hours
        .iter()
        .map(|&h| format_clock_hms(h, mv, sv, sv > 0))
        .collect::<Vec<_>>()
        .join(", ");

    if hours.len() > 3 {
        let step0 = hours[1] - hours[0];
        let uniform = hours.windows(2).all(|w| w[1] - w[0] == step0);
        if uniform {
            let first_clk = format_clock_hms(hours[0], mv, sv, sv > 0);
            let step_w = span_words(Some((step0 * 3600) as f64));
            let dur_w = span_words(Some(((hours[hours.len() - 1] - hours[0]) * 3600) as f64));
            let repeat_part = format!("After triggered, repeat every {step_w} for a duration of {dur_w}.");
            if y == "*" && mo == "*" && d == "*" && !last_day && p.dow.is_none() {
                return format!("At {first_clk} every day{tail} - {repeat_part}");
            }
            clock = format!("{first_clk} - {repeat_part}");
        }
    }

    let yv = parse_values(&y, 1970, 2200);
    let mov = parse_values(&mo, 1, 12);
    let dv = if last_day {
        ParsedValues::Wild
    } else {
        parse_values(&d, 1, 31)
    };
    if matches!(yv, ParsedValues::Complex)
        || matches!(mov, ParsedValues::Complex)
        || matches!(dv, ParsedValues::Complex)
    {
        return fallback();
    }

    if let (ParsedValues::List(ys), ParsedValues::List(ms), ParsedValues::List(ds)) = (&yv, &mov, &dv) {
        if ys.len() == 1 && ms.len() == 1 && ds.len() == 1 && dow.is_none() {
            let Some(ts) = mktime_local(ys[0] as i32, ms[0], ds[0], hours[0], mv, sv) else {
                return fallback();
            };
            return format!("At {clock} on {}{tail}", format_date(ts));
        }
    }
    if matches!(yv, ParsedValues::List(_)) {
        return fallback();
    }

    if let Some(ref dw) = dow {
        if matches!(mov, ParsedValues::Wild) && matches!(dv, ParsedValues::Wild) && !last_day {
            if dw.len() == 7 {
                return format!("At {clock} every day{tail}");
            }
            return format!("At {clock} every {} of every week{tail}", day_list(dw));
        }
        return fallback();
    }

    if matches!(mov, ParsedValues::Wild) && matches!(dv, ParsedValues::Wild) && !last_day {
        return format!("At {clock} every day{tail}");
    }

    let months_str = match &mov {
        ParsedValues::Wild => "every month".to_string(),
        ParsedValues::List(ms) => ms
            .iter()
            .filter_map(|&m| MONTHS.get((m - 1) as usize).copied())
            .collect::<Vec<_>>()
            .join(", "),
        ParsedValues::Complex => return fallback(),
    };

    if last_day {
        return format!("At {clock} on the last day of {months_str}{tail}");
    }
    match &dv {
        ParsedValues::Wild => format!("At {clock} every day of {months_str}{tail}"),
        ParsedValues::List(ds) => {
            let day_nums = ds.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(", ");
            format!("At {clock} on day {day_nums} of {months_str}{tail}")
        }
        ParsedValues::Complex => fallback(),
    }
}

fn is_date_token(s: &str) -> bool {
    if s == "*" {
        return true;
    }
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '.')
}

// ---------------------------------------------------------------------------
// Timer unit triggers
// ---------------------------------------------------------------------------

pub fn timer_triggers(
    timer: &std::collections::BTreeMap<String, Vec<String>>,
    user: bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut repeat: Vec<(String, String)> = Vec::new();

    if let Some(vals) = timer.get("OnUnitActiveSec") {
        for v in vals {
            repeat.push((
                format!(
                    "After triggered, repeat every {} indefinitely.",
                    span_words(parse_span(v))
                ),
                format!("OnUnitActiveSec={v}"),
            ));
        }
    }
    if let Some(vals) = timer.get("OnUnitInactiveSec") {
        for v in vals {
            repeat.push((
                format!(
                    "After each run, repeat {} after it ended, indefinitely.",
                    span_words(parse_span(v))
                ),
                format!("OnUnitInactiveSec={v}"),
            ));
        }
    }
    if let Some(vals) = timer.get("OnCalendar") {
        for v in vals {
            out.push((calendar_text(v), format!("OnCalendar={v}")));
        }
    }
    if let Some(vals) = timer.get("OnBootSec") {
        for v in vals {
            let sec = parse_span(v).unwrap_or(0.0);
            let mut txt = "At system startup".to_string();
            if sec > 0.0 {
                txt.push_str(&format!(" (delay {})", span_words(Some(sec))));
            }
            out.push((txt, format!("OnBootSec={v}")));
        }
    }
    if let Some(vals) = timer.get("OnStartupSec") {
        for v in vals {
            let sec = parse_span(v).unwrap_or(0.0);
            let mut txt = if user { "At log on" } else { "At system startup" }.to_string();
            if sec > 0.0 {
                txt.push_str(&format!(" (delay {})", span_words(Some(sec))));
            }
            out.push((txt, format!("OnStartupSec={v}")));
        }
    }
    if let Some(vals) = timer.get("OnActiveSec") {
        for v in vals {
            let sec = parse_span(v).unwrap_or(0.0);
            let mut txt = "At task creation/modification".to_string();
            if sec > 0.0 {
                txt.push_str(&format!(" (delay {})", span_words(Some(sec))));
            }
            out.push((txt, format!("OnActiveSec={v}")));
        }
    }

    if !repeat.is_empty() {
        if let Some(first) = out.first_mut() {
            let rep_txt = repeat
                .iter()
                .map(|r| r.0.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let rep_raw = repeat
                .iter()
                .map(|r| r.1.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            first.0 = format!("{} - {rep_txt}", first.0);
            first.1 = format!("{}; {rep_raw}", first.1);
        } else {
            for (txt, raw) in repeat {
                let mut chars = txt.chars();
                let lower_first = match chars.next() {
                    Some(c) => format!("{}{}", c.to_ascii_lowercase(), chars.as_str()),
                    None => String::new(),
                };
                out.push((format!("After the task first runs: {lower_first}"), raw));
            }
        }
    }
    out
}

pub fn triggers_summary(trigs: &[(String, String)]) -> String {
    match trigs.len() {
        0 => String::new(),
        1 => trigs[0].0.clone(),
        _ => "Multiple triggers defined".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Cron parsing, next run, and plain wording
// ---------------------------------------------------------------------------

fn cron_shortcut(s: &str) -> Option<&'static str> {
    match s {
        "@yearly" | "@annually" => Some("0 0 1 1 *"),
        "@monthly" => Some("0 0 1 * *"),
        "@weekly" => Some("0 0 * * 0"),
        "@daily" | "@midnight" => Some("0 0 * * *"),
        "@hourly" => Some("0 * * * *"),
        _ => None,
    }
}

fn cron_name_val(word: &str) -> Option<u32> {
    match word {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        "sun" => Some(0),
        "mon" => Some(1),
        "tue" => Some(2),
        "wed" => Some(3),
        "thu" => Some(4),
        "fri" => Some(5),
        "sat" => Some(6),
        _ => None,
    }
}

pub fn cron_field(f: &str, lo: u32, hi: u32) -> Result<(BTreeSet<u32>, bool), String> {
    let mut vals = BTreeSet::new();
    let lower = f.to_ascii_lowercase();
    for part_raw in lower.split(',') {
        let (part, step) = if let Some((p, s)) = part_raw.split_once('/') {
            let st: u32 = s.parse().map_err(|_| f.to_string())?;
            if st < 1 {
                return Err(f.to_string());
            }
            (p, st)
        } else {
            (part_raw, 1)
        };
        let (a, b) = if part == "*" {
            (lo, hi)
        } else if let Some((lhs, rhs)) = part.split_once('-') {
            let av = cron_name_val(lhs)
                .or_else(|| lhs.parse::<u32>().ok())
                .ok_or_else(|| f.to_string())?;
            let bv = cron_name_val(rhs)
                .or_else(|| rhs.parse::<u32>().ok())
                .ok_or_else(|| f.to_string())?;
            (av, bv)
        } else {
            let av = cron_name_val(part)
                .or_else(|| part.parse::<u32>().ok())
                .ok_or_else(|| f.to_string())?;
            let bv = if step > 1 { hi } else { av };
            (av, bv)
        };
        let max_hi = if hi == 6 { 7 } else { hi };
        if a < lo || b > max_hi || a > b {
            return Err(f.to_string());
        }
        let mut cur = a;
        while cur <= b {
            vals.insert(cur);
            cur += step;
        }
    }
    if hi == 6 && vals.remove(&7) {
        vals.insert(0);
    }
    Ok((vals, f != "*"))
}

#[derive(Debug, Clone)]
pub enum CronSchedule {
    Reboot,
    Fields {
        minute: BTreeSet<u32>,
        hour: BTreeSet<u32>,
        dom: BTreeSet<u32>,
        mon: BTreeSet<u32>,
        dow: BTreeSet<u32>,
        dom_r: bool,
        dow_r: bool,
        fields: Box<[String; 5]>,
    },
}

pub fn parse_cron(spec: &str) -> Result<CronSchedule, String> {
    let s = spec.trim();
    if s == "@reboot" {
        return Ok(CronSchedule::Reboot);
    }
    let expanded = cron_shortcut(s).unwrap_or(s);
    let f: Vec<&str> = expanded.split_whitespace().collect();
    if f.len() != 5 {
        return Err(spec.to_string());
    }
    let (minute, _) = cron_field(f[0], 0, 59)?;
    let (hour, _) = cron_field(f[1], 0, 23)?;
    let (dom, dom_r) = cron_field(f[2], 1, 31)?;
    let (mon, _) = cron_field(f[3], 1, 12)?;
    let (dow, dow_r) = cron_field(f[4], 0, 6)?;
    Ok(CronSchedule::Fields {
        minute,
        hour,
        dom,
        mon,
        dow,
        dom_r,
        dow_r,
        fields: Box::new([
            f[0].to_string(),
            f[1].to_string(),
            f[2].to_string(),
            f[3].to_string(),
            f[4].to_string(),
        ]),
    })
}

/// Day of week for a civil date: 0 = Sunday .. 6 = Saturday (Sakamoto's algorithm).
fn civil_dow_sun0(y: i32, m: u32, d: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y_adj = if m < 3 { y - 1 } else { y };
    let val = (y_adj + y_adj / 4 - y_adj / 100 + y_adj / 400 + T[(m - 1) as usize] + d as i32) % 7;
    val.rem_euclid(7) as u32
}

fn next_day(y: &mut i32, m: &mut u32, d: &mut u32) {
    *d += 1;
    if *d > days_in_month(*y, *m) {
        *d = 1;
        *m += 1;
        if *m > 12 {
            *m = 1;
            *y += 1;
        }
    }
}

/// Compute next run (epoch seconds, local time) of a cron schedule after `after`.
pub fn cron_next(spec: &str, after: Option<f64>) -> Result<Option<f64>, String> {
    let sched = parse_cron(spec)?;
    let CronSchedule::Fields {
        minute,
        hour,
        dom,
        mon,
        dow,
        dom_r,
        dow_r,
        ..
    } = sched
    else {
        return Ok(None);
    };
    let now = after.unwrap_or_else(now_epoch);
    // Round up to next whole minute
    let start_epoch = ((now.floor() as i64) / 60 + 1) * 60;
    let Some(tm) = local_tm(start_epoch as f64) else {
        return Ok(None);
    };
    let mut y = tm.tm_year + 1900;
    let mut mo = (tm.tm_mon + 1) as u32;
    let mut d = tm.tm_mday as u32;
    let start_f = start_epoch as f64;

    for _ in 0..(366 * 5) {
        if mon.contains(&mo) {
            let wd = civil_dow_sun0(y, mo, d);
            let day_ok = if dom_r && dow_r {
                dom.contains(&d) || dow.contains(&wd)
            } else if dom_r {
                dom.contains(&d)
            } else if dow_r {
                dow.contains(&wd)
            } else {
                true
            };
            if day_ok {
                for &h in &hour {
                    for &mi in &minute {
                        if let Some(ts) = mktime_local(y, mo, d, h, mi, 0) {
                            if ts >= start_f {
                                return Ok(Some(ts));
                            }
                        }
                    }
                }
            }
        }
        next_day(&mut y, &mut mo, &mut d);
    }
    Ok(None)
}

/// Plain wording of a cron schedule (1:1 with `sched.cron_text`).
pub fn cron_text(spec: &str) -> String {
    let s = spec.trim();
    if s == "@reboot" {
        return "At system startup".to_string();
    }
    let Ok(CronSchedule::Fields {
        dom,
        mon,
        dow,
        dom_r,
        dow_r,
        fields,
        ..
    }) = parse_cron(s)
    else {
        return format!("On a schedule: {s}");
    };
    let mi = fields[0].as_str();
    let hr = fields[1].as_str();
    let whole = !dom_r && !dow_r && fields[3] == "*";

    if !mi.is_empty() && mi.chars().all(|c| c.is_ascii_digit()) && hr == "*" && whole {
        let mval: u32 = mi.parse().unwrap_or(0);
        return if mval == 0 {
            "Every hour".to_string()
        } else {
            format!("Every hour at {mval} minutes past")
        };
    }
    if hr == "*" && whole {
        if mi == "*" {
            return "Every minute".to_string();
        }
        if let Some(step_s) = mi.strip_prefix("*/") {
            if let Ok(n) = step_s.parse::<u32>() {
                return if n == 1 {
                    "Every minute".to_string()
                } else {
                    format!("Every {n} minutes")
                };
            }
        }
    }
    if !mi.is_empty() && mi.chars().all(|c| c.is_ascii_digit()) && whole {
        if let Some(step_s) = hr.strip_prefix("*/") {
            if let Ok(n) = step_s.parse::<u32>() {
                return format!("Every {n} hours");
            }
        }
    }
    let (Ok(mv), Ok(hv)) = (mi.parse::<u32>(), hr.parse::<u32>()) else {
        return format!("On a schedule: {s}");
    };
    let clock = format_clock_hms(hv, mv, 0, false);
    if whole {
        return format!("At {clock} every day");
    }
    if dow_r && !dom_r && fields[3] == "*" {
        let mut days: Vec<usize> = dow.iter().map(|&d| ((d + 6) % 7) as usize).collect();
        days.sort_unstable();
        days.dedup();
        if days.len() == 7 {
            return format!("At {clock} every day");
        }
        return format!("At {clock} every {} of every week", day_list(&days));
    }
    if dom_r && !dow_r {
        let months_str = if fields[3] == "*" {
            "every month".to_string()
        } else {
            mon.iter()
                .filter_map(|&m| MONTHS.get((m - 1) as usize).copied())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let days_str = dom
            .iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return format!("At {clock} on day {days_str} of {months_str}");
    }
    format!("On a schedule: {s}")
}

// ---------------------------------------------------------------------------
// Calendar building (wizard & Create Task)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn build_calendar(
    kind: &str,
    hour: u32,
    minute: u32,
    second: u32,
    days: &[usize],
    months: &[u32],
    monthdays: &[u32],
    last_day: bool,
    date: Option<(i32, u32, u32)>,
) -> Result<Vec<String>, String> {
    let tm = format!("{hour:02}:{minute:02}:{second:02}");
    match kind {
        "daily" => Ok(vec![format!("*-*-* {tm}")]),
        "weekly" => {
            let mut uniq: Vec<usize> = days.iter().copied().filter(|&d| d < 7).collect();
            uniq.sort_unstable();
            uniq.dedup();
            if uniq.is_empty() {
                return Err("choose at least one day of the week".to_string());
            }
            let dstr = uniq
                .iter()
                .map(|&d| DAY_ABBR[d])
                .collect::<Vec<_>>()
                .join(",");
            Ok(vec![format!("{dstr} *-*-* {tm}")])
        }
        "monthly" => {
            let mut ms: Vec<u32> = months.iter().copied().filter(|&m| (1..=12).contains(&m)).collect();
            ms.sort_unstable();
            ms.dedup();
            let mo = if ms.is_empty() || ms.len() == 12 {
                "*".to_string()
            } else {
                ms.iter()
                    .map(|m| format!("{m:02}"))
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let mut md: Vec<u32> = monthdays
                .iter()
                .copied()
                .filter(|&d| (1..=31).contains(&d))
                .collect();
            md.sort_unstable();
            md.dedup();
            let mut out = Vec::new();
            if !md.is_empty() {
                let dstr = md
                    .iter()
                    .map(|d| format!("{d:02}"))
                    .collect::<Vec<_>>()
                    .join(",");
                out.push(format!("*-{mo}-{dstr} {tm}"));
            }
            if last_day {
                out.push(format!("*-{mo}~01 {tm}"));
            }
            if out.is_empty() {
                return Err("choose at least one day of the month".to_string());
            }
            Ok(out)
        }
        "once" => {
            let Some((y, m, d)) = date else {
                return Err("Enter the date of the one-time trigger.".to_string());
            };
            if !(1..=12).contains(&m) || !(1..=31).contains(&d) || d > days_in_month(y, m) {
                return Err("Enter a valid date for the one-time trigger.".to_string());
            }
            Ok(vec![format!("{y:04}-{m:02}-{d:02} {tm}")])
        }
        other => Err(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn spans_parse_and_format() {
        assert_eq!(parse_span("30min"), Some(1800.0));
        assert_eq!(parse_span("1h 30min"), Some(5400.0));
        assert_eq!(parse_span("infinity"), None);
        assert_eq!(parse_span("bad"), None);
        assert_eq!(span_words(Some(5400.0)), "1 hour 30 minutes");
        assert_eq!(span_words(Some(300.0)), "5 minutes");
        assert_eq!(span_text(5400.0), "1h 30min");
        assert_eq!(span_text(0.0), "0");
    }

    #[test]
    fn calendar_and_cron_wording() {
        env::set_var("NFUA_SHELL_REGION", "en_US:en_US:12");
        assert_eq!(calendar_text("*-*-* 03:00:00"), "At 3:00 AM every day");
        assert_eq!(
            calendar_text("Mon,Thu *-*-* 18:30:00"),
            "At 6:30 PM every Monday, Thursday of every week"
        );
        assert_eq!(calendar_text("*-01,07~01 09:00:00"), "At 9:00 AM on the last day of January, July");
        assert_eq!(calendar_text("*:0/15:00"), "Every 15 minutes");
        assert_eq!(cron_text("@reboot"), "At system startup");
        assert_eq!(cron_text("0 * * * *"), "Every hour");
        assert_eq!(cron_text("*/5 * * * *"), "Every 5 minutes");
        assert_eq!(cron_text("30 14 * * 1,3"), "At 2:30 PM every Monday, Wednesday of every week");
    }

    #[test]
    fn timer_triggers_combines_repeat() {
        let mut t = BTreeMap::new();
        t.insert("OnBootSec".to_string(), vec!["2min".to_string()]);
        t.insert("OnUnitActiveSec".to_string(), vec!["15min".to_string()]);
        let res = timer_triggers(&t, true);
        assert_eq!(res.len(), 1);
        assert_eq!(
            res[0].0,
            "At system startup (delay 2 minutes) - After triggered, repeat every 15 minutes indefinitely."
        );
        assert_eq!(res[0].1, "OnBootSec=2min; OnUnitActiveSec=15min");
    }

    #[test]
    fn cron_next_computes_future_timestamp() {
        let base = mktime_local(2026, 6, 15, 10, 0, 0).unwrap();
        let nxt = cron_next("30 10 * * *", Some(base)).unwrap().unwrap();
        let expected = mktime_local(2026, 6, 15, 10, 30, 0).unwrap();
        assert!((nxt - expected).abs() < 1.0);
        assert_eq!(cron_next("@reboot", Some(base)).unwrap(), None);
    }

    /// Non-ASCII day names (typed or found in a unit file) used to panic by byte-slicing
    /// inside the first multi-byte character.
    #[test]
    fn non_ascii_day_names_do_not_panic() {
        for expr in ["Пн *-*-* 10:00", "Пнд..Птн *-*-* 08:00", "Вт,Mon 09:00", "é *-*-* 1:00", "Mo"] {
            let _ = calendar_text(expr);
            let _ = split_calendar(expr);
        }
        assert!(!calendar_text("Mon *-*-* 10:00").is_empty());
    }
}
