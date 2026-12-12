//! Duration parsing and formatting matching `nfua_clock/durations.py` 1:1.

use nfua_common_rs::i18n;

pub const MAX_SECS: u64 = 7 * 24 * 3600;

fn unit_seconds(u: &str) -> Option<f64> {
    match u {
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1.0),
        _ => None,
    }
}

/// Parse human duration string into whole seconds (`1..=MAX_SECS`).
/// Examples: `"5m"` -> 300, `"1:30"` -> 90, `"1h20m"` -> 4800, `"90s"` -> 90,
/// `"5"` -> 300 (bare number = minutes), `"2.5 min"` -> 150, `"1:02:03"` -> 3723.
pub fn parse(text: &str) -> Result<u64, String> {
    let t = text.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Err("no length given".into());
    }

    let secs_f: f64 = if is_bare_number(&t) {
        let v: f64 = t
            .replace(',', ".")
            .parse()
            .map_err(|_| format!("not a length of time: '{text}' (e.g. 5m, 1:30, 90s, 1h20m)"))?;
        v * 60.0
    } else if t.contains(':') && t.chars().all(|c| c.is_ascii_digit() || c == ':') {
        let parts: Vec<&str> = t.split(':').collect();
        if parts.len() != 2 && parts.len() != 3 {
            return Err(format!(
                "not a length of time: '{text}' (e.g. 5m, 1:30, 90s, 1h20m)"
            ));
        }
        let mut nums = Vec::with_capacity(parts.len());
        for (idx, p) in parts.iter().enumerate() {
            if p.is_empty() || (idx > 0 && p.len() > 2) {
                return Err(format!(
                    "not a length of time: '{text}' (e.g. 5m, 1:30, 90s, 1h20m)"
                ));
            }
            let n: u64 = p.parse().map_err(|_| {
                format!("not a length of time: '{text}' (e.g. 5m, 1:30, 90s, 1h20m)")
            })?;
            if idx > 0 && n >= 60 {
                return Err("minutes and seconds after a colon go up to 59".into());
            }
            nums.push(n);
        }
        let mut acc = 0u64;
        for n in nums {
            acc = acc.saturating_mul(60).saturating_add(n);
        }
        acc as f64
    } else {
        parse_unit_parts(&t, text)?
    };

    if !secs_f.is_finite() {
        return Err("the length must be at most a week".into());
    }
    let rounded = secs_f.round();
    if rounded < 1.0 {
        return Err("the length must be at least one second".into());
    }
    if rounded > MAX_SECS as f64 {
        return Err("the length must be at most a week".into());
    }
    Ok(rounded as u64)
}

fn is_bare_number(t: &str) -> bool {
    let mut dot = false;
    let mut has_digit = false;
    for ch in t.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if (ch == '.' || ch == ',') && !dot {
            dot = true;
        } else {
            return false;
        }
    }
    has_digit && !t.ends_with('.') && !t.ends_with(',') && !t.starts_with('.') && !t.starts_with(',')
}

fn parse_unit_parts(t: &str, original: &str) -> Result<f64, String> {
    let bytes = t.as_bytes();
    let mut i = 0usize;
    let mut total = 0.0f64;
    let mut seen_h = false;
    let mut seen_m = false;
    let mut seen_s = false;
    let mut any = false;

    while i < bytes.len() {
        // Skip spaces, commas, and word "and"
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if t[i..].starts_with("and")
            && (i + 3 == bytes.len() || !bytes[i + 3].is_ascii_alphabetic())
        {
            i += 3;
            continue;
        }
        // Parse number
        let num_start = i;
        let mut dot = false;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_digit() {
                i += 1;
            } else if (c == b'.' || c == b',') && !dot && i > num_start {
                dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if i == num_start {
            return Err(format!(
                "not a length of time: '{original}' (e.g. 5m, 1:30, 90s, 1h20m)"
            ));
        }
        let num_str = &t[num_start..i];
        let val: f64 = num_str.replace(',', ".").parse().map_err(|_| {
            format!("not a length of time: '{original}' (e.g. 5m, 1:30, 90s, 1h20m)")
        })?;
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i == unit_start {
            return Err(format!(
                "not a length of time: '{original}' (e.g. 5m, 1:30, 90s, 1h20m)"
            ));
        }
        let unit = &t[unit_start..i];
        let mult = unit_seconds(unit)
            .ok_or_else(|| format!("unknown unit '{unit}' (use h, m or s)"))?;
        let seen = if mult == 3600.0 {
            &mut seen_h
        } else if mult == 60.0 {
            &mut seen_m
        } else {
            &mut seen_s
        };
        if *seen {
            return Err("a unit is given twice".into());
        }
        *seen = true;
        any = true;
        total += val * mult;
    }

    if !any {
        return Err(format!(
            "not a length of time: '{original}' (e.g. 5m, 1:30, 90s, 1h20m)"
        ));
    }
    Ok(total)
}

/// `'4:59'`, `'1:04:59'`. `up = true` rounds up (countdown shows `0:01` until the very end).
pub fn clock_text(secs: f64, up: bool) -> String {
    let s = if up {
        (secs - 1e-6).ceil().max(0.0) as u64
    } else {
        (secs + 1e-6).floor().max(0.0) as u64
    };
    let h = s / 3600;
    let rem = s % 3600;
    let m = rem / 60;
    let sec = rem % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// `'0:07.25'`, `'12:00.00'`, `'1:02:03.40'` (hundredths, rounded down).
pub fn stopwatch_text(secs: f64) -> String {
    let cs_total = (secs * 100.0 + 1e-6).floor().max(0.0) as u64;
    let s_total = cs_total / 100;
    let cs = cs_total % 100;
    let h = s_total / 3600;
    let rem = s_total % 3600;
    let m = rem / 60;
    let sec = rem % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}.{cs:02}")
    } else {
        format!("{m}:{sec:02}.{cs:02}")
    }
}

