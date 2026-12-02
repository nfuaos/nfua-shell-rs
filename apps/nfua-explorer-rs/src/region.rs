//! Regional date, time, number, and size formatting matching `nfua_common.fmt` 1:1.
//!
//! Resolution priority (identical to `nfua_common/fmt.py`):
//! 1. `$NFUA_SHELL_REGION` pin (`"en_US"` or `"numbers:dates[:clock[:week_start]]"`)
//! 2. `$NFUA_SHELL_REGION_FILE`, else `$XDG_CONFIG_HOME/nfua/shell/region.json`
//!    (default `~/.config/nfua/shell/region.json`)
//! 3. Session environment (`LC_ALL` -> `LC_TIME` / `LC_NUMERIC` -> `LANG` -> `"C"`)
//!
//! Locale formats are queried thread-safely via POSIX `newlocale` + `nl_langinfo_l`
//! (never mutating the global process locale, zero subprocess overhead), with a clean
//! built-in fallback table for locales not installed on the host.

use nfua_common_rs::paths;
use serde_json::Value;
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};

const FILE_NAME: &str = "region.json";
const ENV_FILE: &str = "NFUA_SHELL_REGION_FILE";
const ENV_PIN: &str = "NFUA_SHELL_REGION";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionFmt {
    pub numbers: String,
    pub dates: String,
    pub date_pattern: String,
    pub time_pattern: String,
    pub twelve_hour: bool,
    pub am_pm: [String; 2],
    pub decimal: String,
    pub group: String,
    pub grouping: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSig {
    path: PathBuf,
    mtime_ns: Option<(i64, i64)>,
    size: u64,
    ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    pin: Option<String>,
    sig: Option<FileSig>,
    sys_num: String,
    sys_time: String,
}

struct CachedRegion {
    key: CacheKey,
    fmt: RegionFmt,
}

static CACHE: OnceLock<Mutex<Option<CachedRegion>>> = OnceLock::new();

fn cache_lock() -> &'static Mutex<Option<CachedRegion>> {
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn region_file() -> PathBuf {
    if let Ok(over) = env::var(ENV_FILE) {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    paths::shell_file(FILE_NAME)
}

fn file_sig(path: &Path) -> FileSig {
    match fs::metadata(path) {
        Ok(md) => FileSig {
            path: path.to_path_buf(),
            mtime_ns: Some((md.mtime(), md.mtime_nsec())),
            size: md.len(),
            ino: md.ino(),
        },
        Err(_) => FileSig {
            path: path.to_path_buf(),
            mtime_ns: None,
            size: 0,
            ino: 0,
        },
    }
}

fn normalize_locale_name(raw: &str) -> String {
    let base = raw
        .trim()
        .split('.')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .trim();
    if base.is_empty() || base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
        "C".to_string()
    } else {
        base.to_string()
    }
}

fn session_locale(category: &str) -> String {
    for key in ["LC_ALL", category, "LANG"] {
        if let Ok(v) = env::var(key) {
            if !v.trim().is_empty() {
                return normalize_locale_name(&v);
            }
        }
    }
    "C".to_string()
}

struct LocaleInfo {
    d_fmt: String,
    t_fmt: String,
    am_pm: [String; 2],
    decimal: String,
    group: String,
    grouping: Vec<usize>,
}

fn builtin_locale(name: &str) -> Option<LocaleInfo> {
    let mk = |d_fmt: &str, t_fmt: &str, am: &str, pm: &str, decimal: &str, group: &str| LocaleInfo {
        d_fmt: d_fmt.to_string(),
        t_fmt: t_fmt.to_string(),
        am_pm: [am.to_string(), pm.to_string()],
        decimal: decimal.to_string(),
        group: group.to_string(),
        grouping: if group.is_empty() { vec![] } else { vec![3] },
    };
    match name {
        "C" => Some(mk("%Y-%m-%d", "%T", "", "", ".", "")),
        "en_US" => Some(mk("%m/%d/%Y", "%r", "AM", "PM", ".", ",")),
        "en_GB" | "en_AU" | "en_NZ" | "en_IE" | "en_SG" | "en_HK" | "en_IN" => {
            Some(mk("%d/%m/%Y", "%T", "am", "pm", ".", ","))
        }
        "fr_FR" | "fr_BE" | "es_ES" | "it_IT" | "pt_PT" | "pt_BR" | "el_GR" => {
            Some(mk("%d/%m/%Y", "%T", "", "", ",", "\u{00a0}"))
        }
        "nl_NL" | "nl_BE" => Some(mk("%d-%m-%Y", "%T", "", "", ",", ".")),
        "uk_UA" | "pl_PL" | "cs_CZ" | "sk_SK" | "fi_FI" | "nb_NO" | "nn_NO" | "et_EE"
        | "ru_RU" | "be_BY" | "bg_BG" | "ro_RO" | "hr_HR" | "sr_RS" | "sl_SI" | "tr_TR"
        | "lv_LV" => Some(mk("%d.%m.%Y", "%T", "", "", ",", "\u{00a0}")),
        "de_DE" | "de_AT" => Some(mk("%d.%m.%Y", "%T", "", "", ",", ".")),
        "de_CH" | "fr_CH" | "it_CH" => Some(mk("%d.%m.%Y", "%T", "", "", ".", "'")),
        "en_DK" | "en_CA" | "en_ZA" | "sv_SE" | "lt_LT" | "hu_HU" | "ja_JP" | "zh_CN"
        | "ko_KR" => Some(mk("%Y-%m-%d", "%T", "", "", ".", ",")),
        _ => None,
    }
}

fn query_posix_locale(name: &str) -> Option<LocaleInfo> {
    if name == "C" || name.is_empty() {
        return None;
    }
    let candidates = [
        format!("{name}.UTF-8"),
        format!("{name}.utf8"),
        name.to_string(),
    ];

    let mut loc: libc::locale_t = ptr::null_mut();
    for cand in &candidates {
        let Ok(c_name) = CString::new(cand.as_str()) else {
            continue;
        };
        // SAFETY: `c_name` is a valid NUL-terminated C string; null base creates a fresh locale object.
        let handle = unsafe {
            libc::newlocale(
                libc::LC_TIME_MASK | libc::LC_NUMERIC_MASK,
                c_name.as_ptr(),
                ptr::null_mut(),
            )
        };
        if !handle.is_null() {
            loc = handle;
            break;
        }
    }
    if loc.is_null() {
        return None;
    }

    // SAFETY: `loc` is a valid non-null `locale_t` returned by `newlocale`;
    // `nl_langinfo_l` returns a valid NUL-terminated string owned by `loc`.
    let (raw_dfmt, raw_tfmt, raw_am, raw_pm, raw_dec, raw_grp) = unsafe {
        let to_s = |item: libc::nl_item| -> String {
            let p = libc::nl_langinfo_l(item, loc);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let res = (
            to_s(libc::D_FMT),
            to_s(libc::T_FMT),
            to_s(libc::AM_STR),
            to_s(libc::PM_STR),
            to_s(libc::RADIXCHAR),
            to_s(libc::THOUSEP),
        );
        libc::freelocale(loc);
        res
    };

    if raw_dfmt.is_empty() {
        return None;
    }

    // Match `nfua_common/fmt.py`: always expand 2-digit %y to 4-digit %Y,
    // and replace U+202F (narrow NBSP, absent in hard-pixel UI fonts) with U+00A0 (NBSP).
    let d_fmt = raw_dfmt.replace("%y", "%Y");
    let t_fmt = if raw_tfmt.is_empty() {
        "%T".to_string()
    } else {
        raw_tfmt
    };
    let decimal = if raw_dec.is_empty() {
        ".".to_string()
    } else {
        raw_dec
    };
    let group = raw_grp.replace('\u{202f}', "\u{00a0}");
    let grouping = if group.is_empty() { vec![] } else { vec![3] };

    Some(LocaleInfo {
        d_fmt,
        t_fmt,
        am_pm: [raw_am, raw_pm],
        decimal,
        group,
        grouping,
    })
}

fn lookup_locale(name: &str) -> Option<LocaleInfo> {
    if name == "C" {
        return builtin_locale("C");
    }
    query_posix_locale(name).or_else(|| builtin_locale(name))
}

fn resolve_locale(setting: &str, sys_name: &str) -> (String, LocaleInfo) {
    if setting != "system" && !setting.is_empty() {
        let norm = normalize_locale_name(setting);
        if let Some(info) = lookup_locale(&norm) {
            return (norm, info);
        }
    }
    let sys_norm = normalize_locale_name(sys_name);
    if let Some(info) = lookup_locale(&sys_norm) {
        return (sys_norm, info);
    }
    (
        "C".to_string(),
        builtin_locale("C").expect("builtin C locale exists"),
    )
}

fn valid_pattern_override(s: &str) -> bool {
    !s.is_empty() && s.contains('%') && s.len() <= 64 && !s.contains('\n')
}

/// Normalize human-readable date/time tokens (e.g. `DD.MM.YYYY`, `YYYY-MM-DD`, `HH:MM`)
/// or accept strftime patterns (`%d.%m.%Y`, `%H:%M`) directly.
fn normalize_date_override(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t.len() > 64 || t.contains('\n') {
        return String::new();
    }
    if t.contains('%') {
        return t.to_string();
    }
    let converted = t
        .replace("YYYY", "%Y")
        .replace("YY", "%y")
        .replace("MM", "%m")
        .replace("DD", "%d");
    if converted.contains('%') {
        converted
    } else {
        String::new()
    }
}

fn normalize_time_override(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t.len() > 64 || t.contains('\n') {
        return String::new();
    }
    if t.contains('%') {
        return t.to_string();
    }
    let converted = t
        .replace("HH", "%H")
        .replace("hh", "%I")
        .replace("MM", "%M")
        .replace("mm", "%M")
        .replace("SS", "%S")
        .replace("ss", "%S");
    if converted.contains('%') {
        converted
    } else {
        String::new()
    }
}

fn valid_sep_override(s: &str, allow_space: bool) -> bool {
    let mut chars = s.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    if ch.is_alphanumeric() || matches!(ch, '%' | '-' | '+' | '\n' | '\t') {
        return false;
    }
    if !allow_space && ch.is_whitespace() {
        return false;
    }
    true
}

#[derive(Default)]
struct RegionFileSettings {
    numbers: String,
    dates: String,
    clock: String,
    date_short: String,
    time_short: String,
    decimal: String,
    group: String,
}

fn read_settings_file(path: &Path) -> RegionFileSettings {
    let mut out = RegionFileSettings {
        numbers: "system".to_string(),
        dates: "system".to_string(),
        clock: "system".to_string(),
        ..Default::default()
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    let Some(obj) = val.as_object() else {
        return out;
    };
    if let Some(s) = obj.get("numbers").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            out.numbers = s.trim().to_string();
        }
    }
    if let Some(s) = obj.get("dates").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            out.dates = s.trim().to_string();
        }
    }
    if let Some(s) = obj.get("clock").and_then(Value::as_str) {
        if matches!(s.trim(), "system" | "12" | "24") {
            out.clock = s.trim().to_string();
        }
    }
    if let Some(s) = obj
        .get("date_short")
        .or_else(|| obj.get("date_format"))
        .and_then(Value::as_str)
    {
        let pat = normalize_date_override(s);
        if valid_pattern_override(&pat) {
            out.date_short = pat;
        }
    }
    if let Some(s) = obj
        .get("time_short")
        .or_else(|| obj.get("time_format"))
        .and_then(Value::as_str)
    {
        let pat = normalize_time_override(s);
        if valid_pattern_override(&pat) {
            out.time_short = pat;
        }
    }
    if let Some(s) = obj.get("decimal").and_then(Value::as_str) {
        if valid_sep_override(s, false) {
            out.decimal = s.to_string();
        }
    }
    if let Some(s) = obj
        .get("group")
        .or_else(|| obj.get("thousands_sep"))
        .and_then(Value::as_str)
    {
        if valid_sep_override(s, true) {
            out.group = s.replace('\u{202f}', "\u{00a0}");
        }
    }
    out
}

