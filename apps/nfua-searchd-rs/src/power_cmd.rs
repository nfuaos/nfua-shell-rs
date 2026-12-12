//! Power Command Palette engine for `Win+S` (`nfua-searchd-rs` & `nfua-search-ui-rs`).
//!
//! Provides instant zero-allocation/pure-Rust evaluators and guarded 1-line OS actions:
//! 1. **Instant Unit & Data Converter**: storage (`GB`/`MiB`/`TB`/`GiB`), network/transfer
//!    rates (`Mbps`/`Gbps` ↔ `MB/s`/`MiB/s`), length, mass/weight, temperature, speed, area,
//!    volume, time, power, energy, pressure, angle, and frequency.
//! 2. **Live Color Swatch Inspector**: `#RGB`, `#RRGGBB`, `#RRGGBBAA`, `rgb(...)`, `rgba(...)`,
//!    `hsl(...)` → canonical `HEX`, `RGB`, `HSL`, and WCAG 2.1 contrast vs Dark & Light.
//! 3. **1-Line Instant OS Commands**:
//!    - `theme <query>` fuzzy-matches all `nfua_common_rs::themes_gallery::all_themes()`
//!    - `lang <query>` fuzzy-matches all 111 `nfua_common_rs::i18n::LOCALES` (zero Russian!)
//!    - `wallpaper <query>` fuzzy-matches live procedural scenes & 4K artwork presets
//!
//! All live mutations honor strict agent-session / test / automation read-only guards so tests
//! and automation sessions never mutate real `~/.config` or reload active user daemons.

use std::env;
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::i18n::{self, LocaleMeta, LOCALES};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme;
use nfua_common_rs::themes_gallery::{self, ThemePreset, WallpaperPresetHint};
use serde_json::{json, Map, Value};

/// Unified result emitted by the Power Command Palette and serialized identically over IPC
/// or offline fallback.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub item_type: String,
    pub key: String,
    pub cat: String,
    pub name: String,
    pub sub: String,
    pub value: String,
    pub num_value: String,
    pub unit: String,
    pub badge: String,
    pub color_rgb: Option<[u8; 3]>,
    pub swatch_colors: Vec<[u8; 3]>,
    pub meta_rows: Vec<(String, String)>,
    pub alt_value: String,
    pub third_value: String,
    pub cmd_kind: String,
    pub cmd_target: String,
    pub score: f64,
    pub argv: Vec<String>,
}

impl PaletteItem {
    #[allow(dead_code)]
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.item_type));
        m.insert("key".into(), json!(self.key));
        m.insert("cat".into(), json!(self.cat));
        m.insert("name".into(), json!(self.name));
        m.insert("sub".into(), json!(self.sub));
        m.insert("value".into(), json!(self.value));
        m.insert("num_value".into(), json!(self.num_value));
        m.insert("unit".into(), json!(self.unit));
        m.insert("badge".into(), json!(self.badge));
        m.insert("score".into(), json!(self.score));
        if let Some(rgb) = self.color_rgb {
            m.insert("color_rgb".into(), json!(rgb));
        }
        if !self.swatch_colors.is_empty() {
            m.insert("swatch_colors".into(), json!(self.swatch_colors));
        }
        if !self.meta_rows.is_empty() {
            let rows: Vec<Value> = self
                .meta_rows
                .iter()
                .map(|(k, v)| json!([k, v]))
                .collect();
            m.insert("meta_rows".into(), Value::Array(rows));
        }
        if !self.alt_value.is_empty() {
            m.insert("alt_value".into(), json!(self.alt_value));
        }
        if !self.third_value.is_empty() {
            m.insert("third_value".into(), json!(self.third_value));
        }
        if !self.cmd_kind.is_empty() {
            m.insert("cmd_kind".into(), json!(self.cmd_kind));
        }
        if !self.cmd_target.is_empty() {
            m.insert("cmd_target".into(), json!(self.cmd_target));
        }
        if !self.argv.is_empty() {
            m.insert("argv".into(), json!(self.argv));
        }
        Value::Object(m)
    }
}

/// Result returned when executing a 1-line OS power command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecReport {
    pub ok: bool,
    pub dry_run: bool,
    pub applied: bool,
    pub message: String,
}

/// Evaluate Power Command Palette queries (`unit`/`rate`, `#HEX`/`rgb(...)` swatches, and
/// `theme`/`lang`/`wallpaper` OS commands). Returns ranked candidates highest-score first.
pub fn evaluate_power_palette(q: &str, cat: &str) -> Vec<PaletteItem> {
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if matches!(cat, "all" | "settings") {
        let cmds = evaluate_os_commands(trimmed);
        if !cmds.is_empty() {
            return cmds;
        }
    }
    if cat == "all" {
        if let Some(color) = evaluate_color_inspector(trimmed) {
            return vec![color];
        }
        if let Some(unit) = evaluate_unit_conversion(trimmed) {
            return vec![unit];
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// 1. Instant Unit, Data Storage & Transfer-Rate Converter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitCat {
    Data,
    Rate,
    Length,
    Mass,
    Speed,
    Area,
    Volume,
    Time,
    Power,
    Energy,
    Pressure,
    Angle,
    Frequency,
}

impl UnitCat {
    fn title(self) -> &'static str {
        match self {
            Self::Data => "Data Storage",
            Self::Rate => "Data Rate",
            Self::Length => "Length",
            Self::Mass => "Weight",
            Self::Speed => "Speed",
            Self::Area => "Area",
            Self::Volume => "Volume",
            Self::Time => "Time",
            Self::Power => "Power",
            Self::Energy => "Energy",
            Self::Pressure => "Pressure",
            Self::Angle => "Angle",
            Self::Frequency => "Frequency",
        }
    }

    fn badge(self) -> &'static str {
        match self {
            Self::Data => "STORAGE",
            Self::Rate => "DATA RATE",
            Self::Length => "LENGTH",
            Self::Mass => "WEIGHT",
            Self::Speed => "SPEED",
            Self::Area => "AREA",
            Self::Volume => "VOLUME",
            Self::Time => "TIME",
            Self::Power => "POWER",
            Self::Energy => "ENERGY",
            Self::Pressure => "PRESSURE",
            Self::Angle => "ANGLE",
            Self::Frequency => "FREQ",
        }
    }
}

fn temp_unit(tok: &str) -> Option<&'static str> {
    match tok {
        "c" | "°c" | "celsius" | "degc" => Some("°C"),
        "f" | "°f" | "fahrenheit" | "degf" => Some("°F"),
        "k" | "kelvin" => Some("K"),
        _ => None,
    }
}

fn convert_temp(val: f64, src: &str, dst: &str) -> f64 {
    let c = match src {
        "°C" => val,
        "°F" => (val - 32.0) * 5.0 / 9.0,
        _ => val - 273.15,
    };
    match dst {
        "°C" => c,
        "°F" => c * 9.0 / 5.0 + 32.0,
        _ => c + 273.15,
    }
}

