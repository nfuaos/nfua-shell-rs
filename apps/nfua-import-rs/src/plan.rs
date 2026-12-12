//! Grouping, folder patterns, plan summary JSON, and locale-consistent human formatting.

use crate::devices::Device;
use crate::media::{self, Bundle, ScannedFile};
use crate::settings::{self, Destinations, Settings};
use crate::state::{self, State};
use nfua_common_rs::i18n;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;

pub const GAPS: &[f64] = &[0.5, 1.0, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 24.0, 48.0, 72.0, 168.0, 0.0];

#[derive(Debug, Clone)]
pub struct Group {
    pub index: usize,
    pub start: f64,
    pub end: f64,
    pub name: String,
    pub bundles: Vec<Bundle>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub device: Device,
    pub groups: Vec<Group>,
    pub last_import: Option<f64>,
    pub dest: Destinations,
}

pub fn local_tm(ts: f64) -> libc::tm {
    let sec = ts.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&sec, &mut tm);
    }
    tm
}

pub fn local_ymd(ts: f64) -> (i32, i32, i32) {
    let tm = local_tm(ts);
    (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

pub fn is_new(b: &Bundle, imported: &HashSet<String>) -> bool {
    !b.files
        .iter()
        .all(|f| imported.contains(&state::item_key(&f.rel, f.size)))
}

pub fn make_groups(bundles: Vec<Bundle>, gap_hours: f64) -> Vec<Group> {
    let mut seq = bundles;
    seq.sort_by(|a, b| {
        a.time
            .partial_cmp(&b.time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.key.cmp(&b.key))
    });

    let mut groups: Vec<Group> = Vec::new();
    for b in seq {
        let split = if let Some(cur) = groups.last() {
            if gap_hours > 0.0 {
                b.time - cur.end > gap_hours * 3600.0
            } else {
                local_ymd(b.time) != local_ymd(cur.end)
            }
        } else {
            true
        };
        if split {
            groups.push(Group {
                index: 0,
                start: b.time,
                end: b.time,
                name: String::new(),
                bundles: vec![b],
            });
        } else if let Some(cur) = groups.last_mut() {
            cur.end = b.time;
            cur.bundles.push(b);
        }
    }

    groups.reverse();
    for (i, g) in groups.iter_mut().enumerate() {
        g.index = i + 1;
        g.bundles.sort_by(|a, b| {
            b.time
                .partial_cmp(&a.time)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.key.cmp(&a.key))
        });
    }
    groups
}

fn clean_part(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    collapsed
        .trim_matches(|c: char| matches!(c, ' ' | '_' | '-' | '.' | ','))
        .trim()
        .to_string()
}

pub fn folder_name(pattern: &str, start: f64, name: &str) -> String {
    let tm = local_tm(start);
    let clean_name: String = name
        .trim()
        .chars()
        .map(|c| {
            if (c as u32) < 0x20
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let yyyy = format!("{:04}", tm.tm_year + 1900);
    let yy = format!("{:02}", (tm.tm_year + 1900).rem_euclid(100));
    let mm = format!("{:02}", tm.tm_mon + 1);
    let dd = format!("{:02}", tm.tm_mday);

    // Token replacement in one pass (so `YYYY` is matched before `YY`, and `Name` doesn't get re-expanded)
    let mut out = String::with_capacity(pattern.len() + clean_name.len() + 16);
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if pattern[i..].starts_with("YYYY") {
            out.push_str(&yyyy);
            i += 4;
        } else if pattern[i..].starts_with("YY") {
            out.push_str(&yy);
            i += 2;
        } else if pattern[i..].starts_with("MM") {
            out.push_str(&mm);
            i += 2;
        } else if pattern[i..].starts_with("DD") {
            out.push_str(&dd);
            i += 2;
        } else if pattern[i..].starts_with("Name") {
            out.push_str(&clean_name);
            i += 4;
        } else {
            let ch = pattern[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    let parts: Vec<String> = out
        .split('/')
        .map(clean_part)
        .filter(|p| !p.is_empty() && p != "." && p != "..")
        .collect();
    if parts.is_empty() {
        format!("{yyyy}-{mm}-{dd}")
    } else {
        parts.join("/")
    }
}

pub fn targets(group: &Group, s: &Settings, dest: &Destinations) -> Destinations {
    let pat = if s.pattern.is_empty() {
        settings::DEFAULT_PATTERN
    } else {
        &s.pattern
    };
    let sub = folder_name(pat, group.start, &group.name);
    let mut photo = dest.photo.clone();
    let mut video = dest.video.clone();
    for seg in sub.split('/') {
        photo.push(seg);
        video.push(seg);
    }
    Destinations { photo, video }
}

pub fn build(dev: Device, files: &[ScannedFile], s: &Settings, st: &State, all_items: bool) -> Plan {
    let imported = st.imported_keys(&dev.id);
    let mut bl = media::bundles(files);
    for b in &mut bl {
        b.is_new = is_new(b, &imported);
        b.selected = b.is_new || all_items || !s.only_new;
    }
    let groups = make_groups(bl, s.gap_hours);
    Plan {
        last_import: st.last_import(&dev.id),
        device: dev,
        groups,
        dest: settings::destinations(s),
    }
}

pub fn selected_count(plan: &Plan) -> usize {
    plan.groups
        .iter()
        .flat_map(|g| g.bundles.iter())
        .filter(|b| b.selected)
        .count()
}

pub fn selected_size(plan: &Plan) -> u64 {
    plan.groups
        .iter()
        .flat_map(|g| g.bundles.iter())
        .filter(|b| b.selected)
        .map(|b| b.size)
        .sum()
}

pub fn total_items(plan: &Plan) -> usize {
    plan.groups.iter().map(|g| g.bundles.len()).sum()
}

pub fn total_new(plan: &Plan) -> usize {
    plan.groups
        .iter()
        .flat_map(|g| g.bundles.iter())
        .filter(|b| b.is_new)
        .count()
}

pub fn summary_json(plan: &Plan, s: &Settings) -> Value {
    let mut gs = Vec::with_capacity(plan.groups.len());
    for g in &plan.groups {
        let tg = targets(g, s, &plan.dest);
        let new_cnt = g.bundles.iter().filter(|b| b.is_new).count();
        let sel_cnt = g.bundles.iter().filter(|b| b.selected).count();
        let photos = g.bundles.iter().filter(|b| b.kind == "photo").count();
        let videos = g.bundles.iter().filter(|b| b.kind == "video").count();
        let size: u64 = g.bundles.iter().map(|b| b.size).sum();
        let bs: Vec<Value> = g
            .bundles
            .iter()
            .map(|b| {
                json!({
                    "key": b.key,
                    "kind": b.kind,
                    "new": b.is_new,
                    "selected": b.selected,
                    "time": b.time,
                    "time_from": b.time_src,
                    "live": b.live,
                    "files": b.files.iter().map(|f| f.rel.clone()).collect::<Vec<_>>(),
                    "size": b.size,
                })
            })
            .collect();
        gs.push(json!({
            "index": g.index,
            "start": g.start,
            "end": g.end,
            "name": g.name,
            "items": g.bundles.len(),
            "new": new_cnt,
            "selected": sel_cnt,
            "photos": photos,
            "videos": videos,
            "size": size,
            "folder_photo": tg.photo.to_string_lossy(),
            "folder_video": tg.video.to_string_lossy(),
            "bundles": bs,
        }));
    }
    let gap_val = if (s.gap_hours - s.gap_hours.trunc()).abs() < 1e-9 {
        json!(s.gap_hours as i64)
    } else {
        json!(s.gap_hours)
    };
    json!({
        "device": {
            "id": plan.device.id,
            "name": plan.device.name,
            "kind": plan.device.kind,
            "uri": plan.device.uri,
            "path": plan.device.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "locked": plan.device.locked,
        },
        "last_import": plan.last_import,
        "destinations": plan.dest.to_json(),
        "pattern": s.pattern,
        "gap_hours": gap_val,
        "delete_after": s.delete_after,
        "items": total_items(plan),
        "new": total_new(plan),
        "selected": selected_count(plan),
        "selected_size": selected_size(plan),
        "groups": gs,
    })
}

// ---- Formatting helpers matching `nfua_common.fmt` -------------------------

pub fn fmt_num_u64(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn fmt_num_f64(v: f64) -> String {
    if (v - v.trunc()).abs() < 1e-9 && v >= 0.0 {
        fmt_num_u64(v as u64)
    } else {
        format!("{v:.1}")
    }
}

#[allow(dead_code)]
pub fn plural(n: usize, one: &str, many: Option<&str>) -> String {
    if n == 1 {
        format!("{} {one}", fmt_num_u64(n as u64))
    } else if let Some(m) = many {
        format!("{} {m}", fmt_num_u64(n as u64))
    } else {
        format!("{} {one}s", fmt_num_u64(n as u64))
    }
}

pub fn fmt_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} {}", if bytes == 1 { "byte" } else { "bytes" });
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut val = bytes as f64 / 1024.0;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    if val < 10.0 {
        format!("{val:.2} {}", units[idx])
    } else if val < 100.0 {
        format!("{val:.1} {}", units[idx])
    } else {
        format!("{:.0} {}", val, units[idx])
    }
}

const WEEKDAYS: &[&str] = &[
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: &[&str] = &[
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
const MONTHS_SHORT: &[&str] = &[
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn fmt_date(ts: f64, long: bool) -> String {
    let tm = local_tm(ts);
    let y = tm.tm_year + 1900;
    let m = (tm.tm_mon as usize).min(11);
    let d = tm.tm_mday;
    if long {
        let wd = (tm.tm_wday as usize).min(6);
        format!("{}, {} {}, {}", WEEKDAYS[wd], MONTHS[m], d, y)
    } else {
        format!("{} {}, {}", MONTHS_SHORT[m], d, y)
    }
}

pub fn fmt_time(ts: f64) -> String {
    let tm = local_tm(ts);
    let h24 = tm.tm_hour;
    let (h12, ampm) = match h24 {
        0 => (12, "AM"),
        1..=11 => (h24, "AM"),
        12 => (12, "PM"),
        _ => (h24 - 12, "PM"),
    };
    format!("{h12}:{:02} {ampm}", tm.tm_min)
}

pub fn fmt_datetime(ts: f64) -> String {
    format!("{}, {}", fmt_date(ts, false), fmt_time(ts))
}

pub fn group_heading(g: &Group) -> String {
    if local_ymd(g.start) == local_ymd(g.end) {
        if g.end - g.start >= 60.0 {
            format!(
                "{}, {} – {}",
                fmt_date(g.start, true),
                fmt_time(g.start),
                fmt_time(g.end)
            )
        } else {
            format!("{}, {}", fmt_date(g.start, true), fmt_time(g.start))
        }
    } else {
        format!("{} – {}", fmt_date(g.start, false), fmt_date(g.end, false))
    }
}

pub fn gap_text(v: f64) -> String {
    if v <= 0.0 {
        return "one group per day".to_string();
    }
    if v < 1.0 {
        return format!("new group after {} minutes", fmt_num_u64((v * 60.0).round() as u64));
    }
    if v >= 48.0 && (v % 24.0).abs() < 1e-9 {
        return format!("new group after {} days", fmt_num_u64((v / 24.0).round() as u64));
    }
    if (v - 1.0).abs() < 1e-9 {
        "new group after 1 hour".to_string()
    } else {
        format!("new group after {} hours", fmt_num_f64(v))
    }
}

pub fn uk_plural(n: usize, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let m100 = n % 100;
    let m10 = n % 10;
    if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    }
}

pub fn plural_uk(n: usize, one: &'static str, few: &'static str, many: &'static str) -> String {
    format!("{} {}", fmt_num_u64(n as u64), uk_plural(n, one, few, many))
}

#[inline]
pub(crate) fn tr_tpl(en: &'static str, uk_fallback: &'static str) -> &'static str {
    let translated = i18n::tr(en);
    if translated == en && i18n::current_locale() == "uk" {
        uk_fallback
    } else {
        translated
    }
}

pub fn fmt_size_ui(bytes: u64) -> String {
    let loc = i18n::current_locale();
    if loc == "en" {
        return fmt_size(bytes);
    }
    if bytes < 1024 {
        if loc == "uk" {
            return format!(
                "{bytes} {}",
                uk_plural(bytes as usize, "байт", "байти", "байтів")
            );
        }
        return if bytes == 1 {
            tr_tpl("1 byte", "1 байт").to_string()
        } else {
            tr_tpl("{0} bytes", "{0} байтів").replace("{0}", &bytes.to_string())
        };
    }
    let units = [
        tr_tpl("KB", "КБ"),
        tr_tpl("MB", "МБ"),
        tr_tpl("GB", "ГБ"),
        tr_tpl("TB", "ТБ"),
    ];
    let mut val = bytes as f64 / 1024.0;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    if val < 10.0 {
        format!("{val:.2} {}", units[idx])
    } else if val < 100.0 {
        format!("{val:.1} {}", units[idx])
    } else {
        format!("{:.0} {}", val, units[idx])
    }
}

const MONTHS_UK_GEN: &[&str] = &[
    "січня",
    "лютого",
    "березня",
    "квітня",
    "травня",
    "червня",
    "липня",
    "серпня",
    "вересня",
    "жовтня",
    "листопада",
    "грудня",
];

pub fn fmt_date_ui(ts: f64, long: bool) -> String {
    let loc = i18n::current_locale();
    if loc == "en" {
        return fmt_date(ts, long);
    }
    let tm = local_tm(ts);
    let y = tm.tm_year + 1900;
    let m = (tm.tm_mon as usize).min(11);
    let d = tm.tm_mday;
    if loc == "uk" {
        if long {
            let wd = (tm.tm_wday as usize).min(6);
            format!("{}, {d} {} {y}", i18n::tr(WEEKDAYS[wd]), MONTHS_UK_GEN[m])
        } else {
            format!("{d} {} {y}", i18n::tr(MONTHS_SHORT[m]).to_lowercase())
        }
    } else if long {
        let wd = (tm.tm_wday as usize).min(6);
        format!(
            "{}, {} {}, {}",
            i18n::tr(WEEKDAYS[wd]),
            i18n::tr(MONTHS[m]),
            d,
            y
        )
    } else {
        format!("{} {}, {}", i18n::tr(MONTHS_SHORT[m]), d, y)
    }
}

pub fn fmt_time_ui(ts: f64) -> String {
    if i18n::current_locale() == "en" {
        return fmt_time(ts);
    }
    let tm = local_tm(ts);
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub fn fmt_datetime_ui(ts: f64) -> String {
    if i18n::current_locale() == "en" {
        return fmt_datetime(ts);
    }
    format!("{}, {}", fmt_date_ui(ts, false), fmt_time_ui(ts))
}

pub fn group_heading_ui(g: &Group) -> String {
    if i18n::current_locale() == "en" {
        return group_heading(g);
    }
    if local_ymd(g.start) == local_ymd(g.end) {
        if g.end - g.start >= 60.0 {
            format!(
                "{}, {} – {}",
                fmt_date_ui(g.start, true),
                fmt_time_ui(g.start),
                fmt_time_ui(g.end)
            )
        } else {
            format!("{}, {}", fmt_date_ui(g.start, true), fmt_time_ui(g.start))
        }
    } else {
        format!(
            "{} – {}",
            fmt_date_ui(g.start, false),
            fmt_date_ui(g.end, false)
        )
    }
}

pub fn gap_text_ui(v: f64) -> String {
    let loc = i18n::current_locale();
    if loc == "en" {
        return gap_text(v);
    }
    if v <= 0.0 {
        return i18n::tr("one group per day").to_string();
    }
    if (v - 1.0).abs() < 1e-9 {
        return i18n::tr("new group after 1 hour").to_string();
    }
    if loc == "uk" {
        if v < 1.0 {
            let mins = (v * 60.0).round() as usize;
            return format!(
                "нова група через {}",
                plural_uk(mins, "хвилину", "хвилини", "хвилин")
            );
        }
        if v >= 48.0 && (v % 24.0).abs() < 1e-9 {
            let days = (v / 24.0).round() as usize;
            return format!("нова група через {}", plural_uk(days, "день", "дні", "днів"));
        }
        if (v - v.trunc()).abs() < 1e-9 && v >= 0.0 {
            let h = v.round() as usize;
            return format!(
                "нова група через {}",
                plural_uk(h, "годину", "години", "годин")
            );
        }
        return format!("нова група через {} години", fmt_num_f64(v));
    }
    if v < 1.0 {
        let mins = (v * 60.0).round() as usize;
        return if mins == 1 {
            tr_tpl("new group after 1 minute", "нова група через 1 хвилину").to_string()
        } else {
            tr_tpl("new group after {0} minutes", "нова група через {0} хвилин")
                .replace("{0}", &fmt_num_u64(mins as u64))
        };
    }
    if v >= 48.0 && (v % 24.0).abs() < 1e-9 {
        let days = (v / 24.0).round() as usize;
        return tr_tpl("new group after {0} days", "нова група через {0} днів")
            .replace("{0}", &fmt_num_u64(days as u64));
    }
    if (v - v.trunc()).abs() < 1e-9 && v >= 0.0 {
        let h = v.round() as usize;
        return tr_tpl("new group after {0} hours", "нова група через {0} годин")
            .replace("{0}", &fmt_num_u64(h as u64));
    }
    tr_tpl("new group after {0} hours", "нова група через {0} години")
        .replace("{0}", &fmt_num_f64(v))
}

pub fn gap_step_for(hours: f64) -> usize {
    if hours <= 0.0 {
        return GAPS.len() - 1;
    }
    let mut best_i = 0usize;
    let mut best_d = f64::INFINITY;
    for (i, &g) in GAPS[..GAPS.len() - 1].iter().enumerate() {
        let d = (g - hours).abs();
        if d < best_d {
            best_d = d;
            best_i = i;
        }
    }
    best_i
}

pub fn target_path_for_kind<'a>(dest: &'a Destinations, kind: &str) -> &'a PathBuf {
    if kind == "video" {
        &dest.video
    } else {
        &dest.photo
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_folder_name_pattern() {
        let ts = crate::media::make_local_timestamp(2026, 11, 19, 10, 15, 0).unwrap();
        assert_eq!(folder_name("YYYY-MM-DD Name", ts, ""), "2026-11-19");
        assert_eq!(folder_name("YYYY-MM-DD Name", ts, "Hike"), "2026-11-19 Hike");
        assert_eq!(
            folder_name("YYYY/YYYY-MM-DD Name", ts, "Holiday"),
            "2026/2026-11-19 Holiday"
        );
        assert_eq!(
            folder_name("YYYY/YYYY-MM-DD Name", ts, ""),
            "2026/2026-11-19"
        );
    }

    #[test]
    fn test_gap_text_and_step() {
        assert_eq!(gap_text(0.0), "one group per day");
        assert_eq!(gap_text(0.5), "new group after 30 minutes");
        assert_eq!(gap_text(1.0), "new group after 1 hour");
        assert_eq!(gap_text(4.0), "new group after 4 hours");
        assert_eq!(gap_text(5.0), "new group after 5 hours");
        assert_eq!(gap_text(48.0), "new group after 2 days");
        assert_eq!(gap_step_for(0.0), GAPS.len() - 1);
        assert_eq!(gap_step_for(4.0), 4);
    }

    #[test]
    fn group_names_can_never_escape_the_destination() {
        let ts = crate::media::make_local_timestamp(2026, 11, 20, 9, 0, 0).unwrap();
        for evil in ["../../etc", "..", "/abs/path", "a/../../b", "\\..\\x", "\u{0}\n..", ""] {
            let out = folder_name("YYYY/Name/../Name", ts, evil);
            assert!(!out.starts_with('/'), "{evil:?} -> {out:?}");
            for seg in out.split('/') {
                assert!(!seg.is_empty() && seg != "." && seg != "..", "{evil:?} -> {out:?}");
                assert!(!seg.chars().any(|c| (c as u32) < 0x20), "{evil:?} -> {out:?}");
            }
        }
        // A pattern that collapses to nothing still yields the dated folder.
        assert_eq!(folder_name("../..//", ts, ""), "2026-11-20");
    }

    #[test]
    fn uk_plural_follows_three_form_agreement() {
        assert_eq!(plural_uk(0, "елемент", "елементи", "елементів"), "0 елементів");
        assert_eq!(plural_uk(1, "елемент", "елементи", "елементів"), "1 елемент");
        assert_eq!(plural_uk(2, "елемент", "елементи", "елементів"), "2 елементи");
        assert_eq!(plural_uk(5, "елемент", "елементи", "елементів"), "5 елементів");
        assert_eq!(plural_uk(11, "елемент", "елементи", "елементів"), "11 елементів");
        assert_eq!(plural_uk(21, "елемент", "елементи", "елементів"), "21 елемент");
        assert_eq!(plural_uk(24, "елемент", "елементи", "елементів"), "24 елементи");
    }
}