impl RegionFmt {
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        numbers_setting: &str,
        dates_setting: &str,
        clock_setting: &str,
        sys_num: &str,
        sys_time: &str,
        date_short_override: &str,
        time_short_override: &str,
        decimal_override: &str,
        group_override: &str,
    ) -> Self {
        let (numbers, n_info) = resolve_locale(numbers_setting, sys_num);
        let (dates, d_info) = resolve_locale(dates_setting, sys_time);

        let date_pattern = if valid_pattern_override(date_short_override) {
            date_short_override.to_string()
        } else {
            d_info.d_fmt
        };

        let mut twelve_hour = !d_info.am_pm[0].is_empty()
            && (d_info.t_fmt == "%r"
                || d_info.t_fmt.contains("%I")
                || d_info.t_fmt.contains("%l")
                || d_info.t_fmt.contains("%p")
                || d_info.t_fmt.contains("%P"));
        match clock_setting {
            "12" => twelve_hour = true,
            "24" => twelve_hour = false,
            _ => {}
        }
        let am_pm = if twelve_hour {
            if !d_info.am_pm[0].is_empty() && !d_info.am_pm[1].is_empty() {
                d_info.am_pm
            } else {
                ["AM".to_string(), "PM".to_string()]
            }
        } else {
            [String::new(), String::new()]
        };
        let time_pattern = if valid_pattern_override(time_short_override) {
            time_short_override.to_string()
        } else if twelve_hour {
            "%-I:%M %p".to_string()
        } else {
            "%H:%M".to_string()
        };

        let mut decimal = if valid_sep_override(decimal_override, false) {
            decimal_override.to_string()
        } else {
            n_info.decimal
        };
        if decimal.is_empty() {
            decimal = ".".to_string();
        }

        let mut group = if valid_sep_override(group_override, true) {
            group_override.replace('\u{202f}', "\u{00a0}")
        } else {
            n_info.group
        };
        let mut grouping = if !group.is_empty() {
            if n_info.grouping.is_empty() {
                vec![3]
            } else {
                n_info.grouping
            }
        } else {
            vec![]
        };
        if group == decimal {
            group.clear();
            grouping.clear();
        }

        Self {
            numbers,
            dates,
            date_pattern,
            time_pattern,
            twelve_hour,
            am_pm,
            decimal,
            group,
            grouping,
        }
    }

    /// Format a Unix timestamp in local time as `<short_date> <short_time>` (matching `nfua_common.fmt.datetime`).
    pub fn fmt_datetime(&self, ts: i64) -> String {
        if ts <= 0 {
            return String::new();
        }
        let mut t = ts as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: `localtime_r` writes into our stack-allocated `tm` thread-safely.
        let ok = unsafe { !libc::localtime_r(&mut t, &mut tm).is_null() };
        let (year, month, day, hour, min, sec) = if ok {
            (
                tm.tm_year + 1900,
                (tm.tm_mon + 1).clamp(1, 12),
                tm.tm_mday.clamp(1, 31),
                tm.tm_hour.clamp(0, 23),
                tm.tm_min.clamp(0, 59),
                tm.tm_sec.clamp(0, 59),
            )
        } else {
            (1970, 1, 1, 0, 0, 0)
        };
        let d = format_pattern(&self.date_pattern, year, month, day, hour, min, sec, &self.am_pm);
        let tm_s = format_pattern(&self.time_pattern, year, month, day, hour, min, sec, &self.am_pm);
        format!("{d} {}", tm_s.trim())
    }

    fn dress(&self, s: &str) -> String {
        let (sign, rest) = match s.strip_prefix('-') {
            Some(r) => ("-", r),
            None => ("", s),
        };
        let (whole_raw, frac_opt) = match rest.split_once('.') {
            Some((w, f)) => (w, Some(f)),
            None => (rest, None),
        };
        let whole = if !self.group.is_empty() && !self.grouping.is_empty() {
            let g0 = self.grouping[0];
            if whole_raw.len() > g0 {
                let bytes = whole_raw.as_bytes();
                let mut parts: Vec<&str> = Vec::new();
                let mut end = bytes.len();
                let mut gi = 0usize;
                while end > 0 {
                    let step = self.grouping[gi.min(self.grouping.len() - 1)];
                    let start = end.saturating_sub(step);
                    parts.push(&whole_raw[start..end]);
                    end = start;
                    gi += 1;
                }
                parts.reverse();
                parts.join(&self.group)
            } else {
                whole_raw.to_string()
            }
        } else {
            whole_raw.to_string()
        };

        let mut out = String::with_capacity(sign.len() + whole.len() + 8);
        out.push_str(sign);
        out.push_str(&whole);
        if let Some(frac) = frac_opt {
            out.push_str(&self.decimal);
            out.push_str(frac);
        }
        out
    }

    pub fn fmt_num(&self, n: u64) -> String {
        self.dress(&n.to_string())
    }

    /// Details view Size column: whole KB rounded up (`0 KB`, `1 KB`, `1\u{00a0}234 KB` / `1,234 KB`).
    pub fn fmt_kb(&self, bytes: u64) -> String {
        if bytes == 0 {
            return "0 KB".to_string();
        }
        let kb = bytes.div_ceil(1024);
        format!("{} KB", self.fmt_num(kb))
    }

    /// Compact size matching `nfua_common.fmt.size` 1:1 (three significant digits truncated,
    /// unit advances at `1000 * div`: e.g. `30,5 KB` in `uk_UA`, `30.5 KB` in `en_US`).
    pub fn fmt_size(&self, bytes: u64) -> String {
        const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB", "PB"];
        const STEP: u64 = 1024;
        if bytes < STEP {
            return format!("{bytes} {}", UNITS[0]);
        }
        let mut div: u128 = STEP as u128;
        let b128 = bytes as u128;
        for (idx, &unit) in UNITS[1..].iter().enumerate() {
            let is_last = idx + 2 == UNITS.len();
            if b128 < 1000 * div || is_last {
                let h = (b128 * 100 / div) as u64;
                let num_s = if h >= 10_000 {
                    self.dress(&(h / 100).to_string())
                } else if h >= 1_000 {
                    self.dress(&format!("{}.{}", h / 100, (h % 100) / 10))
                } else {
                    self.dress(&format!("{}.{:02}", h / 100, h % 100))
                };
                return format!("{num_s} {unit}");
            }
            div *= STEP as u128;
        }
        format!("{bytes} bytes")
    }

    pub fn fmt_bytes_full(&self, bytes: u64) -> String {
        format!("{} bytes", self.fmt_num(bytes))
    }
}