/// `'5 min'`, `'1 h 30 min'`, `'1 min 30 s'` (for preset labels and status lines).
pub fn human(secs: f64) -> String {
    let s = secs.round().max(0.0) as u64;
    let h = s / 3600;
    let rem = s % 3600;
    let m = rem / 60;
    let sec = rem % 60;
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h} h"));
    }
    if m > 0 {
        parts.push(format!("{m} min"));
    }
    if sec > 0 || parts.is_empty() {
        parts.push(format!("{sec} s"));
    }
    parts.join(" ")
}

/// Localized minute unit token extracted from `"+1 min"` (e.g. `"хв"` in Ukrainian).
pub fn min_unit() -> String {
    let tr = i18n::tr("+1 min");
    let stripped = tr.trim_start_matches("+1").trim();
    if stripped.is_empty() {
        "min".into()
    } else {
        stripped.to_string()
    }
}

/// Localized duration formatting for display text (UI presets, cards, notifications).
pub fn human_display(secs: f64) -> String {
    let raw = human(secs);
    if i18n::current_locale() == "en" {
        return raw;
    }
    let tr_exact = i18n::tr_dyn(&raw);
    if tr_exact.as_ref() != raw {
        return tr_exact.into_owned();
    }
    let s = secs.round().max(0.0) as u64;
    let h = s / 3600;
    let rem = s % 3600;
    let m = rem / 60;
    let sec = rem % 60;
    let min_tok = min_unit();
    let sec_tok = i18n::tr("s");
    if h == 1 && m == 0 && sec == 0 {
        return i18n::tr("1 hour").to_owned();
    }
    if h == 2 && m == 0 && sec == 0 {
        return i18n::tr("2 hours").to_owned();
    }
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h} h"));
    }
    if m > 0 {
        parts.push(format!("{m} {min_tok}"));
    }
    if sec > 0 || parts.is_empty() {
        parts.push(format!("{sec} {sec_tok}"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_durations() {
        assert_eq!(parse("5m").unwrap(), 300);
        assert_eq!(parse("90s").unwrap(), 90);
        assert_eq!(parse("1:30").unwrap(), 90);
        assert_eq!(parse("1h20m").unwrap(), 4800);
        assert_eq!(parse("5").unwrap(), 300);
        assert_eq!(parse("2.5 min").unwrap(), 150);
        assert_eq!(parse("1:02:03").unwrap(), 3723);
        assert!(parse("forever").is_err());
        assert!(parse("0s").is_err());
        assert!(parse("1:60").is_err());
        assert!(parse("5m 2m").is_err());
    }

    #[test]
    fn test_formatters() {
        assert_eq!(clock_text(299.1, true), "5:00");
        assert_eq!(clock_text(269.8, true), "4:30");
        assert_eq!(clock_text(3661.0, true), "1:01:01");
        assert_eq!(stopwatch_text(0.0), "0:00.00");
        assert_eq!(stopwatch_text(3.21), "0:03.21");
        assert_eq!(stopwatch_text(3723.40), "1:02:03.40");
        assert_eq!(human(300.0), "5 min");
        assert_eq!(human(90.0), "1 min 30 s");
        assert_eq!(human(5400.0), "1 h 30 min");
    }
}
