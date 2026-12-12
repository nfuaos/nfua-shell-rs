//! Night light "Sunset to sunrise" location presets.
//!
//! The night light daemon reads `nightlight_lat` / `nightlight_lon` (decimal degrees) from
//! `osd/config.json`. Instead of making people look their coordinates up, the Night light page
//! offers a Location dropdown: `Auto (from system timezone)`, `Manual` or a major city. Picking an
//! entry fills both coordinate fields; typing into them switches the preset back to `Manual`.
//! Pure logic (no X11, no drawing) so every mapping is unit-tested.

use std::env;
use std::fs;

/// Dropdown value: derive the coordinates from the system timezone.
pub const AUTO: &str = "auto";
/// Dropdown value: the latitude / longitude fields are typed by hand.
pub const MANUAL: &str = "manual";
/// System timezone database used for zones that are not in [`CITIES`].
pub const ZONE_TAB: &str = "/usr/share/zoneinfo/zone1970.tab";

/// One selectable city: `(id, label, IANA timezone, latitude, longitude)`.
pub type City = (&'static str, &'static str, &'static str, f64, f64);

/// Major cities, grouped roughly by region. The timezone column also drives `Auto`.
pub const CITIES: &[City] = &[
    ("kyiv", "Kyiv", "Europe/Kyiv", 50.45, 30.52),
    ("lviv", "Lviv", "", 49.84, 24.03),
    ("kharkiv", "Kharkiv", "", 49.99, 36.23),
    ("odesa", "Odesa", "", 46.48, 30.72),
    ("dnipro", "Dnipro", "", 48.46, 35.05),
    ("warsaw", "Warsaw", "Europe/Warsaw", 52.23, 21.01),
    ("berlin", "Berlin", "Europe/Berlin", 52.52, 13.40),
    ("london", "London", "Europe/London", 51.51, -0.13),
    ("dublin", "Dublin", "Europe/Dublin", 53.35, -6.26),
    ("paris", "Paris", "Europe/Paris", 48.86, 2.35),
    ("amsterdam", "Amsterdam", "Europe/Amsterdam", 52.37, 4.90),
    ("brussels", "Brussels", "Europe/Brussels", 50.85, 4.35),
    ("madrid", "Madrid", "Europe/Madrid", 40.42, -3.70),
    ("lisbon", "Lisbon", "Europe/Lisbon", 38.72, -9.14),
    ("rome", "Rome", "Europe/Rome", 41.90, 12.50),
    ("zurich", "Zurich", "Europe/Zurich", 47.37, 8.54),
    ("vienna", "Vienna", "Europe/Vienna", 48.21, 16.37),
    ("prague", "Prague", "Europe/Prague", 50.08, 14.44),
    ("budapest", "Budapest", "Europe/Budapest", 47.50, 19.04),
    ("bucharest", "Bucharest", "Europe/Bucharest", 44.43, 26.10),
    ("chisinau", "Chisinau", "Europe/Chisinau", 47.01, 28.86),
    ("vilnius", "Vilnius", "Europe/Vilnius", 54.69, 25.28),
    ("riga", "Riga", "Europe/Riga", 56.95, 24.11),
    ("tallinn", "Tallinn", "Europe/Tallinn", 59.44, 24.75),
    ("helsinki", "Helsinki", "Europe/Helsinki", 60.17, 24.94),
    ("stockholm", "Stockholm", "Europe/Stockholm", 59.33, 18.07),
    ("oslo", "Oslo", "Europe/Oslo", 59.91, 10.75),
    ("copenhagen", "Copenhagen", "Europe/Copenhagen", 55.68, 12.57),
    ("athens", "Athens", "Europe/Athens", 37.98, 23.73),
    ("istanbul", "Istanbul", "Europe/Istanbul", 41.01, 28.98),
    ("new_york", "New York", "America/New_York", 40.71, -74.01),
    ("toronto", "Toronto", "America/Toronto", 43.65, -79.38),
    ("chicago", "Chicago", "America/Chicago", 41.88, -87.63),
    ("denver", "Denver", "America/Denver", 39.74, -104.99),
    ("phoenix", "Phoenix", "America/Phoenix", 33.45, -112.07),
    ("los_angeles", "Los Angeles", "America/Los_Angeles", 34.05, -118.24),
    ("vancouver", "Vancouver", "America/Vancouver", 49.28, -123.12),
    ("mexico_city", "Mexico City", "America/Mexico_City", 19.43, -99.13),
    ("sao_paulo", "Sao Paulo", "America/Sao_Paulo", -23.55, -46.63),
    ("buenos_aires", "Buenos Aires", "America/Argentina/Buenos_Aires", -34.60, -58.38),
    ("cairo", "Cairo", "Africa/Cairo", 30.04, 31.24),
    ("johannesburg", "Johannesburg", "Africa/Johannesburg", -26.20, 28.05),
    ("dubai", "Dubai", "Asia/Dubai", 25.20, 55.27),
    ("new_delhi", "New Delhi", "Asia/Kolkata", 28.61, 77.21),
    ("singapore", "Singapore", "Asia/Singapore", 1.35, 103.82),
    ("hong_kong", "Hong Kong", "Asia/Hong_Kong", 22.32, 114.17),
    ("shanghai", "Shanghai", "Asia/Shanghai", 31.23, 121.47),
    ("seoul", "Seoul", "Asia/Seoul", 37.57, 126.98),
    ("tokyo", "Tokyo", "Asia/Tokyo", 35.68, 139.69),
    ("sydney", "Sydney", "Australia/Sydney", -33.87, 151.21),
    ("melbourne", "Melbourne", "Australia/Melbourne", -37.81, 144.96),
    ("auckland", "Auckland", "Pacific/Auckland", -36.85, 174.76),
];

/// Legacy / backward-compatible zone names mapped to their canonical name.
const ZONE_ALIASES: &[(&str, &str)] = &[
    ("Europe/Kiev", "Europe/Kyiv"),
    ("Europe/Uzhgorod", "Europe/Kyiv"),
    ("Europe/Zaporozhye", "Europe/Kyiv"),
    ("Asia/Calcutta", "Asia/Kolkata"),
    ("US/Eastern", "America/New_York"),
    ("US/Central", "America/Chicago"),
    ("US/Mountain", "America/Denver"),
    ("US/Arizona", "America/Phoenix"),
    ("US/Pacific", "America/Los_Angeles"),
    ("Canada/Eastern", "America/Toronto"),
    ("Canada/Pacific", "America/Vancouver"),
    ("Australia/NSW", "Australia/Sydney"),
    ("Australia/ACT", "Australia/Sydney"),
    ("Australia/Victoria", "Australia/Melbourne"),
    ("Japan", "Asia/Tokyo"),
    ("GB", "Europe/London"),
    ("Poland", "Europe/Warsaw"),
    ("NZ", "Pacific/Auckland"),
];

/// Options for the Location dropdown: Auto, Manual, then every city.
pub fn preset_options() -> Vec<(String, String)> {
    let mut v = vec![
        (AUTO.to_string(), "Auto (from system timezone)".to_string()),
        (MANUAL.to_string(), "Manual (enter latitude and longitude)".to_string()),
    ];
    v.extend(CITIES.iter().map(|c| (c.0.to_string(), c.1.to_string())));
    v
}

/// Read the system timezone name: `TZ`, then `/etc/timezone`, then the `/etc/localtime` link.
pub fn detect_timezone() -> Option<String> {
    let tz_env = env::var("TZ").ok();
    let etc_tz = fs::read_to_string("/etc/timezone").ok();
    let link = fs::read_link("/etc/localtime").ok().map(|p| p.to_string_lossy().into_owned());
    pick_timezone(tz_env.as_deref(), etc_tz.as_deref(), link.as_deref())
}

/// Pure part of [`detect_timezone`]: first usable source wins.
pub fn pick_timezone(tz_env: Option<&str>, etc_timezone: Option<&str>, localtime_link: Option<&str>) -> Option<String> {
    if let Some(t) = tz_env.map(|t| t.trim().trim_start_matches(':')) {
        if let Some((_, rest)) = t.split_once("zoneinfo/") {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        } else if !t.is_empty() && !t.starts_with('/') && t.contains('/') {
            return Some(t.to_string());
        }
    }
    if let Some(t) = etc_timezone.and_then(|s| s.lines().next()).map(str::trim) {
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let link = localtime_link?;
    let (_, rest) = link.split_once("zoneinfo/")?;
    let rest = rest.trim_start_matches("posix/").trim_start_matches("right/");
    (!rest.is_empty()).then(|| rest.to_string())
}

fn canonical_zone(tz: &str) -> &str {
    let tz = tz.trim();
    ZONE_ALIASES.iter().find(|(a, _)| *a == tz).map_or(tz, |(_, c)| c)
}

/// Coordinates of a timezone from the built-in city table (aliases included).
pub fn timezone_coords(tz: &str) -> Option<(f64, f64)> {
    let tz = canonical_zone(tz);
    if tz.is_empty() {
        return None;
    }
    CITIES.iter().find(|c| !c.2.is_empty() && c.2 == tz).map(|c| (c.3, c.4))
}

/// Parse one ISO 6709 component (`+DDMM[SS]` or `-DDDMM[SS]`) to decimal degrees.
fn iso6709_part(text: &str, deg_digits: usize) -> Option<f64> {
    let sign = match text.as_bytes().first()? {
        b'+' => 1.0,
        b'-' => -1.0,
        _ => return None,
    };
    let d = text.get(1..)?;
    if !d.bytes().all(|b| b.is_ascii_digit()) || !(d.len() == deg_digits + 2 || d.len() == deg_digits + 4) {
        return None;
    }
    let deg: f64 = d[..deg_digits].parse().ok()?;
    let min: f64 = d[deg_digits..deg_digits + 2].parse().ok()?;
    let sec: f64 = d.get(deg_digits + 2..).filter(|s| !s.is_empty()).map_or(Some(0.0), |s| s.parse().ok())?;
    Some(sign * (deg + min / 60.0 + sec / 3600.0))
}

/// Look `tz` up in the text of a `zone1970.tab` / `zone.tab` file.
pub fn zone_tab_coords(tab: &str, tz: &str) -> Option<(f64, f64)> {
    let tz = canonical_zone(tz);
    tab.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let mut cols = l.split('\t');
        let _cc = cols.next()?;
        let coord = cols.next()?;
        if cols.next()?.trim() != tz {
            return None;
        }
        // Latitude is ±DDMM[SS]; the longitude starts at the second sign.
        let split = coord.char_indices().skip(1).find(|(_, c)| *c == '+' || *c == '-')?.0;
        let (lat_s, lon_s) = coord.split_at(split);
        Some((iso6709_part(lat_s, 2)?, iso6709_part(lon_s, 3)?))
    })
}

