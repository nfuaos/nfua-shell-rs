//! Formatting helpers matching `nfua_common.fmt` (sizes, numbers, dates, timestamps).

use std::time::{SystemTime, UNIX_EPOCH};

const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB", "PB"];

/// Current Unix epoch timestamp as `f64` seconds.
pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Broken-down local time (`libc::localtime_r`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTm {
    pub year: i32,
    pub month: u32,  // 1..=12
    pub day: u32,    // 1..=31
    pub hour: u32,   // 0..=23
    pub min: u32,    // 0..=59
    pub sec: u32,    // 0..=59
    pub wday: u32,   // 0=Sun..6=Sat
    pub yday: u32,   // 0..=365
}

impl LocalTm {
    pub fn from_unix(secs: i64) -> Self {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let t = secs as libc::time_t;
        unsafe {
            libc::localtime_r(&t, &mut tm);
        }
        Self {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1).clamp(1, 12) as u32,
            day: tm.tm_mday.clamp(1, 31) as u32,
            hour: tm.tm_hour.clamp(0, 23) as u32,
            min: tm.tm_min.clamp(0, 59) as u32,
            sec: tm.tm_sec.clamp(0, 59) as u32,
            wday: tm.tm_wday.clamp(0, 6) as u32,
            yday: tm.tm_yday.clamp(0, 365) as u32,
        }
    }

    /// Convert local date/time components back to Unix epoch seconds via `libc::mktime`.
    pub fn to_unix(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<i64> {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month as i32 - 1;
        tm.tm_mday = day as i32;
        tm.tm_hour = hour as i32;
        tm.tm_min = min as i32;
        tm.tm_sec = sec as i32;
        tm.tm_isdst = -1;
        let t = unsafe { libc::mktime(&mut tm) };
        if t == -1 {
            None
        } else {
            Some(t as i64)
        }
    }

    /// ISO weekday: 0 = Monday .. 6 = Sunday (matching Python `datetime.weekday()`).
    pub fn weekday_mon0(self) -> usize {
        match self.wday {
            0 => 6,
            w => (w - 1) as usize,
        }
    }

    /// ISO week year and week number `(iso_year, iso_week)` matching `datetime.date.isocalendar()`.
    pub fn iso_week(self) -> (i32, u32) {
        let doy = self.yday as i32 + 1;
        let dow = self.weekday_mon0() as i32 + 1; // 1=Mon..7=Sun
        let w = (doy - dow + 10) / 7;
        if w < 1 {
            let prev_year = self.year - 1;
            let prev_weeks = iso_weeks_in_year(prev_year);
            (prev_year, prev_weeks)
        } else if w > iso_weeks_in_year(self.year) as i32 {
            (self.year + 1, 1)
        } else {
            (self.year, w as u32)
        }
    }
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn iso_weeks_in_year(y: i32) -> u32 {
    // Jan 1 day of week using Sakamoto's algorithm (0=Sun..6=Sat)
    let jan1_wday = sakamoto_wday(y, 1, 1);
    let jan1_iso = if jan1_wday == 0 { 7 } else { jan1_wday };
    if jan1_iso == 4 || (jan1_iso == 3 && is_leap(y)) {
        53
    } else {
        52
    }
}

fn sakamoto_wday(mut y: i32, m: i32, d: i32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    if m < 3 {
        y -= 1;
    }
    ((y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + d).rem_euclid(7)) as u32
}

/// Group digits in integer part with commas: `1234567` -> `"1,234,567"`.
pub fn group_digits(s: &str) -> String {
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else {
        (false, s)
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let bytes = int_part.as_bytes();
    let mut out = String::with_capacity(s.len() + bytes.len() / 3);
    if neg {
        out.push('-');
    }
    for (idx, &b) in bytes.iter().enumerate() {
        let rem = bytes.len() - idx;
        if idx > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    if let Some(f) = frac_part {
        out.push('.');
        out.push_str(f);
    }
    out
}

/// Format an integer count with grouping (`fmt.num(n)`).
pub fn fmt_int(n: i64) -> String {
    group_digits(&n.to_string())
}

/// Format a float with fixed decimal places (`fmt.num(v, decimals)`).
pub fn fmt_num_dec(v: f64, decimals: usize) -> String {
    let raw = format!("{v:.decimals$}");
    let clean = if raw == "-0" || raw.starts_with("-0.") && raw.chars().skip(1).all(|c| c == '0' || c == '.') {
        raw.trim_start_matches('-').to_string()
    } else {
        raw
    };
    group_digits(&clean)
}

/// Classic 3-significant-digit byte size formatting matching `nfua_common.fmt.size`:
/// `'0 bytes'`, `'18 bytes'`, `'195 KB'`, `'30.5 GB'`, `'1.13 GB'`.
pub fn fmt_size(bytes: u64) -> String {
    let step: u64 = 1024;
    if bytes < step {
        return format!("{bytes} {}", UNITS[0]);
    }
    let mut div: u128 = step as u128;
    let n = bytes as u128;
    for (i, &unit) in UNITS[1..].iter().enumerate() {
        let is_last = i + 2 == UNITS.len();
        if n < 1000 * div || is_last {
            let h = (n * 100) / div;
            let num_str = if h >= 10_000 {
                group_digits(&(h / 100).to_string())
            } else if h >= 1_000 {
                group_digits(&format!("{}.{}", h / 100, (h % 100) / 10))
            } else {
                group_digits(&format!("{}.{:02}", h / 100, h % 100))
            };
            return format!("{num_str} {unit}");
        }
        div *= step as u128;
    }
    format!("{bytes} bytes")
}

/// Format date as `MM/DD/YYYY` (`en_US` standard matching `nfua_common.fmt.date`).
pub fn fmt_date(unix: f64) -> String {
    let tm = LocalTm::from_unix(unix.floor() as i64);
    format!("{:02}/{:02}/{:04}", tm.month, tm.day, tm.year)
}

/// Format time as `h:mm AM/PM` or `h:mm:ss AM/PM` matching `nfua_common.fmt.time`.
pub fn fmt_time(unix: f64, long: bool) -> String {
    let tm = LocalTm::from_unix(unix.floor() as i64);
    let h12 = match tm.hour % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if tm.hour < 12 { "AM" } else { "PM" };
    if long {
        format!("{h12}:{:02}:{:02} {ampm}", tm.min, tm.sec)
    } else {
        format!("{h12}:{:02} {ampm}", tm.min)
    }
}

/// Format datetime as `MM/DD/YYYY h:mm AM/PM`.
pub fn fmt_datetime(unix: f64) -> String {
    format!("{} {}", fmt_date(unix), fmt_time(unix, false))
}

/// Format version datetime to the second (`MM/DD/YYYY h:mm:ss AM/PM`).
pub fn fmt_vtime(unix: Option<f64>, fallback_name: &str) -> String {
    match unix {
        Some(t) if t > 0.0 => format!("{} {}", fmt_date(t), fmt_time(t, true)),
        _ => fallback_name.to_string(),
    }
}

/// Format `when_text(t)`: `"Never"` when absent, else `fmt_datetime(t)`.
pub fn fmt_when_text(unix: Option<f64>) -> String {
    match unix {
        Some(t) if t > 0.0 => fmt_datetime(t),
        _ => "Never".to_string(),
    }
}

/// Format local ISO 8601 seconds (`YYYY-MM-DDTHH:MM:SS`).
pub fn fmt_iso_seconds(unix: f64) -> String {
    let tm = LocalTm::from_unix(unix.floor() as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.year, tm.month, tm.day, tm.hour, tm.min, tm.sec
    )
}

/// Format local ISO 8601 minutes (`YYYY-MM-DDTHH:MM`).
pub fn fmt_iso_minutes(unix: f64) -> String {
    let tm = LocalTm::from_unix(unix.floor() as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        tm.year, tm.month, tm.day, tm.hour, tm.min
    )
}

/// Format snapshot stamp `YYYY-MM-DD_HHMMSS` in local time.
pub fn format_stamp(unix: Option<f64>) -> String {
    let secs = unix.unwrap_or_else(now_unix).floor() as i64;
    let tm = LocalTm::from_unix(secs);
    format!(
        "{:04}-{:02}-{:02}_{:02}{:02}{:02}",
        tm.year, tm.month, tm.day, tm.hour, tm.min, tm.sec
    )
}

/// Parse snapshot stamp `YYYY-MM-DD_HHMMSS` in local time into Unix epoch seconds.
pub fn parse_stamp(name: &str) -> Option<f64> {
    if name.len() != 17 {
        return None;
    }
    let b = name.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'_' {
        return None;
    }
    let year: i32 = name[0..4].parse().ok()?;
    let month: u32 = name[5..7].parse().ok()?;
    let day: u32 = name[8..10].parse().ok()?;
    let hour: u32 = name[11..13].parse().ok()?;
    let min: u32 = name[13..15].parse().ok()?;
    let sec: u32 = name[15..17].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    LocalTm::to_unix(year, month, day, hour, min, sec).map(|s| s as f64)
}

/// True if `name` matches `^\d{4}-\d\d-\d\d_\d{6}$`.
pub fn is_version_name(name: &str) -> bool {
    if name.len() != 17 {
        return false;
    }
    let b = name.as_bytes();
    b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4] == b'-'
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[7] == b'-'
        && b[8..10].iter().all(|c| c.is_ascii_digit())
        && b[10] == b'_'
        && b[11..17].iter().all(|c| c.is_ascii_digit())
}

/// Parse an RFC3339 / ISO-8601 timestamp from restic (`2026-11-19T19:00:00.123456789+02:00` or `Z`).
pub fn parse_iso_timestamp(text: &str) -> Option<f64> {
    let s = text.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    let rest = &s[19..];

    // Strip fractional seconds if present.
    let (frac_secs, tz_part) = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        let frac_str = &after_dot[..digits_end.min(9)];
        let frac = if frac_str.is_empty() {
            0.0
        } else {
            let val: f64 = frac_str.parse().unwrap_or(0.0);
            val / 10_f64.powi(frac_str.len() as i32)
        };
        (frac, &after_dot[digits_end..])
    } else {
        (0.0, rest)
    };

    if tz_part.is_empty() {
        // Local time
        let base = LocalTm::to_unix(
            year as i32,
            month as u32,
            day as u32,
            hour as u32,
            min as u32,
            sec as u32,
        )?;
        return Some(base as f64 + frac_secs);
    }

    let tz_offset_secs: i64 = if tz_part == "Z" || tz_part == "z" {
        0
    } else if tz_part.len() >= 6 && (tz_part.starts_with('+') || tz_part.starts_with('-')) {
        let sign = if tz_part.starts_with('-') { -1 } else { 1 };
        let th: i64 = tz_part.get(1..3)?.parse().ok()?;
        let tm: i64 = tz_part.get(4..6)?.parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let utc = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    Some(utc as f64 + frac_secs)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}