fn format_two(v: i32, flag: Option<char>, default_pad: char) -> String {
    match flag {
        Some('-') => v.to_string(),
        Some('_') => format!("{v:2}"),
        Some('0') => format!("{v:02}"),
        _ => {
            if default_pad == '_' {
                format!("{v:2}")
            } else {
                format!("{v:02}")
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn format_pattern(
    pattern: &str,
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    min: i32,
    sec: i32,
    am_pm: &[String; 2],
) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0usize;
    let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    let pm_idx = usize::from(hour >= 12);
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if ch != '%' || i >= chars.len() {
            out.push(ch);
            continue;
        }
        let mut flag: Option<char> = None;
        while i < chars.len() && matches!(chars[i], '-' | '_' | '0' | '^' | '#') {
            flag = Some(chars[i]);
            i += 1;
        }
        if i + 1 < chars.len() && matches!(chars[i], 'E' | 'O') {
            i += 1;
        }
        let spec = if i < chars.len() {
            let c = chars[i];
            i += 1;
            c
        } else {
            '%'
        };
        match spec {
            'Y' => out.push_str(&format!("{year:04}")),
            'y' => out.push_str(&format!("{:02}", year.rem_euclid(100))),
            'C' => out.push_str(&format!("{:02}", year.div_euclid(100))),
            'm' => out.push_str(&format_two(month, flag, '0')),
            'd' => out.push_str(&format_two(day, flag, '0')),
            'e' => out.push_str(&format_two(day, flag, '_')),
            'H' => out.push_str(&format_two(hour, flag, '0')),
            'k' => out.push_str(&format_two(hour, flag, '_')),
            'I' => out.push_str(&format_two(h12, flag, '0')),
            'l' => out.push_str(&format_two(h12, flag, '_')),
            'M' => out.push_str(&format_two(min, flag, '0')),
            'S' => out.push_str(&format_two(sec, flag, '0')),
            'p' => out.push_str(&am_pm[pm_idx]),
            'P' => out.push_str(&am_pm[pm_idx].to_lowercase()),
            'F' => out.push_str(&format!("{year:04}-{month:02}-{day:02}")),
            'D' => out.push_str(&format!(
                "{month:02}/{day:02}/{:02}",
                year.rem_euclid(100)
            )),
            'R' => out.push_str(&format!("{hour:02}:{min:02}")),
            'T' => out.push_str(&format!("{hour:02}:{min:02}:{sec:02}")),
            '%' => out.push('%'),
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
}

fn compute_current() -> (CacheKey, RegionFmt) {
    let pin = env::var(ENV_PIN).ok().filter(|s| !s.trim().is_empty());
    let sys_num = session_locale("LC_NUMERIC");
    let sys_time = session_locale("LC_TIME");

    if let Some(ref p) = pin {
        let mut parts = p.split(':');
        let n = parts.next().unwrap_or("system").trim();
        let d = parts.next().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(n);
        let clk = parts.next().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("system");
        let fmt = RegionFmt::from_parts(n, d, clk, &sys_num, &sys_time, "", "", "", "");
        let key = CacheKey {
            pin,
            sig: None,
            sys_num,
            sys_time,
        };
        return (key, fmt);
    }

    let path = region_file();
    let sig = file_sig(&path);
    let settings = read_settings_file(&path);
    let fmt = RegionFmt::from_parts(
        &settings.numbers,
        &settings.dates,
        &settings.clock,
        &sys_num,
        &sys_time,
        &settings.date_short,
        &settings.time_short,
        &settings.decimal,
        &settings.group,
    );
    let key = CacheKey {
        pin: None,
        sig: Some(sig),
        sys_num,
        sys_time,
    };
    (key, fmt)
}

pub fn current() -> RegionFmt {
    let pin = env::var(ENV_PIN).ok().filter(|s| !s.trim().is_empty());
    let sys_num = session_locale("LC_NUMERIC");
    let sys_time = session_locale("LC_TIME");
    let sig = if pin.is_none() {
        Some(file_sig(&region_file()))
    } else {
        None
    };
    let want = CacheKey {
        pin,
        sig,
        sys_num,
        sys_time,
    };

    let mut guard = cache_lock().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref cached) = *guard {
        if cached.key == want {
            return cached.fmt.clone();
        }
    }
    let (key, fmt) = compute_current();
    *guard = Some(CachedRegion {
        key,
        fmt: fmt.clone(),
    });
    fmt
}

pub fn fmt_datetime(ts: i64) -> String {
    current().fmt_datetime(ts)
}

pub fn fmt_num(n: u64) -> String {
    current().fmt_num(n)
}

pub fn fmt_kb(bytes: u64) -> String {
    current().fmt_kb(bytes)
}

pub fn fmt_size(bytes: u64) -> String {
    current().fmt_size(bytes)
}

pub fn fmt_bytes_full(bytes: u64) -> String {
    current().fmt_bytes_full(bytes)
}