/// Built-in table first, then the system timezone database.
pub fn resolve_timezone_coords(tz: &str) -> Option<(f64, f64)> {
    timezone_coords(tz).or_else(|| zone_tab_coords(&fs::read_to_string(ZONE_TAB).ok()?, tz))
}

/// Coordinates a dropdown value stands for. `Manual` (or anything unknown) has none.
pub fn preset_coords_with(val: &str, tz: Option<&str>) -> Option<(f64, f64)> {
    match val {
        AUTO => resolve_timezone_coords(tz?),
        MANUAL => None,
        id => CITIES.iter().find(|c| c.0 == id).map(|c| (c.3, c.4)),
    }
}

/// [`preset_coords_with`] using the live system timezone.
pub fn preset_coords(val: &str) -> Option<(f64, f64)> {
    let tz = if val == AUTO { detect_timezone() } else { None };
    preset_coords_with(val, tz.as_deref())
}

/// Decimal degrees as stored in the config (two decimals, about 1 km).
pub fn fmt_coord(v: f64) -> String {
    let s = format!("{v:.2}");
    if s == "-0.00" { "0.00".into() } else { s }
}

/// Validate a hand-typed latitude / longitude. Empty clears it; `50,45` is accepted.
pub fn normalize_coord(raw: &str, is_lat: bool) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    let (what, limit) = if is_lat { ("latitude", 90.0) } else { ("longitude", 180.0) };
    let v: f64 = t
        .replace(',', ".")
        .parse()
        .map_err(|_| format!("Not saved: \"{t}\" is not a valid {what}. Use decimal degrees, for example {}.", if is_lat { "50.45" } else { "30.52" }))?;
    if !v.is_finite() || v.abs() > limit {
        return Err(format!("Not saved: {what} must be between -{limit} and {limit}."));
    }
    Ok(t.replace(',', "."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 0.05 && (a.1 - b.1).abs() < 0.05
    }

    #[test]
    fn major_timezones_map_to_city_coordinates() {
        let cases = [
            ("Europe/Kyiv", (50.45, 30.52)),
            ("Europe/Warsaw", (52.23, 21.01)),
            ("Europe/Berlin", (52.52, 13.40)),
            ("Europe/London", (51.51, -0.13)),
            ("America/New_York", (40.71, -74.01)),
            ("America/Chicago", (41.88, -87.63)),
            ("America/Los_Angeles", (34.05, -118.24)),
            ("Asia/Tokyo", (35.68, 139.69)),
            ("Australia/Sydney", (-33.87, 151.21)),
        ];
        for (tz, want) in cases {
            let got = timezone_coords(tz).unwrap_or_else(|| panic!("{tz} must map"));
            assert!(close(got, want), "{tz}: {got:?} != {want:?}");
        }
    }

    #[test]
    fn legacy_aliases_resolve() {
        assert_eq!(timezone_coords("Europe/Kiev"), timezone_coords("Europe/Kyiv"));
        assert_eq!(timezone_coords("US/Pacific"), timezone_coords("America/Los_Angeles"));
        assert_eq!(timezone_coords(" Asia/Calcutta "), Some((28.61, 77.21)));
    }

    #[test]
    fn unknown_or_utc_zone_has_no_builtin_coords() {
        assert_eq!(timezone_coords("Etc/UTC"), None);
        assert_eq!(timezone_coords("UTC"), None);
        assert_eq!(timezone_coords(""), None);
        assert_eq!(timezone_coords("Mars/Olympus_Mons"), None);
    }

    #[test]
    fn zone_tab_fallback_parses_iso6709() {
        let tab = "# comment\n\
                   PT\t+3843-00908\tEurope/Lisbon\tPortugal (mainland)\n\
                   IS\t+6409-02151\tAtlantic/Reykjavik\n\
                   AR\t-2649-06513\tAmerica/Argentina/Tucuman\tTucuman (TM)\n\
                   US\t+404251-0740023\tAmerica/New_York\tEastern (most areas)\n";
        let r = zone_tab_coords(tab, "Atlantic/Reykjavik").unwrap();
        assert!(close(r, (64.15, -21.85)), "{r:?}");
        let t = zone_tab_coords(tab, "America/Argentina/Tucuman").unwrap();
        assert!(close(t, (-26.82, -65.22)), "{t:?}");
        let ny = zone_tab_coords(tab, "US/Eastern").unwrap();
        assert!(close(ny, (40.71, -74.01)), "{ny:?}");
        assert_eq!(zone_tab_coords(tab, "Asia/Tokyo"), None);
    }

    #[test]
    fn timezone_sources_in_priority_order() {
        assert_eq!(pick_timezone(Some(":Europe/Warsaw"), Some("Asia/Tokyo\n"), None).as_deref(), Some("Europe/Warsaw"));
        assert_eq!(
            pick_timezone(Some("/usr/share/zoneinfo/Europe/Berlin"), None, None).as_deref(),
            Some("Europe/Berlin")
        );
        // POSIX rule strings like "UTC0" are not zone names: fall through.
        assert_eq!(pick_timezone(Some("UTC0"), Some("Asia/Tokyo\n"), None).as_deref(), Some("Asia/Tokyo"));
        assert_eq!(
            pick_timezone(None, Some("  \n"), Some("/usr/share/zoneinfo/America/Chicago")).as_deref(),
            Some("America/Chicago")
        );
        assert_eq!(pick_timezone(None, None, Some("../usr/share/zoneinfo/posix/Asia/Tokyo")).as_deref(), Some("Asia/Tokyo"));
        assert_eq!(pick_timezone(None, None, Some("/etc/elsewhere")), None);
        assert_eq!(pick_timezone(None, None, None), None);
    }

    #[test]
    fn preset_values_resolve() {
        assert_eq!(preset_coords_with(AUTO, Some("Europe/Kyiv")), Some((50.45, 30.52)));
        assert_eq!(preset_coords_with(AUTO, None), None);
        assert_eq!(preset_coords_with(MANUAL, Some("Europe/Kyiv")), None);
        assert_eq!(preset_coords_with("tokyo", None), Some((35.68, 139.69)));
        assert_eq!(preset_coords_with("lviv", None), Some((49.84, 24.03)));
        assert_eq!(preset_coords_with("nowhere", None), None);
    }

    #[test]
    fn options_start_with_auto_and_manual_and_ids_are_unique() {
        let o = preset_options();
        assert_eq!(o[0].0, AUTO);
        assert_eq!(o[0].1, "Auto (from system timezone)");
        assert_eq!(o[1].0, MANUAL);
        assert_eq!(o.len(), CITIES.len() + 2);
        let mut ids: Vec<&str> = o.iter().map(|(v, _)| v.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), o.len(), "duplicate preset id");
        // Long enough to get the dropdown's search box.
        assert!(o.len() > crate::dropdown::MAX_ROWS);
        for c in CITIES {
            assert!(c.3.abs() <= 90.0 && c.4.abs() <= 180.0, "{}", c.0);
        }
    }

    #[test]
    fn coordinate_formatting_and_validation() {
        assert_eq!(fmt_coord(50.4501), "50.45");
        assert_eq!(fmt_coord(-0.001), "0.00");
        assert_eq!(fmt_coord(-118.24), "-118.24");
        assert_eq!(normalize_coord(" 50,45 ", true), Ok("50.45".into()));
        assert_eq!(normalize_coord("", true), Ok(String::new()));
        assert_eq!(normalize_coord("-122.4", false), Ok("-122.4".into()));
        assert!(normalize_coord("95", true).is_err());
        assert!(normalize_coord("181", false).is_err());
        assert!(normalize_coord("north", true).is_err());
        assert!(normalize_coord("NaN", false).is_err());
    }
}