fn lookup_linear_unit(tok: &str) -> Option<(UnitCat, &'static str, f64)> {
    let entry = match tok {
        // Data storage (base = 1 Byte)
        "bit" | "bits" => (UnitCat::Data, "bit", 0.125),
        "kbit" | "kilobit" | "kilobits" => (UnitCat::Data, "kbit", 125.0),
        "mbit" | "megabit" | "megabits" => (UnitCat::Data, "Mbit", 125_000.0),
        "gbit" | "gigabit" | "gigabits" => (UnitCat::Data, "Gbit", 125_000_000.0),
        "tbit" | "terabit" | "terabits" => (UnitCat::Data, "Tbit", 125_000_000_000.0),
        "b" | "byte" | "bytes" => (UnitCat::Data, "B", 1.0),
        "kb" | "kilobyte" | "kilobytes" => (UnitCat::Data, "KB", 1e3),
        "mb" | "megabyte" | "megabytes" => (UnitCat::Data, "MB", 1e6),
        "gb" | "gigabyte" | "gigabytes" => (UnitCat::Data, "GB", 1e9),
        "tb" | "terabyte" | "terabytes" => (UnitCat::Data, "TB", 1e12),
        "pb" | "petabyte" | "petabytes" => (UnitCat::Data, "PB", 1e15),
        "kib" | "kibibyte" | "kibibytes" => (UnitCat::Data, "KiB", 1024.0),
        "mib" | "mebibyte" | "mebibytes" => (UnitCat::Data, "MiB", 1_048_576.0),
        "gib" | "gibibyte" | "gibibytes" => (UnitCat::Data, "GiB", 1_073_741_824.0),
        "tib" | "tebibyte" | "tebibytes" => (UnitCat::Data, "TiB", 1_099_511_627_776.0),
        "pib" | "pebibyte" | "pebibytes" => (UnitCat::Data, "PiB", 1_125_899_906_842_624.0),
        // Data transfer rates (base = 1 B/s)
        "bps" | "bit/s" | "bits/s" => (UnitCat::Rate, "bps", 0.125),
        "kbps" | "kbit/s" | "kbits/s" => (UnitCat::Rate, "kbps", 125.0),
        "mbps" | "mbit/s" | "mbits/s" => (UnitCat::Rate, "Mbps", 125_000.0),
        "gbps" | "gbit/s" | "gbits/s" => (UnitCat::Rate, "Gbps", 125_000_000.0),
        "tbps" | "tbit/s" | "tbits/s" => (UnitCat::Rate, "Tbps", 125_000_000_000.0),
        "kibps" | "kibit/s" => (UnitCat::Rate, "Kibps", 128.0),
        "mibps" | "mibit/s" => (UnitCat::Rate, "Mibps", 131_072.0),
        "gibps" | "gibit/s" => (UnitCat::Rate, "Gibps", 134_217_728.0),
        "b/s" | "byte/s" | "bytes/s" => (UnitCat::Rate, "B/s", 1.0),
        "kb/s" | "kbyte/s" | "kbytes/s" => (UnitCat::Rate, "KB/s", 1e3),
        "mb/s" | "mbyte/s" | "mbytes/s" => (UnitCat::Rate, "MB/s", 1e6),
        "gb/s" | "gbyte/s" | "gbytes/s" => (UnitCat::Rate, "GB/s", 1e9),
        "tb/s" | "tbyte/s" | "tbytes/s" => (UnitCat::Rate, "TB/s", 1e12),
        "kib/s" => (UnitCat::Rate, "KiB/s", 1024.0),
        "mib/s" => (UnitCat::Rate, "MiB/s", 1_048_576.0),
        "gib/s" => (UnitCat::Rate, "GiB/s", 1_073_741_824.0),
        "tib/s" => (UnitCat::Rate, "TiB/s", 1_099_511_627_776.0),
        // Length (base = 1 m)
        "nm" => (UnitCat::Length, "nm", 1e-9),
        "um" | "µm" | "μm" => (UnitCat::Length, "µm", 1e-6),
        "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => {
            (UnitCat::Length, "mm", 1e-3)
        }
        "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => {
            (UnitCat::Length, "cm", 1e-2)
        }
        "m" | "meter" | "meters" | "metre" | "metres" => (UnitCat::Length, "m", 1.0),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => {
            (UnitCat::Length, "km", 1000.0)
        }
        "in" | "inch" | "inches" => (UnitCat::Length, "in", 0.0254),
        "ft" | "foot" | "feet" => (UnitCat::Length, "ft", 0.3048),
        "yd" | "yard" | "yards" => (UnitCat::Length, "yd", 0.9144),
        "mi" | "mile" | "miles" => (UnitCat::Length, "mi", 1609.344),
        "nmi" => (UnitCat::Length, "nmi", 1852.0),
        // Mass / Weight (base = 1 kg)
        "mg" | "milligram" | "milligrams" => (UnitCat::Mass, "mg", 1e-6),
        "g" | "gram" | "grams" => (UnitCat::Mass, "g", 1e-3),
        "kg" | "kgs" | "kilogram" | "kilograms" => (UnitCat::Mass, "kg", 1.0),
        "t" | "tonne" | "tonnes" => (UnitCat::Mass, "t", 1000.0),
        "oz" | "ounce" | "ounces" => (UnitCat::Mass, "oz", 0.028_349_523_125),
        "lb" | "lbs" | "pound" | "pounds" => (UnitCat::Mass, "lb", 0.453_592_37),
        "st" | "stone" | "stones" => (UnitCat::Mass, "st", 6.350_293_18),
        // Speed (base = 1 m/s)
        "m/s" | "mps" => (UnitCat::Speed, "m/s", 1.0),
        "km/h" | "kmh" | "kph" => (UnitCat::Speed, "km/h", 1.0 / 3.6),
        "mph" => (UnitCat::Speed, "mph", 0.44704),
        "kt" | "kn" | "knot" | "knots" => (UnitCat::Speed, "kn", 1852.0 / 3600.0),
        "ft/s" | "fps" => (UnitCat::Speed, "ft/s", 0.3048),
        // Time (base = 1 s)
        "ms" => (UnitCat::Time, "ms", 1e-3),
        "s" | "sec" | "secs" | "second" | "seconds" => (UnitCat::Time, "s", 1.0),
        "min" | "mins" | "minute" | "minutes" => (UnitCat::Time, "min", 60.0),
        "h" | "hr" | "hrs" | "hour" | "hours" => (UnitCat::Time, "h", 3600.0),
        "d" | "day" | "days" => (UnitCat::Time, "d", 86_400.0),
        "wk" | "week" | "weeks" => (UnitCat::Time, "wk", 604_800.0),
        "yr" | "year" | "years" => (UnitCat::Time, "yr", 31_557_600.0),
        // Power (base = 1 W)
        "w" | "watt" | "watts" => (UnitCat::Power, "W", 1.0),
        "kw" | "kilowatt" | "kilowatts" => (UnitCat::Power, "kW", 1e3),
        "mw" | "megawatt" | "megawatts" => (UnitCat::Power, "MW", 1e6),
        "gw" | "gigawatt" | "gigawatts" => (UnitCat::Power, "GW", 1e9),
        "hp" => (UnitCat::Power, "hp", 745.699_871_582_270_2),
        // Energy (base = 1 J)
        "j" => (UnitCat::Energy, "J", 1.0),
        "kj" => (UnitCat::Energy, "kJ", 1e3),
        "mj" => (UnitCat::Energy, "MJ", 1e6),
        "cal" => (UnitCat::Energy, "cal", 4.184),
        "kcal" => (UnitCat::Energy, "kcal", 4184.0),
        "wh" => (UnitCat::Energy, "Wh", 3600.0),
        "kwh" => (UnitCat::Energy, "kWh", 3.6e6),
        "mwh" => (UnitCat::Energy, "MWh", 3.6e9),
        "btu" => (UnitCat::Energy, "BTU", 1_055.055_852_62),
        // Area (base = 1 m²)
        "mm2" | "mm^2" | "mm²" => (UnitCat::Area, "mm²", 1e-6),
        "cm2" | "cm^2" | "cm²" => (UnitCat::Area, "cm²", 1e-4),
        "m2" | "m^2" | "m²" | "sqm" => (UnitCat::Area, "m²", 1.0),
        "km2" | "km^2" | "km²" => (UnitCat::Area, "km²", 1e6),
        "ha" | "hectare" | "hectares" => (UnitCat::Area, "ha", 1e4),
        "ft2" | "ft^2" | "ft²" | "sqft" => (UnitCat::Area, "ft²", 0.092_903_04),
        "mi2" | "sqmi" => (UnitCat::Area, "mi²", 2_589_988.110_336),
        "acre" | "acres" => (UnitCat::Area, "acre", 4_046.856_422_4),
        // Volume (base = 1 L)
        "ml" => (UnitCat::Volume, "mL", 1e-3),
        "l" | "liter" | "liters" | "litre" | "litres" => (UnitCat::Volume, "L", 1.0),
        "m3" | "m^3" | "m³" => (UnitCat::Volume, "m³", 1000.0),
        "tsp" => (UnitCat::Volume, "tsp", 0.004_928_921_593_75),
        "tbsp" => (UnitCat::Volume, "tbsp", 0.014_786_764_781_25),
        "floz" => (UnitCat::Volume, "fl oz", 0.029_573_529_562_5),
        "cup" | "cups" => (UnitCat::Volume, "cup", 0.236_588_236_5),
        "pt" | "pint" | "pints" => (UnitCat::Volume, "pt", 0.473_176_473),
        "qt" | "quart" | "quarts" => (UnitCat::Volume, "qt", 0.946_352_946),
        "gal" | "gallon" | "gallons" => (UnitCat::Volume, "gal", 3.785_411_784),
        // Pressure (base = 1 Pa)
        "pa" => (UnitCat::Pressure, "Pa", 1.0),
        "kpa" => (UnitCat::Pressure, "kPa", 1e3),
        "mpa" => (UnitCat::Pressure, "MPa", 1e6),
        "bar" => (UnitCat::Pressure, "bar", 1e5),
        "mbar" => (UnitCat::Pressure, "mbar", 100.0),
        "psi" => (UnitCat::Pressure, "psi", 6_894.757_293_168),
        "atm" => (UnitCat::Pressure, "atm", 101_325.0),
        "mmhg" => (UnitCat::Pressure, "mmHg", 133.322_387_415),
        "torr" => (UnitCat::Pressure, "Torr", 101_325.0 / 760.0),
        // Angle (base = 1 rad)
        "deg" | "°" | "degree" | "degrees" => {
            (UnitCat::Angle, "°", std::f64::consts::PI / 180.0)
        }
        "rad" | "radian" | "radians" => (UnitCat::Angle, "rad", 1.0),
        "grad" => (UnitCat::Angle, "grad", std::f64::consts::PI / 200.0),
        // Frequency (base = 1 Hz)
        "hz" => (UnitCat::Frequency, "Hz", 1.0),
        "khz" => (UnitCat::Frequency, "kHz", 1e3),
        "mhz" => (UnitCat::Frequency, "MHz", 1e6),
        "ghz" => (UnitCat::Frequency, "GHz", 1e9),
        _ => return None,
    };
    Some(entry)
}

fn split_unit_conversion(s: &str) -> Option<(&str, &str)> {
    let low = s.to_ascii_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for sep in [" to ", " in ", " as ", " into ", " -> ", " → ", "->", "→"] {
        if let Some(pos) = low.rfind(sep) {
            if best.map(|(bp, _)| pos > bp).unwrap_or(true) {
                best = Some((pos, sep.len()));
            }
        }
    }
    let (pos, len) = best?;
    if !s.is_char_boundary(pos) || !s.is_char_boundary(pos + len) {
        return None;
    }
    let left = s[..pos].trim();
    let right = s[pos + len..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

fn parse_simple_num(raw: &str) -> Option<f64> {
    let clean = raw.trim().replace(['_', ' '], "").replace(',', "");
    if clean.is_empty() {
        return None;
    }
    let v = clean.parse::<f64>().ok()?;
    if v.is_finite() { Some(v) } else { None }
}

/// Parse bounded `<number> <unit>` or `<number><unit>` from conversion LHS.
fn parse_amount_and_unit(left: &str) -> Option<(f64, String)> {
    let s = left.trim();
    if s.is_empty() || s.len() > 80 {
        return None;
    }
    // Find split before trailing unit token. Allow `2`/`3` exponent suffixes on area/volume
    // tokens (`m2`, `cm^2`, `ft²`, `m3`), while splitting e.g. `64gb` right after `64`.
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut idx = chars.len();
    while idx > 0 {
        let ch = chars[idx - 1].1;
        if ch.is_ascii_alphabetic()
            || matches!(ch, '°' | 'µ' | 'μ' | '/' | '^' | '²' | '³')
        {
            idx -= 1;
        } else if matches!(ch, '2' | '3') && idx == chars.len() {
            // Trailing exponent digit belongs to the unit if preceded by letters or '^'
            if idx >= 2
                && (chars[idx - 2].1.is_ascii_alphabetic() || chars[idx - 2].1 == '^')
            {
                idx -= 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    if idx >= chars.len() {
        return None;
    }
    let byte_split = chars[idx].0;
    let unit_raw = s[byte_split..].trim();
    let num_raw = s[..byte_split].trim();
    if unit_raw.is_empty() || num_raw.is_empty() {
        return None;
    }
    let first_u = unit_raw.chars().next()?;
    if !(first_u.is_ascii_alphabetic() || matches!(first_u, '°' | 'µ' | 'μ')) {
        return None;
    }
    let val = parse_simple_num(num_raw)?;
    Some((val, unit_raw.to_string()))
}

pub fn fmt_sig(val: f64, sig: usize) -> String {
    if !val.is_finite() {
        return String::new();
    }
    if val.abs() < 1e-12 {
        return "0".into();
    }
    let nearest = val.round();
    if (val - nearest).abs() <= 1e-9 * val.abs().max(1.0) && nearest.abs() < 1e15 {
        return format!("{}", nearest as i64);
    }
    let exp = val.abs().log10().floor() as isize;
    if (-5..sig as isize).contains(&exp) {
        let dec = ((sig as isize) - 1 - exp).clamp(0, 12) as usize;
        let s = format!("{val:.dec$}");
        if s.contains('.') {
            let trimmed = s.trim_end_matches('0').trim_end_matches('.');
            return if trimmed == "-0" { "0".into() } else { trimmed.to_string() };
        }
        return s;
    }
    format!("{val:.*}", sig.saturating_sub(1))
}

/// Evaluate instant unit, data storage, or transfer-rate conversions.
pub fn evaluate_unit_conversion(q: &str) -> Option<PaletteItem> {
    let s = q.trim();
    if s.len() > 160 || !s.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let (left, right) = split_unit_conversion(s)?;
    let (val, src_tok) = parse_amount_and_unit(left)?;
    let sl = src_tok.to_ascii_lowercase();
    let dl = right.to_ascii_lowercase();

    // 1. Temperature (affine)
    if let (Some(su), Some(du)) = (temp_unit(&sl), temp_unit(&dl)) {
        let out = convert_temp(val, su, du);
        let in_s = fmt_sig(val, 10);
        let num_s = fmt_sig(out, 10);
        let full_val = format!("{num_s} {du}");
        let formula = match (su, du) {
            ("°F", "°C") => "({in} - 32) × 5 / 9",
            ("°C", "°F") => "({in} × 9 / 5) + 32",
            ("°C", "K") => "{in} + 273.15",
            ("K", "°C") => "{in} - 273.15",
            _ => "Exact scale conversion",
        };
        let formula_s = formula.replace("{in}", &in_s);
        return Some(PaletteItem {
            item_type: "calc".into(),
            key: format!("calc:{s}"),
            cat: "answers".into(),
            name: format!("= {full_val}"),
            sub: format!("{in_s} {su} → {du}"),
            value: full_val.clone(),
            num_value: num_s.clone(),
            unit: du.into(),
            badge: "TEMP".into(),
            color_rgb: None,
            swatch_colors: Vec::new(),
            meta_rows: vec![
                ("Category".into(), "Temperature".into()),
                ("Input".into(), format!("{in_s} {su}")),
                ("Result".into(), full_val),
                ("Formula".into(), formula_s),
            ],
            alt_value: num_s,
            third_value: String::new(),
            cmd_kind: String::new(),
            cmd_target: String::new(),
            score: 205.0,
            argv: Vec::new(),
        });
    }

    // 2. Linear physical, storage & transfer-rate units
    if let (Some((sc, su, sf)), Some((dc, du, df))) =
        (lookup_linear_unit(&sl), lookup_linear_unit(&dl))
    {
        if sc == dc {
            let out = val * sf / df;
            let in_s = fmt_sig(val, 10);
            let num_s = fmt_sig(out, 10);
            let factor_s = fmt_sig(sf / df, 8);
            let full_val = format!("{num_s} {du}");
            return Some(PaletteItem {
                item_type: "calc".into(),
                key: format!("calc:{s}"),
                cat: "answers".into(),
                name: format!("= {full_val}"),
                sub: format!("{in_s} {su} → {du}"),
                value: full_val.clone(),
                num_value: num_s.clone(),
                unit: du.into(),
                badge: sc.badge().into(),
                color_rgb: None,
                swatch_colors: Vec::new(),
                meta_rows: vec![
                    ("Category".into(), sc.title().into()),
                    ("Input".into(), format!("{in_s} {su}")),
                    ("Result".into(), full_val),
                    ("Factor".into(), format!("1 {su} = {factor_s} {du}")),
                ],
                alt_value: num_s,
                third_value: String::new(),
                cmd_kind: String::new(),
                cmd_target: String::new(),
                score: 205.0,
                argv: Vec::new(),
            });
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 2. Live #HEX / rgb(...) / hsl(...) Color Swatch Inspector
// ---------------------------------------------------------------------------

fn parse_hex_color(raw: &str) -> Option<(u8, u8, u8)> {
    let hex = raw.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let mut it = hex.chars();
            let r = u8::from_str_radix(&it.next()?.to_string(), 16).ok()? * 17;
            let g = u8::from_str_radix(&it.next()?.to_string(), 16).ok()? * 17;
            let b = u8::from_str_radix(&it.next()?.to_string(), 16).ok()? * 17;
            Some((r, g, b))
        }
        6 | 8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r, g, b))
        }
        _ => None,
    }
}

fn parse_rgb_color(raw: &str) -> Option<(u8, u8, u8)> {
    let low = raw.to_ascii_lowercase();
    let inner = low
        .strip_prefix("rgb(")
        .or_else(|| low.strip_prefix("rgba("))?
        .strip_suffix(')')?
        .trim();
    let parts: Vec<&str> = inner
        .split(|c: char| c == ',' || c.is_whitespace() || c == '/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 3 || parts.len() > 4 {
        return None;
    }
    let parse_chan = |tok: &str| -> Option<u8> {
        if let Some(pct) = tok.strip_suffix('%') {
            let p = pct.parse::<f64>().ok()?;
            if (0.0..=100.0).contains(&p) {
                Some(((p / 100.0) * 255.0).round() as u8)
            } else {
                None
            }
        } else {
            let v = tok.parse::<i32>().ok()?;
            u8::try_from(v).ok()
        }
    };
    let r = parse_chan(parts[0])?;
    let g = parse_chan(parts[1])?;
    let b = parse_chan(parts[2])?;
    if parts.len() == 4 {
        let a_tok = parts[3].strip_suffix('%').unwrap_or(parts[3]);
        let a = a_tok.parse::<f64>().ok()?;
        let max_a = if parts[3].ends_with('%') { 100.0 } else { 1.0 };
        if !a.is_finite() || a < 0.0 || a > max_a {
            return None;
        }
    }
    Some((r, g, b))
}

fn parse_hsl_color(raw: &str) -> Option<(u8, u8, u8)> {
    let low = raw.to_ascii_lowercase();
    let inner = low
        .strip_prefix("hsl(")
        .or_else(|| low.strip_prefix("hsla("))?
        .strip_suffix(')')?
        .trim();
    let parts: Vec<&str> = inner
        .split(|c: char| c == ',' || c.is_whitespace() || c == '/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 3 || parts.len() > 4 {
        return None;
    }
    let h_tok = parts[0]
        .strip_suffix("deg")
        .or_else(|| parts[0].strip_suffix('°'))
        .unwrap_or(parts[0]);
    let h = h_tok.parse::<f64>().ok()?;
    let s = parts[1].strip_suffix('%').unwrap_or(parts[1]).parse::<f64>().ok()?;
    let l = parts[2].strip_suffix('%').unwrap_or(parts[2]).parse::<f64>().ok()?;
    if !h.is_finite() || !(0.0..=100.0).contains(&s) || !(0.0..=100.0).contains(&l) {
        return None;
    }
    Some(hsl_to_rgb(h, s / 100.0, l / 100.0))
}

fn hsl_to_rgb(h_deg: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let h = h_deg.rem_euclid(360.0) / 360.0;
    if s <= 0.0 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return (v, v, v);
    }
    let hue2rgb = |p: f64, q: f64, mut t: f64| -> f64 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            return p + (q - p) * 6.0 * t;
        }
        if t < 0.5 {
            return q;
        }
        if t < 2.0 / 3.0 {
            return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
        }
        p
    };
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let r = (hue2rgb(p, q, h + 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = (hue2rgb(p, q, h) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue2rgb(p, q, h - 1.0 / 3.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    (r, g, b)
}

/// Convert RGB triple to `(hue_deg, sat_pct, light_pct)`.
pub fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let l = (max + min) * 0.5;
    if d < 1e-9 {
        return (0, 0, (l * 100.0).round() as u8);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let mut h = if (max - rf).abs() < 1e-9 {
        (gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }
    } else if (max - gf).abs() < 1e-9 {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };
    h *= 60.0;
    let h_deg = (h.round() as i32).rem_euclid(360) as u16;
    let s_pct = (s * 100.0).round().clamp(0.0, 100.0) as u8;
    let l_pct = (l * 100.0).round().clamp(0.0, 100.0) as u8;
    (h_deg, s_pct, l_pct)
}

fn wcag_grade(ratio: f64) -> &'static str {
    if ratio >= 7.0 {
        "AAA"
    } else if ratio >= 4.5 {
        "AA"
    } else if ratio >= 3.0 {
        "AA Large"
    } else {
        "Low"
    }
}

/// Inspect `#HEX`, `rgb(...)`, or `hsl(...)` queries as a live Color Swatch item.
pub fn evaluate_color_inspector(q: &str) -> Option<PaletteItem> {
    let s = q.trim();
    let (r, g, b) = parse_hex_color(s)
        .or_else(|| parse_rgb_color(s))
        .or_else(|| parse_hsl_color(s))?;

    let hex = format!("#{r:02X}{g:02X}{b:02X}");
    let rgb_str = format!("rgb({r}, {g}, {b})");
    let (h, sp, lp) = rgb_to_hsl(r, g, b);
    let hsl_str = format!("hsl({h}°, {sp}%, {lp}%)");

    let c_dark = theme::contrast_ratio_rgb((r, g, b), (0, 0, 0));
    let c_light = theme::contrast_ratio_rgb((r, g, b), (255, 255, 255));
    let best_ink = if c_dark >= c_light {
        format!("Dark ink ({c_dark:.2}:1)")
    } else {
        format!("Light ink ({c_light:.2}:1)")
    };

    Some(PaletteItem {
        item_type: "color".into(),
        key: format!("color:{}", hex.to_ascii_lowercase()),
        cat: "answers".into(),
        name: hex.clone(),
        sub: format!("{rgb_str} · {hsl_str} · {c_dark:.1}:1 dark / {c_light:.1}:1 light"),
        value: hex.clone(),
        num_value: String::new(),
        unit: String::new(),
        badge: "COLOR".into(),
        color_rgb: Some([r, g, b]),
        swatch_colors: vec![[r, g, b]],
        meta_rows: vec![
            ("HEX".into(), hex),
            ("RGB".into(), rgb_str.clone()),
            ("HSL".into(), hsl_str.clone()),
            (
                "vs Dark".into(),
                format!("{c_dark:.2}:1 ({})", wcag_grade(c_dark)),
            ),
            (
                "vs Light".into(),
                format!("{c_light:.2}:1 ({})", wcag_grade(c_light)),
            ),
            ("Best Ink".into(), best_ink),
        ],
        alt_value: rgb_str,
        third_value: hsl_str,
        cmd_kind: String::new(),
        cmd_target: String::new(),
        score: 210.0,
        argv: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// 3. Fuzzy Scorer + Zero-Russian Guard + 1-Line OS Commands (`theme`/`lang`/`wallpaper`)
// ---------------------------------------------------------------------------

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.trim().chars().flat_map(char::to_lowercase) {
        if matches!(ch, '-' | '_' | '/' | ':' | '.' | ',' | '(' | ')') || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn edit_dist_capped(a: &str, b: &str, max_d: usize) -> Option<usize> {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.len().abs_diff(bc.len()) > max_d {
        return None;
    }
    if ac.is_empty() {
        return Some(bc.len());
    }
    if bc.is_empty() {
        return Some(ac.len());
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut cur = vec![0usize; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        cur[0] = i + 1;
        let mut row_min = cur[0];
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let del = prev[j + 1] + 1;
            let ins = cur[j] + 1;
            let sub = prev[j] + cost;
            let v = del.min(ins).min(sub);
            cur[j + 1] = v;
            row_min = row_min.min(v);
        }
        if row_min > max_d {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let d = prev[bc.len()];
    (d <= max_d).then_some(d)
}

fn subsequence_span(needle: &str, hay: &str) -> Option<usize> {
    let n: Vec<char> = needle.chars().filter(|c| !c.is_whitespace()).collect();
    let h: Vec<char> = hay.chars().collect();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    let mut ni = 0usize;
    let mut first = 0usize;
    for (hi, &hc) in h.iter().enumerate() {
        if hc == n[ni] {
            if ni == 0 {
                first = hi;
            }
            ni += 1;
            if ni == n.len() {
                return Some(hi - first + 1);
            }
        }
    }
    None
}

fn score_candidate_list(query: &str, fields: &[&str]) -> Option<f64> {
    let nq = normalize_text(query);
    if nq.is_empty() {
        return Some(180.0);
    }
    let q_words: Vec<&str> = nq.split_whitespace().collect();
    let mut best = 0.0f64;

    for (fidx, raw) in fields.iter().enumerate() {
        let nf = normalize_text(raw);
        if nf.is_empty() {
            continue;
        }
        let field_bias = if fidx == 0 {
            3.0
        } else if fidx == 1 {
            2.0
        } else {
            0.0
        };
        let mut sc = 0.0f64;
        if nf == nq {
            sc = 220.0;
        } else if nf.starts_with(&nq) {
            sc = 205.0 - (nf.len().saturating_sub(nq.len()) as f64) * 0.05;
        } else {
            let f_words: Vec<&str> = nf.split_whitespace().collect();
            let all_words_prefix = q_words.iter().all(|qw| {
                f_words
                    .iter()
                    .any(|fw| fw.starts_with(qw) || fw == qw)
            });
            if all_words_prefix {
                sc = 198.0 + (q_words.len() as f64) * 1.5;
            } else if nf.contains(&nq) {
                sc = 186.0 - (nf.len() as f64) * 0.05;
            } else {
                // Multi-word typo / subsequence support
                let words_fuzzy = q_words.len() > 1
                    && q_words.iter().all(|qw| {
                        f_words.iter().any(|fw| {
                            fw.contains(qw)
                                || (qw.chars().count() >= 3 && edit_dist_capped(qw, fw, 1).is_some())
                                || (qw.chars().count() >= 5 && edit_dist_capped(qw, fw, 2).is_some())
                        })
                    });
                if words_fuzzy {
                    sc = 176.0;
                } else if q_words.len() == 1 {
                    let ql = q_words[0];
                    if ql.chars().count() >= 4 {
                        if let Some(d) = f_words
                            .iter()
                            .chain(std::iter::once(&nf.as_str()))
                            .filter_map(|cand| {
                                let lim = if ql.chars().count() >= 6 { 2 } else { 1 };
                                edit_dist_capped(ql, cand, lim)
                            })
                            .min()
                        {
                            sc = 172.0 - (d as f64) * 4.0;
                        }
                    }
                    if sc == 0.0 && nq.chars().count() >= 3 {
                        if let Some(span) = subsequence_span(&nq, &nf) {
                            let compact = nq.replace(' ', "");
                            if span <= compact.len() * 3 + 4 {
                                sc = 160.0 - ((span - compact.len()) as f64) * 0.4;
                            }
                        }
                    }
                } else if nq.chars().count() >= 4 {
                    if let Some(span) = subsequence_span(&nq, &nf) {
                        let compact = nq.replace(' ', "");
                        if span <= compact.len() * 3 + 6 {
                            sc = 162.0 - ((span - compact.len()) as f64) * 0.4;
                        }
                    }
                }
            }
        }
        if sc > 0.0 {
            best = best.max(sc + field_bias);
        }
    }

    (best > 0.0).then_some(best)
}

/// Strictly enforce the NFUA OS zero-Russian policy across language queries & candidates.
pub fn is_blocked_russian_query(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if i18n::is_blocked_locale_tag(trimmed) {
        return true;
    }
    // Reject Cyrillic letters unique to Russian orthography cleanly by codepoint.
    if trimmed.chars().any(|c| {
        matches!(
            c,
            '\u{044b}' | '\u{044d}' | '\u{0451}' | '\u{044a}' | '\u{042b}' | '\u{042d}' | '\u{0401}' | '\u{042a}'
        )
    }) {
        return true;
    }
    let norm = normalize_text(trimmed);
    let cyr_ru_prefix = "\u{0440}\u{0443}\u{0441}";
    let cyr_ru_exact = "\u{0440}\u{0443}";
    let uk_ru_prefix = "\u{0440}\u{043e}\u{0441}\u{0456}\u{0439}\u{0441}";
    let uk_ru_noun = "\u{0440}\u{043e}\u{0441}\u{0456}\u{044f}";
    for tok in norm.split_whitespace() {
        if matches!(
            tok,
            "ru" | "rus" | "russian" | "russians" | "russisch" | "russe" | "ruso" | "russia"
        ) || tok == cyr_ru_exact
            || tok == uk_ru_noun
            || tok.starts_with("ru_")
            || tok.starts_with("ru-")
            || tok.starts_with(cyr_ru_prefix)
            || tok.starts_with(uk_ru_prefix)
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy)]
pub struct WallpaperEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub sub: &'static str,
    pub badge: &'static str,
    pub kind: WallpaperKind,
    pub aliases: &'static [&'static str],
    pub swatches: [[u8; 3]; 4],
}

#[derive(Debug, Clone, Copy)]
pub enum WallpaperKind {
    Live {
        scene: &'static str,
        color: &'static str,
    },
    StaticAsset(&'static str),
}

/// Built-in 1-line wallpaper presets covering live procedural scenes and 4K NFUA artwork.
pub const WALLPAPER_CATALOG: &[WallpaperEntry] = &[
    WallpaperEntry {
        id: "borealis",
        name: "Aurora Borealis (Live)",
        sub: "Live northern lights curtains · aurora-silk (borealis)",
        badge: "LIVE SCENE",
        kind: WallpaperKind::Live {
            scene: "aurora-silk",
            color: "borealis",
        },
        aliases: &[
            "borealis",
            "aurora",
            "aurora silk",
            "northern lights",
            "nordic lights",
        ],
        swatches: [
            [0x09, 0x2a, 0x38],
            [0x14, 0xf1, 0x95],
            [0x38, 0xbd, 0xf8],
            [0xa8, 0x55, 0xf7],
        ],
    },
    WallpaperEntry {
        id: "comets",
        name: "Twilight Comets (Live)",
        sub: "Live dusk sky comet shower · twilight-comets",
        badge: "LIVE SCENE",
        kind: WallpaperKind::Live {
            scene: "twilight-comets",
            color: "default",
        },
        aliases: &["comets", "twilight comets", "twilight", "meteor"],
        swatches: [
            [0x16, 0x12, 0x2a],
            [0x2b, 0x1c, 0x14],
            [0xf5, 0x9e, 0x0b],
            [0x81, 0x8c, 0xf8],
        ],
    },
    WallpaperEntry {
        id: "rain",
        name: "Midnight Rain (Live)",
        sub: "Live neon rain bokeh over midnight glass · midnight-rain",
        badge: "LIVE SCENE",
        kind: WallpaperKind::Live {
            scene: "midnight-rain",
            color: "default",
        },
        aliases: &["rain", "midnight rain", "neon rain"],
        swatches: [
            [0x0a, 0x0f, 0x1c],
            [0x14, 0x20, 0x38],
            [0x38, 0x98, 0xff],
            [0x64, 0xb5, 0xf6],
        ],
    },
    WallpaperEntry {
        id: "sakura",
        name: "Sakura Night (Live)",
        sub: "Live moonlit falling blossom petals · sakura-night",
        badge: "LIVE SCENE",
        kind: WallpaperKind::Live {
            scene: "sakura-night",
            color: "default",
        },
        aliases: &["sakura", "sakura night", "blossom", "petals"],
        swatches: [
            [0x18, 0x10, 0x1e],
            [0xf6, 0xd7, 0xe4],
            [0xd9, 0x6b, 0x90],
            [0xf4, 0x72, 0xb6],
        ],
    },
    WallpaperEntry {
        id: "embers",
        name: "Ember Ridge 4K",
        sub: "4K curated desktop artwork · nfua-ember-ridge-4k",
        badge: "4K ART",
        kind: WallpaperKind::StaticAsset("nfua-ember-ridge-4k"),
        aliases: &["embers", "ember", "ember ridge", "ridge"],
        swatches: [
            [0x18, 0x0c, 0x0a],
            [0x94, 0x2a, 0x12],
            [0xea, 0x58, 0x0c],
            [0xfb, 0x92, 0x3c],
        ],
    },
    WallpaperEntry {
        id: "synthwave",
        name: "Polyhedra Synthwave (Live)",
        sub: "Live neon violet wireframe solids · polyhedra (violet)",
        badge: "LIVE SCENE",
        kind: WallpaperKind::Live {
            scene: "polyhedra",
            color: "violet",
        },
        aliases: &["synthwave", "neon grid", "violet polyhedra", "cyber"],
        swatches: [
            [0x11, 0x08, 0x24],
            [0x4c, 0x1d, 0x95],
            [0xb0, 0x4c, 0xff],
            [0xff, 0x6e, 0xc8],
        ],
    },
    WallpaperEntry {
        id: "chevron",
        name: "Crimson Chevron 4K",
        sub: "4K signature crimson obsidian geometry · nfua-crimson-chevron-4k",
        badge: "4K ART",
        kind: WallpaperKind::StaticAsset("nfua-crimson-chevron-4k"),
        aliases: &["chevron", "crimson chevron", "crimson"],
        swatches: [
            [0x0b, 0x10, 0x18],
            [0x8c, 0x16, 0x2a],
            [0xe5, 0x39, 0x35],
            [0x00, 0x78, 0xd7],
        ],
    },
    WallpaperEntry {
        id: "polyhedra",
        name: "Polyhedra (Live)",
        sub: "Live turning cyan wireframe solids · polyhedra",
        badge: "LIVE SCENE",
        kind: WallpaperKind::Live {
            scene: "polyhedra",
            color: "default",
        },
        aliases: &["polyhedra", "kepler", "geometry", "wireframe"],
        swatches: [
            [0x0a, 0x10, 0x1a],
            [0x10, 0x18, 0x26],
            [0x00, 0xc8, 0xff],
            [0x38, 0xbd, 0xf8],
        ],
    },
    WallpaperEntry {
        id: "emerald",
        name: "Emerald Blade 4K",
        sub: "4K deep forest emerald obsidian · nfua-emerald-blade-4k",
        badge: "4K ART",
        kind: WallpaperKind::StaticAsset("nfua-emerald-blade-4k"),
        aliases: &["emerald", "emerald blade", "blade"],
        swatches: [
            [0x08, 0x14, 0x10],
            [0x0f, 0x51, 0x32],
            [0x10, 0xb9, 0x81],
            [0x34, 0xd3, 0x99],
        ],
    },
    WallpaperEntry {
        id: "amethyst",
        name: "Amethyst Eclipse 4K",
        sub: "4K deep violet eclipse geometry · nfua-amethyst-eclipse-4k",
        badge: "4K ART",
        kind: WallpaperKind::StaticAsset("nfua-amethyst-eclipse-4k"),
        aliases: &["amethyst", "eclipse", "amethyst eclipse"],
        swatches: [
            [0x0d, 0x0a, 0x18],
            [0x4c, 0x1d, 0x95],
            [0x93, 0x33, 0xea],
            [0xc0, 0x84, 0xfc],
        ],
    },
    WallpaperEntry {
        id: "silk",
        name: "Midnight Silk 4K",
        sub: "4K flowing obsidian blue silk · nfua-midnight-silk-4k",
        badge: "4K ART",
        kind: WallpaperKind::StaticAsset("nfua-midnight-silk-4k"),
        aliases: &["silk", "midnight silk"],
        swatches: [
            [0x0b, 0x10, 0x18],
            [0x14, 0x24, 0x3c],
            [0x00, 0x78, 0xd7],
            [0x64, 0xb5, 0xf6],
        ],
    },
];

pub fn find_wallpaper_preset(id_or_query: &str) -> Option<&'static WallpaperEntry> {
    let needle = id_or_query.trim();
    if needle.is_empty() {
        return None;
    }
    WALLPAPER_CATALOG
        .iter()
        .find(|w| w.id.eq_ignore_ascii_case(needle))
        .or_else(|| {
            WALLPAPER_CATALOG.iter().find(|w| {
                w.aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(needle))
            })
        })
}

fn parse_command_line(q: &str) -> Option<(&'static str, &str)> {
    let s = q.trim().trim_start_matches('>').trim();
    if s.is_empty() {
        return None;
    }
    let (head, rest) = match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], s[idx..].trim()),
        None => (s, ""),
    };
    let hl = head.to_ascii_lowercase();
    let verb = match hl.as_str() {
        "theme" | "themes" => "theme",
        "lang" | "language" => "lang",
        "wallpaper" | "wallpapers" => "wallpaper",
        _ => return None,
    };
    Some((verb, rest))
}

fn theme_to_palette_item(p: &ThemePreset, score: f64) -> PaletteItem {
    let acc_rgb = theme::hex_to_rgb(p.accent_hex).unwrap_or((0, 120, 215));
    let mode_lbl = if p.dark_mode { "Dark" } else { "Light" };
    let corners_lbl = if p.rounded_corners { "Rounded" } else { "Sharp 90°" };
    let swatches: Vec<[u8; 3]> = p
        .preview_swatches
        .iter()
        .map(|&(r, g, b)| [r, g, b])
        .collect();
    PaletteItem {
        item_type: "command".into(),
        key: format!("cmd:theme:{}", p.id),
        cat: "commands".into(),
        name: p.name.into(),
        sub: format!("{} · {} · {} · {}", p.category.display_name(), mode_lbl, p.accent_hex, corners_lbl),
        value: p.id.into(),
        num_value: String::new(),
        unit: String::new(),
        badge: "THEME".into(),
        color_rgb: Some([acc_rgb.0, acc_rgb.1, acc_rgb.2]),
        swatch_colors: swatches,
        meta_rows: vec![
            ("Command".into(), format!("theme {}", p.id)),
            ("Category".into(), p.category.display_name().into()),
            ("Mode".into(), format!("{mode_lbl} · {corners_lbl}")),
            ("Accent".into(), p.accent_hex.to_uppercase()),
        ],
        alt_value: p.id.into(),
        third_value: String::new(),
        cmd_kind: "theme".into(),
        cmd_target: p.id.into(),
        score,
        argv: Vec::new(),
    }
}

fn lang_extra_alias(code: &str) -> &'static str {
    match code {
        "uk" => "ukraine українська мова",
        "en" => "english usa us britain",
        "de" => "german deutschland",
        "ja" => "japanese nihongo",
        "es" => "spanish espanol",
        "fr" => "french francais",
        "pl" => "polish poland",
        "zh-Hans" => "chinese simplified china",
        "zh-Hant" => "chinese traditional taiwan hong kong",
        "pt-BR" => "brazilian portuguese",
        "ko" => "korean hangul",
        _ => "",
    }
}

fn lang_badge_rgb(code: &str) -> [u8; 3] {
    match code {
        "uk" => [0x00, 0x78, 0xd7],
        "en" => [0x38, 0x98, 0xff],
        "de" => [0xe0, 0x9f, 0x24],
        "ja" => [0xd9, 0x6b, 0x90],
        _ => {
            let h = code
                .bytes()
                .fold(0x811c_9dc5u32, |acc, b| acc.wrapping_mul(0x0100_0193) ^ u32::from(b));
            let hue = (h % 360) as f64;
            let (r, g, b) = hsl_to_rgb(hue, 0.65, 0.45);
            [r, g, b]
        }
    }
}

fn lang_to_palette_item(m: &LocaleMeta, score: f64) -> PaletteItem {
    let dir_lbl = if m.rtl { "RTL (Right-to-Left)" } else { "LTR (Left-to-Right)" };
    let title = if m.native_name.eq_ignore_ascii_case(m.english_name) {
        format!("{} [{}]", m.english_name, m.code)
    } else {
        format!("{} · {} [{}]", m.english_name, m.native_name, m.code)
    };
    PaletteItem {
        item_type: "command".into(),
        key: format!("cmd:lang:{}", m.code),
        cat: "commands".into(),
        name: title,
        sub: format!("Switch display language → {} ({})", m.code, m.posix_locale),
        value: m.code.into(),
        num_value: String::new(),
        unit: String::new(),
        badge: m.code.to_ascii_uppercase(),
        color_rgb: Some(lang_badge_rgb(m.code)),
        swatch_colors: Vec::new(),
        meta_rows: vec![
            ("Command".into(), format!("lang {}", m.code)),
            ("Language".into(), m.english_name.into()),
            ("Native".into(), m.native_name.into()),
            ("POSIX".into(), m.posix_locale.into()),
            ("Direction".into(), dir_lbl.into()),
        ],
        alt_value: m.posix_locale.into(),
        third_value: String::new(),
        cmd_kind: "lang".into(),
        cmd_target: m.code.into(),
        score,
        argv: Vec::new(),
    }
}

fn wallpaper_to_palette_item(w: &WallpaperEntry, score: f64) -> PaletteItem {
    let kind_lbl = match w.kind {
        WallpaperKind::Live { scene, color } => format!("Live scene ({scene}, {color})"),
        WallpaperKind::StaticAsset(asset) => format!("Static 4K ({asset})"),
    };
    PaletteItem {
        item_type: "command".into(),
        key: format!("cmd:wallpaper:{}", w.id),
        cat: "commands".into(),
        name: w.name.into(),
        sub: w.sub.into(),
        value: w.id.into(),
        num_value: String::new(),
        unit: String::new(),
        badge: w.badge.into(),
        color_rgb: Some(w.swatches[2]),
        swatch_colors: w.swatches.to_vec(),
        meta_rows: vec![
            ("Command".into(), format!("wallpaper {}", w.id)),
            ("Mode".into(), kind_lbl),
            ("Accent Tint".into(), format!(
                "#{:02X}{:02X}{:02X}",
                w.swatches[2][0], w.swatches[2][1], w.swatches[2][2]
            )),
        ],
        alt_value: w.id.into(),
        third_value: String::new(),
        cmd_kind: "wallpaper".into(),
        cmd_target: w.id.into(),
        score,
        argv: Vec::new(),
    }
}

/// Evaluate `theme ...`, `lang ...`, or `wallpaper ...` 1-line OS commands.
pub fn evaluate_os_commands(q: &str) -> Vec<PaletteItem> {
    let Some((verb, arg)) = parse_command_line(q) else {
        return Vec::new();
    };
    match verb {
        "theme" => {
            let all = themes_gallery::all_themes();
            if arg.is_empty() {
                return all
                    .iter()
                    .enumerate()
                    .map(|(i, p)| theme_to_palette_item(p, 200.0 - (i as f64) * 0.5))
                    .collect();
            }
            let mut ranked: Vec<(f64, usize, PaletteItem)> = Vec::new();
            for (i, p) in all.iter().enumerate() {
                let short_id = p.id.strip_prefix("nfua-").unwrap_or(p.id);
                let short_name = p.name.strip_prefix("NFUA ").unwrap_or(p.name);
                let cat_s = p.category.display_name();
                let fields = [p.id, short_id, p.name, short_name, cat_s, p.tagline];
                if let Some(sc) = score_candidate_list(arg, &fields) {
                    ranked.push((sc, i, theme_to_palette_item(p, sc)));
                }
            }
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            ranked.into_iter().take(8).map(|(_, _, it)| it).collect()
        }
        "lang" => {
            if is_blocked_russian_query(arg) {
                return Vec::new();
            }
            if arg.is_empty() {
                return LOCALES
                    .iter()
                    .enumerate()
                    .take(8)
                    .map(|(i, m)| lang_to_palette_item(m, 200.0 - (i as f64) * 0.5))
                    .collect();
            }
            // Exact ISO/BCP-47 alias resolution via i18n first (e.g. `nb`, `zh-tw`, `iw`, `uk_UA`)
            let exact_resolved = i18n::try_resolve_locale(arg).map(|m| m.code);
            let mut ranked: Vec<(f64, usize, PaletteItem)> = Vec::new();
            for (i, m) in LOCALES.iter().enumerate() {
                if i18n::is_blocked_locale_tag(m.code) || m.code.eq_ignore_ascii_case("ru") {
                    continue;
                }
                let posix_short = m.posix_locale.split('.').next().unwrap_or(m.posix_locale);
                let alias = lang_extra_alias(m.code);
                let mut sc = score_candidate_list(
                    arg,
                    &[m.code, m.english_name, m.native_name, posix_short, alias],
                );
                if exact_resolved == Some(m.code) {
                    sc = Some(sc.unwrap_or(0.0).max(222.0));
                }
                if let Some(val) = sc {
                    ranked.push((val, i, lang_to_palette_item(m, val)));
                }
            }
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            ranked.into_iter().take(8).map(|(_, _, it)| it).collect()
        }
        "wallpaper" => {
            if arg.is_empty() {
                return WALLPAPER_CATALOG
                    .iter()
                    .enumerate()
                    .map(|(i, w)| wallpaper_to_palette_item(w, 200.0 - (i as f64) * 0.5))
                    .collect();
            }
            let mut ranked: Vec<(f64, usize, PaletteItem)> = Vec::new();
            for (i, w) in WALLPAPER_CATALOG.iter().enumerate() {
                let mut fields: Vec<&str> = Vec::with_capacity(3 + w.aliases.len());
                fields.push(w.id);
                fields.push(w.name);
                fields.extend_from_slice(w.aliases);
                fields.push(w.sub);
                if let Some(sc) = score_candidate_list(arg, &fields) {
                    ranked.push((sc, i, wallpaper_to_palette_item(w, sc)));
                }
            }
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            ranked.into_iter().take(8).map(|(_, _, it)| it).collect()
        }
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// 4. Read-Only Safety Guard & 1-Line Command Execution
// ---------------------------------------------------------------------------

fn env_truthy(name: &str) -> bool {
    env::var(name)
        .map(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        })
        .unwrap_or(false)
}

fn path_inside_temp(path: &Path) -> bool {
    let tmp = env::temp_dir();
    path.starts_with("/tmp") || path.starts_with(&tmp)
}

/// True when mutations to non-temporary config paths must be refused (agent session, test harness,
/// hidden display, or dry-run mode).
pub fn is_mutation_blocked(target_path: &Path) -> bool {
    let in_tmp = path_inside_temp(target_path);
    !in_tmp
        && (cfg!(test)
            || paths::in_test()
            || paths::in_automation()
            || env_truthy("NFUA_SEARCH_DRYRUN")
            || env_truthy("NFUA_SEARCH_UI_TEST"))
}

fn is_daemon_reload_blocked(target_path: &Path, force_dryrun: bool) -> bool {
    force_dryrun
        || cfg!(test)
        || path_inside_temp(target_path)
        || paths::in_test()
        || paths::in_automation()
        || env_truthy("NFUA_SEARCH_DRYRUN")
        || env_truthy("NFUA_SEARCH_UI_TEST")
}

fn resolve_nfua_config_root(override_root: Option<&Path>) -> PathBuf {
    override_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| paths::xdg_base(XdgKind::Config).join(paths::ROOT))
}

/// Resolve static artwork path using installed directories (`/usr/share/backgrounds/nfua` or
/// `$XDG_DATA_HOME/backgrounds/nfua`) before falling back to canonical path resolution.
fn resolve_wallpaper_asset(stem: &str) -> String {
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_DESKTOP_BACKGROUNDS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    dirs.push(paths::xdg_base(XdgKind::Data).join("backgrounds/nfua"));
    dirs.push(PathBuf::from("/usr/share/backgrounds/nfua"));
    for dir in &dirs {
        for ext in ["png", "jpg", "jpeg", "webp", "bmp"] {
            let cand = dir.join(format!("{stem}.{ext}"));
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    themes_gallery::resolve_static_wallpaper_path(stem)
}

/// Execute a 1-line power command (`theme`, `lang`, or `wallpaper`) with strict safety guards.
pub fn execute_power_command(
    kind: &str,
    target: &str,
    config_root_override: Option<&Path>,
    force_dryrun: bool,
) -> ExecReport {
    let root = resolve_nfua_config_root(config_root_override);
    let reload_blocked = is_daemon_reload_blocked(&root, force_dryrun);

    match kind.trim().to_ascii_lowercase().as_str() {
        "theme" => {
            let Some(preset) = themes_gallery::find_theme(target) else {
                return ExecReport {
                    ok: false,
                    dry_run: force_dryrun,
                    applied: false,
                    message: format!("Unknown theme preset: {target:?}"),
                };
            };
            if force_dryrun || is_mutation_blocked(&root) {
                return ExecReport {
                    ok: true,
                    dry_run: true,
                    applied: false,
                    message: format!(
                        "Read-only guard: would apply theme {} ({}) to {}",
                        preset.name,
                        preset.id,
                        root.display()
                    ),
                };
            }
            if let Err(err) = themes_gallery::apply_theme_to_config_dir(preset, &root) {
                return ExecReport {
                    ok: false,
                    dry_run: false,
                    applied: false,
                    message: err,
                };
            }
            if !reload_blocked {
                theme::reload_shell_daemons(&["nfua-wm", "nfua-taskbar", "nfua-desktop"]);
            }
            ExecReport {
                ok: true,
                dry_run: false,
                applied: true,
                message: format!("Applied theme {} ({})", preset.name, preset.id),
            }
        }
        "lang" => {
            if is_blocked_russian_query(target) {
                return ExecReport {
                    ok: false,
                    dry_run: force_dryrun,
                    applied: false,
                    message: "Unsupported or excluded locale".into(),
                };
            }
            let Some(meta) = i18n::try_resolve_locale(target) else {
                return ExecReport {
                    ok: false,
                    dry_run: force_dryrun,
                    applied: false,
                    message: format!("Unsupported locale: {target:?}"),
                };
            };
            let locale_path = if config_root_override.is_some() {
                root.join("locale.json")
            } else {
                i18n::locale_file()
            };
            if force_dryrun || is_mutation_blocked(&locale_path) {
                return ExecReport {
                    ok: true,
                    dry_run: true,
                    applied: false,
                    message: format!(
                        "Read-only guard: would switch display language to {} ({}) in {}",
                        meta.english_name,
                        meta.code,
                        locale_path.display()
                    ),
                };
            }
            if let Err(err) = i18n::save_locale_to(&locale_path, meta.code) {
                return ExecReport {
                    ok: false,
                    dry_run: false,
                    applied: false,
                    message: err,
                };
            }
            let region_path = root.join("shell").join("region.json");
            if let Some(parent) = region_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut region_patch = Map::new();
            region_patch.insert("display_language".into(), json!(meta.posix_locale));
            let _ = config::merge_write(&region_path, &region_patch, &[], true);
            if !reload_blocked {
                let _ = i18n::set_active_locale(meta.code);
                theme::reload_shell_daemons(&[
                    "nfua-wm",
                    "nfua-taskbar",
                    "nfua-startmenu",
                    "nfua-desktop",
                ]);
            }
            ExecReport {
                ok: true,
                dry_run: false,
                applied: true,
                message: format!(
                    "Switched language to {} — {} ({})",
                    meta.english_name, meta.native_name, meta.code
                ),
            }
        }
        "wallpaper" => {
            let Some(wp) = find_wallpaper_preset(target) else {
                return ExecReport {
                    ok: false,
                    dry_run: force_dryrun,
                    applied: false,
                    message: format!("Unknown wallpaper preset: {target:?}"),
                };
            };
            let desktop_cfg = root.join("desktop").join("config.json");
            if force_dryrun || is_mutation_blocked(&desktop_cfg) {
                return ExecReport {
                    ok: true,
                    dry_run: true,
                    applied: false,
                    message: format!(
                        "Read-only guard: would switch wallpaper to {} in {}",
                        wp.name,
                        desktop_cfg.display()
                    ),
                };
            }
            let mut patch = Map::new();
            patch.insert("wallpaper_hue_shift".into(), json!("off"));
            match wp.kind {
                WallpaperKind::Live { scene, color } => {
                    patch.insert("wallpaper.mode".into(), json!("live"));
                    patch.insert("wallpaper.live".into(), json!(scene));
                    patch.insert("wallpaper.live_color".into(), json!(color));
                }
                WallpaperKind::StaticAsset(stem) => {
                    let resolved = resolve_wallpaper_asset(stem);
                    patch.insert("wallpaper.mode".into(), json!("picture"));
                    patch.insert("wallpaper.image".into(), json!(resolved));
                    patch.insert("wallpaper.style".into(), json!("fill"));
                    patch.insert("wallpaper.live".into(), json!("off"));
                }
            }
            if let Err(err) = config::merge_write(&desktop_cfg, &patch, &[], true) {
                return ExecReport {
                    ok: false,
                    dry_run: false,
                    applied: false,
                    message: format!("write desktop/config.json: {err}"),
                };
            }
            if !reload_blocked {
                theme::reload_shell_daemons(&["nfua-desktop"]);
            }
            ExecReport {
                ok: true,
                dry_run: false,
                applied: true,
                message: format!("Wallpaper switched to {}", wp.name),
            }
        }
        other => ExecReport {
            ok: false,
            dry_run: force_dryrun,
            applied: false,
            message: format!("Unknown power command kind: {other:?}"),
        },
    }
}

/// Check compatibility helper referencing `WallpaperPresetHint` variants cleanly.
#[allow(dead_code)]
fn _describe_hint(h: WallpaperPresetHint) -> &'static str {
    match h {
        WallpaperPresetHint::StaticAsset(_) => "picture",
        WallpaperPresetHint::LiveScene { .. } => "live",
        WallpaperPresetHint::SolidColor(_) => "color",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_root(tag: &str) -> PathBuf {
        let pkg = option_env!("CARGO_PKG_NAME").unwrap_or("pkg");
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "nfua-power-cmd-{pkg}-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_unit_and_data_rate_conversions() {
        let cases = [
            ("64 gb to mib", "61035.15625 MiB", "MiB"),
            ("2 tb to gib", "1862.645149 GiB", "GiB"),
            ("512 mb to kb", "512000 KB", "KB"),
            ("1000 mbps to mb/s", "125 MB/s", "MB/s"),
            ("100 km to mi", "62.13711922 mi", "mi"),
            ("72 f to c", "22.22222222 °C", "°C"),
            ("32 c to f", "89.6 °F", "°F"),
            ("10 kg to lb", "22.04622622 lb", "lb"),
            ("180 cm to ft", "5.905511811 ft", "ft"),
            ("240 mph to kmh", "386.24256 km/h", "km/h"),
        ];
        for (q, expected_val, expected_unit) in cases {
            let it = evaluate_unit_conversion(q)
                .unwrap_or_else(|| panic!("expected conversion for {q:?}"));
            assert_eq!(it.item_type, "calc", "{q}");
            assert_eq!(it.value, expected_val, "value mismatch for {q}");
            assert_eq!(it.unit, expected_unit, "unit mismatch for {q}");
            assert_eq!(it.name, format!("= {expected_val}"), "name mismatch for {q}");
            assert!(!it.alt_value.is_empty(), "numeric alt_value missing for {q}");
            assert!(!it.badge.is_empty(), "badge missing for {q}");
        }
        // Compact spacing and negative temperatures
        assert_eq!(
            evaluate_unit_conversion("-40c to f").map(|r| r.value),
            Some("-40 °F".into())
        );
        assert_eq!(
            evaluate_unit_conversion("1 gbps in mib/s").map(|r| r.unit),
            Some("MiB/s".into())
        );
        // Non-unit / unrelated text never triggers unit converter
        assert!(evaluate_unit_conversion("go to home").is_none());
        assert!(evaluate_unit_conversion("255 to hex").is_none());
    }

    #[test]
    fn test_color_swatch_inspector_hex_rgb_hsl_and_contrast() {
        let blue = evaluate_color_inspector("#0078D7").expect("#0078D7");
        assert_eq!(blue.item_type, "color");
        assert_eq!(blue.name, "#0078D7");
        assert_eq!(blue.value, "#0078D7");
        assert_eq!(blue.color_rgb, Some([0, 120, 215]));
        assert_eq!(blue.alt_value, "rgb(0, 120, 215)");
        assert_eq!(blue.third_value, "hsl(207°, 100%, 42%)");
        assert!(blue.sub.contains("rgb(0, 120, 215)"));
        assert!(blue.sub.contains("hsl(207°, 100%, 42%)"));
        assert!(blue.sub.contains("dark"));
        assert!(blue.sub.contains("light"));

        let cream = evaluate_color_inspector("#FAF5EB").expect("#FAF5EB");
        assert_eq!(cream.color_rgb, Some([250, 245, 235]));
        assert_eq!(cream.alt_value, "rgb(250, 245, 235)");

        let via_rgb = evaluate_color_inspector("rgb(0, 120, 215)").expect("rgb(...)");
        assert_eq!(via_rgb.name, "#0078D7");
        assert_eq!(via_rgb.color_rgb, Some([0, 120, 215]));
        assert_eq!(via_rgb.third_value, "hsl(207°, 100%, 42%)");

        // Shorthand 3-digit hex & out-of-range rejection
        let short = evaluate_color_inspector("#f80").expect("#f80");
        assert_eq!(short.color_rgb, Some([255, 136, 0]));
        assert!(evaluate_color_inspector("rgb(300, 0, 0)").is_none());
        assert!(evaluate_color_inspector("#12345").is_none());
    }

    #[test]
    fn test_theme_fuzzy_matching_covers_all_presets() {
        let queries = [
            ("theme warm cream", "warm-cream"),
            ("theme obsidian", "nfua-obsidian"),
            ("theme midnight neon", "midnight-neon"),
            ("theme sakura", "sakura-pastel"),
            ("theme esports", "esports-stealth"),
            ("theme classic", "classic-sharp"),
            ("theme latte", "latte-linen"),
            ("theme sky", "sky-pastel"),
            ("theme nordic", "nordic-slate"),
            ("theme amber", "amber-dusk"),
        ];
        for (q, expected_id) in queries {
            let hits = evaluate_os_commands(q);
            assert!(!hits.is_empty(), "expected hits for {q:?}");
            assert_eq!(hits[0].cmd_kind, "theme");
            assert_eq!(hits[0].cmd_target, expected_id, "query {q:?} matched wrong top theme");
            assert_eq!(hits[0].swatch_colors.len(), 4);
        }
        // Bare `theme` lists all 10 curated themes
        assert_eq!(evaluate_os_commands("theme").len(), 10);
    }

    #[test]
    fn test_lang_fuzzy_matching_covers_111_and_strict_zero_russian() {
        assert_eq!(LOCALES.len(), 111);
        for (q, expected_code) in [
            ("lang uk", "uk"),
            ("lang ukrainian", "uk"),
            ("lang en", "en"),
            ("lang de", "de"),
            ("lang german", "de"),
            ("lang ja", "ja"),
            ("lang japanese", "ja"),
            ("lang pt-BR", "pt-BR"),
            ("lang zh-Hant", "zh-Hant"),
        ] {
            let hits = evaluate_os_commands(q);
            assert!(!hits.is_empty(), "expected language hits for {q:?}");
            assert_eq!(hits[0].cmd_kind, "lang");
            assert_eq!(hits[0].cmd_target, expected_code, "query {q:?}");
        }

        // Verify ALL 111 locales resolve cleanly when queried by code
        for meta in LOCALES {
            let q = format!("lang {}", meta.code);
            let hits = evaluate_os_commands(&q);
            assert!(
                hits.iter().any(|h| h.cmd_target == meta.code),
                "locale {} not returned by {q:?}",
                meta.code
            );
            assert!(!i18n::is_blocked_locale_tag(meta.code));
        }

        // Strict ZERO-Russian checks!
        for blocked in [
            "lang ru",
            "lang ru_RU",
            "lang ru-RU",
            "lang rus",
            "lang russian",
            "lang \u{0440}\u{0443}\u{0441}\u{0441}\u{043a}\u{0438}\u{0439}",
            "lang \u{0440}\u{043e}\u{0441}\u{0456}\u{0439}\u{0441}\u{044c}\u{043a}\u{0430}",
        ] {
            let hits = evaluate_os_commands(blocked);
            assert!(
                hits.is_empty(),
                "blocked Russian query {blocked:?} must return ZERO hits, got {hits:?}"
            );
        }
        let rep = execute_power_command("lang", "ru", None, true);
        assert!(!rep.ok);
    }

    #[test]
    fn test_wallpaper_fuzzy_matching_and_guarded_temp_execution() {
        for (q, expected_id) in [
            ("wallpaper borealis", "borealis"),
            ("wallpaper comets", "comets"),
            ("wallpaper rain", "rain"),
            ("wallpaper sakura", "sakura"),
            ("wallpaper embers", "embers"),
            ("wallpaper synthwave", "synthwave"),
            ("wallpaper chevron", "chevron"),
        ] {
            let hits = evaluate_os_commands(q);
            assert!(!hits.is_empty(), "expected wallpaper hits for {q:?}");
            assert_eq!(hits[0].cmd_kind, "wallpaper");
            assert_eq!(hits[0].cmd_target, expected_id, "query {q:?}");
            assert_eq!(hits[0].swatch_colors.len(), 4);
        }

        // Non-tmp config root is strictly guarded in tests/agent sessions!
        let real_like = PathBuf::from("/home/someone/.config/nfua");
        assert!(is_mutation_blocked(&real_like));
        let guarded = execute_power_command("theme", "warm-cream", Some(&real_like), false);
        assert!(guarded.ok && guarded.dry_run && !guarded.applied);

        // Temp sandbox executes full config writes cleanly without touching ~/.config
        let tmp = make_temp_root("exec");
        let t_rep = execute_power_command("theme", "warm-cream", Some(&tmp), false);
        assert!(t_rep.ok && t_rep.applied && !t_rep.dry_run);
        let theme_json = config::read(&tmp.join("shell/theme.json"));
        assert_eq!(theme_json.get("active_preset").and_then(Value::as_str), Some("warm-cream"));
        assert_eq!(theme_json.get("shell").and_then(Value::as_str), Some("light"));

        let l_rep = execute_power_command("lang", "uk", Some(&tmp), false);
        assert!(l_rep.ok && l_rep.applied);
        assert_eq!(
            i18n::load_locale_from(&tmp.join("locale.json")).as_deref(),
            Some("uk")
        );
        let region_json = config::read(&tmp.join("shell/region.json"));
        assert_eq!(
            region_json.get("display_language").and_then(Value::as_str),
            Some("uk_UA.UTF-8")
        );
        assert!(
            !tmp.join("region.json").exists(),
            "lang must write to shell/region.json, not root region.json"
        );

        let w_rep = execute_power_command("wallpaper", "borealis", Some(&tmp), false);
        assert!(w_rep.ok && w_rep.applied);
        let d_cfg = config::read(&tmp.join("desktop/config.json"));
        assert_eq!(
            d_cfg.get("wallpaper").and_then(|v| v.get("mode")).and_then(Value::as_str),
            Some("live")
        );
        assert_eq!(
            d_cfg.get("wallpaper").and_then(|v| v.get("live")).and_then(Value::as_str),
            Some("aurora-silk")
        );
        assert_eq!(
            d_cfg.get("wallpaper").and_then(|v| v.get("live_color")).and_then(Value::as_str),
            Some("borealis")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_kelvin_sign_unit_conversion_never_panics() {
        for q in ["100K to C", "100 K to C", "300 K to K", "K to C"] {
            let r = std::panic::catch_unwind(|| evaluate_unit_conversion(q));
            assert!(r.is_ok(), "panicked on Kelvin sign query {q:?}");
        }
    }
}
