//! Global keyboard layout registry, 2-letter uppercase badges, blocked-layout policy,
//! dead-key glyph mapping, and offline keycap legend tables (primary, shifted, AltGr/IME).
//!
//! Zero hardcoded US/UA-only assumption: single-layout systems default to `["us"]`,
//! and 29+ major global layouts work seamlessly both with and without `libxkbcommon`.

/// Maximum number of concurrent XKB layout groups supported by X11/XKB.
pub const MAX_XKB_GROUPS: usize = 4;

/// Canonical (primary, shifted, altgr) keycap legend for one physical key.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyLegend {
    pub main: String,
    pub shifted: String,
    pub altgr: String,
}

impl KeyLegend {
    pub fn new(main: impl Into<String>, shifted: impl Into<String>, altgr: impl Into<String>) -> Self {
        Self {
            main: main.into(),
            shifted: shifted.into(),
            altgr: altgr.into(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LayoutMeta {
    code: &'static str,
    badge: &'static str,
    name: &'static str,
}

const LAYOUT_META: &[LayoutMeta] = &[
    LayoutMeta { code: "us", badge: "US", name: "English (US)" },
    LayoutMeta { code: "gb", badge: "GB", name: "English (UK)" },
    LayoutMeta { code: "au", badge: "AU", name: "English (Australia)" },
    LayoutMeta { code: "ca", badge: "CA", name: "Canadian" },
    LayoutMeta { code: "ie", badge: "IE", name: "Irish" },
    LayoutMeta { code: "nz", badge: "NZ", name: "English (New Zealand)" },
    LayoutMeta { code: "za", badge: "ZA", name: "English (South Africa)" },
    LayoutMeta { code: "ua", badge: "UA", name: "Ukrainian" },
    LayoutMeta { code: "de", badge: "DE", name: "German" },
    LayoutMeta { code: "at", badge: "AT", name: "German (Austria)" },
    LayoutMeta { code: "ch", badge: "CH", name: "Swiss" },
    LayoutMeta { code: "fr", badge: "FR", name: "French" },
    LayoutMeta { code: "be", badge: "BE", name: "Belgian" },
    LayoutMeta { code: "es", badge: "ES", name: "Spanish" },
    LayoutMeta { code: "latam", badge: "LA", name: "Spanish (Latin America)" },
    LayoutMeta { code: "it", badge: "IT", name: "Italian" },
    LayoutMeta { code: "pl", badge: "PL", name: "Polish" },
    LayoutMeta { code: "pt", badge: "PT", name: "Portuguese" },
    LayoutMeta { code: "br", badge: "BR", name: "Portuguese (Brazil)" },
    LayoutMeta { code: "nl", badge: "NL", name: "Dutch" },
    LayoutMeta { code: "se", badge: "SE", name: "Swedish" },
    LayoutMeta { code: "no", badge: "NO", name: "Norwegian" },
    LayoutMeta { code: "dk", badge: "DK", name: "Danish" },
    LayoutMeta { code: "fi", badge: "FI", name: "Finnish" },
    LayoutMeta { code: "is", badge: "IS", name: "Icelandic" },
    LayoutMeta { code: "cz", badge: "CZ", name: "Czech" },
    LayoutMeta { code: "sk", badge: "SK", name: "Slovak" },
    LayoutMeta { code: "hu", badge: "HU", name: "Hungarian" },
    LayoutMeta { code: "ro", badge: "RO", name: "Romanian" },
    LayoutMeta { code: "tr", badge: "TR", name: "Turkish" },
    LayoutMeta { code: "gr", badge: "GR", name: "Greek" },
    LayoutMeta { code: "el", badge: "GR", name: "Greek" },
    LayoutMeta { code: "il", badge: "HE", name: "Hebrew" },
    LayoutMeta { code: "he", badge: "HE", name: "Hebrew" },
    LayoutMeta { code: "ara", badge: "AR", name: "Arabic" },
    LayoutMeta { code: "ar", badge: "AR", name: "Arabic" },
    LayoutMeta { code: "eg", badge: "AR", name: "Arabic (Egypt)" },
    LayoutMeta { code: "iq", badge: "AR", name: "Arabic (Iraq)" },
    LayoutMeta { code: "ma", badge: "AR", name: "Arabic (Morocco)" },
    LayoutMeta { code: "sy", badge: "AR", name: "Arabic (Syria)" },
    LayoutMeta { code: "jp", badge: "JP", name: "Japanese" },
    LayoutMeta { code: "ja", badge: "JP", name: "Japanese" },
    LayoutMeta { code: "kr", badge: "KR", name: "Korean" },
    LayoutMeta { code: "ko", badge: "KR", name: "Korean" },
    LayoutMeta { code: "bg", badge: "BG", name: "Bulgarian" },
    LayoutMeta { code: "hr", badge: "HR", name: "Croatian" },
    LayoutMeta { code: "si", badge: "SI", name: "Slovenian" },
    LayoutMeta { code: "rs", badge: "RS", name: "Serbian" },
    LayoutMeta { code: "lt", badge: "LT", name: "Lithuanian" },
    LayoutMeta { code: "lv", badge: "LV", name: "Latvian" },
    LayoutMeta { code: "ee", badge: "EE", name: "Estonian" },
    LayoutMeta { code: "cn", badge: "CN", name: "Chinese" },
    LayoutMeta { code: "tw", badge: "TW", name: "Taiwanese" },
    LayoutMeta { code: "vn", badge: "VN", name: "Vietnamese" },
    LayoutMeta { code: "th", badge: "TH", name: "Thai" },
    LayoutMeta { code: "in", badge: "IN", name: "Indian" },
    LayoutMeta { code: "ir", badge: "FA", name: "Persian" },
    LayoutMeta { code: "pk", badge: "UR", name: "Urdu" },
    LayoutMeta { code: "ge", badge: "GE", name: "Georgian" },
    LayoutMeta { code: "am", badge: "AM", name: "Armenian" },
    LayoutMeta { code: "az", badge: "AZ", name: "Azerbaijani" },
    LayoutMeta { code: "kz", badge: "KZ", name: "Kazakh" },
    LayoutMeta { code: "uz", badge: "UZ", name: "Uzbek" },
    LayoutMeta { code: "by", badge: "BY", name: "Belarusian" },
    LayoutMeta { code: "md", badge: "MD", name: "Moldavian" },
    LayoutMeta { code: "al", badge: "AL", name: "Albanian" },
    LayoutMeta { code: "mk", badge: "MK", name: "Macedonian" },
    LayoutMeta { code: "epo", badge: "EO", name: "Esperanto" },
];

/// Extract the lowercase base layout identifier from `raw` (stripping `(variant)` and `:group`).
pub fn base_layout_code(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let before_paren = trimmed.split('(').next().unwrap_or("");
    let before_colon = before_paren.split(':').next().unwrap_or("");
    before_colon.trim().to_string()
}

/// Extract an optional inline variant from `raw`, e.g. `"de(nodeadkeys)"` -> `"nodeadkeys"`.
pub fn inline_variant(raw: &str) -> Option<String> {
    let start = raw.find('(')?;
    let rest = &raw[start + 1..];
    let end = rest.find(')')?;
    let v = rest[..end].trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

/// Policy guard: Russian layouts (`ru`, `rus`, `ru-*`, `ru_*`) are strictly excluded
/// and never shown, suggested, or defaulted to.
pub fn is_blocked_layout(raw: &str) -> bool {
    let base = base_layout_code(raw);
    if base.is_empty() {
        return false;
    }
    let primary = base.split(['-', '_']).next().unwrap_or("");
    matches!(primary, "ru" | "rus" | "russia" | "russian")
}

/// Map friendly ISO codes (`ar`, `he`, `el`, `ja`, `ko`) to canonical XKB `evdev` layout codes
/// for `libxkbcommon` compilation.
pub fn xkb_compile_alias(code: &str) -> &str {
    match code {
        "ar" => "ara",
        "he" => "il",
        "el" => "gr",
        "ja" => "jp",
        "ko" => "kr",
        other => other,
    }
}

/// Sanitize a list of `(layout, variant)` entries:
/// - trims tokens and filters out empty or blocked (`ru*`) entries
/// - preserves inline `(variant)` if separate variant is empty
/// - caps at [`MAX_XKB_GROUPS`] (4)
/// - falls back to `(["us"], [""])` if empty
pub fn sanitize_layout_pairs(layouts: &[&str], variants: &[&str]) -> (Vec<String>, Vec<String>) {
    let mut out_l = Vec::new();
    let mut out_v = Vec::new();
    for (i, &raw_l) in layouts.iter().enumerate() {
        if out_l.len() >= MAX_XKB_GROUPS {
            break;
        }
        let trimmed = raw_l.trim();
        if trimmed.is_empty() || is_blocked_layout(trimmed) {
            continue;
        }
        let base = base_layout_code(trimmed);
        if base.is_empty() || is_blocked_layout(&base) {
            continue;
        }
        let explicit_v = variants.get(i).map(|s| s.trim()).unwrap_or("");
        let var = if !explicit_v.is_empty() {
            explicit_v.to_string()
        } else {
            inline_variant(trimmed).unwrap_or_default()
        };
        out_l.push(base);
        out_v.push(var);
    }
    if out_l.is_empty() {
        out_l.push("us".to_string());
        out_v.push(String::new());
    }
    (out_l, out_v)
}

/// Clean 2-letter uppercase pill badge for an XKB layout code (never `"RU"`).
pub fn layout_badge(code: &str) -> String {
    if is_blocked_layout(code) {
        return "US".to_string();
    }
    let base = base_layout_code(code);
    if base.is_empty() {
        return "US".to_string();
    }
    if let Some(m) = LAYOUT_META.iter().find(|m| m.code == base) {
        return m.badge.to_string();
    }
    let clean: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(2)
        .collect::<String>()
        .to_ascii_uppercase();
    if clean.is_empty() || clean == "RU" {
        "US".to_string()
    } else {
        clean
    }
}

/// Human-readable layout description for pill tooltips and status diagnostics.
pub fn layout_display_name(code: &str, variant: &str) -> String {
    if is_blocked_layout(code) {
        return "English (US)".to_string();
    }
    let base = base_layout_code(code);
    let label = LAYOUT_META
        .iter()
        .find(|m| m.code == base)
        .map(|m| m.name)
        .unwrap_or(base.as_str());
    let v = variant.trim();
    if v.is_empty() {
        format!("{label} ({})", layout_badge(&base))
    } else {
        format!("{label} — {v} ({})", layout_badge(&base))
    }
}

/// Printable symbol for XKB dead keys and IME mode keys whose `xkb_keysym_to_utf8` is empty.
pub fn dead_keysym_glyph(keysym_name: &str) -> Option<&'static str> {
    match keysym_name {
        "dead_acute" => Some("´"),
        "dead_grave" => Some("`"),
        "dead_circumflex" => Some("^"),
        "dead_tilde" => Some("~"),
        "dead_diaeresis" => Some("¨"),
        "dead_abovering" => Some("°"),
        "dead_caron" => Some("ˇ"),
        "dead_breve" => Some("˘"),
        "dead_macron" => Some("¯"),
        "dead_cedilla" => Some("¸"),
        "dead_ogonek" => Some("˛"),
        "dead_doubleacute" => Some("˝"),
        "dead_abovedot" => Some("˙"),
        "dead_belowdot" => Some("."),
        "dead_stroke" => Some("/"),
        "dead_iota" => Some("ͺ"),
        "Zenkaku_Hankaku" => Some("半/全"),
        "Kanji" => Some("漢字"),
        "Hiragana_Katakana" => Some("かな"),
        "Muhenkan" => Some("無変換"),
        "Henkan" | "Henkan_Mode" => Some("変換"),
        "Hangul" => Some("한/영"),
        "Hangul_Hanja" => Some("漢字"),
        _ => None,
    }
}

/// Convert raw `(base, shifted)` characters into `(main_label, shifted_label)` following physical
/// keycap conventions: single-case letters fold to uppercase primary with empty shifted legend;
/// dual-symbol / mixed-script keys retain `(base, shifted)`.
pub fn normalize_pair(base: &str, shifted: &str) -> (String, String) {
    if base.is_empty() {
        return (shifted.to_string(), String::new());
    }
    // Turkish I/İ distinction: `ı`/`I` vs `i`/`İ`
    if base == "i" && shifted == "İ" {
        return ("İ".to_string(), String::new());
    }
    if base == "ı" && shifted == "I" {
        return ("I".to_string(), String::new());
    }
    let up = base.to_uppercase();
    if up == shifted || (shifted.is_empty() && base.chars().all(|c| c.is_alphabetic())) {
        (up, String::new())
    } else {
        (base.to_string(), shifted.to_string())
    }
}

/// Base US ANSI 47-key `(base, shifted)` map.
const US_BASE: &[(&str, &str, &str)] = &[
    ("TLDE", "`", "~"),
    ("AE01", "1", "!"),
    ("AE02", "2", "@"),
    ("AE03", "3", "#"),
    ("AE04", "4", "$"),
    ("AE05", "5", "%"),
    ("AE06", "6", "^"),
    ("AE07", "7", "&"),
    ("AE08", "8", "*"),
    ("AE09", "9", "("),
    ("AE10", "0", ")"),
    ("AE11", "-", "_"),
    ("AE12", "=", "+"),
    ("AD01", "q", "Q"),
    ("AD02", "w", "W"),
    ("AD03", "e", "E"),
    ("AD04", "r", "R"),
    ("AD05", "t", "T"),
    ("AD06", "y", "Y"),
    ("AD07", "u", "U"),
    ("AD08", "i", "I"),
    ("AD09", "o", "O"),
    ("AD10", "p", "P"),
    ("AD11", "[", "{"),
    ("AD12", "]", "}"),
    ("BKSL", "\\", "|"),
    ("AC01", "a", "A"),
    ("AC02", "s", "S"),
    ("AC03", "d", "D"),
    ("AC04", "f", "F"),
    ("AC05", "g", "G"),
    ("AC06", "h", "H"),
    ("AC07", "j", "J"),
    ("AC08", "k", "K"),
    ("AC09", "l", "L"),
    ("AC10", ";", ":"),
    ("AC11", "'", "\""),
    ("AB01", "z", "Z"),
    ("AB02", "x", "X"),
    ("AB03", "c", "C"),
    ("AB04", "v", "V"),
    ("AB05", "b", "B"),
    ("AB06", "n", "N"),
    ("AB07", "m", "M"),
    ("AB08", ",", "<"),
    ("AB09", ".", ">"),
    ("AB10", "/", "?"),
];

const GB_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "`", "¬"),
    ("AE02", "2", "\""),
    ("AE03", "3", "£"),
    ("BKSL", "#", "~"),
    ("AC11", "'", "@"),
];

const UA_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "'", "₴"),
    ("AE02", "2", "\""),
    ("AE03", "3", "№"),
    ("AE04", "4", ";"),
    ("AE06", "6", ":"),
    ("AE07", "7", "?"),
    ("AD01", "й", "Й"),
    ("AD02", "ц", "Ц"),
    ("AD03", "у", "У"),
    ("AD04", "к", "К"),
    ("AD05", "е", "Е"),
    ("AD06", "н", "Н"),
    ("AD07", "г", "Г"),
    ("AD08", "ш", "Ш"),
    ("AD09", "щ", "Щ"),
    ("AD10", "з", "З"),
    ("AD11", "х", "Х"),
    ("AD12", "ї", "Ї"),
    ("BKSL", "ґ", "Ґ"),
    ("AC01", "ф", "Ф"),
    ("AC02", "і", "І"),
    ("AC03", "в", "В"),
    ("AC04", "а", "А"),
    ("AC05", "п", "П"),
    ("AC06", "р", "Р"),
    ("AC07", "о", "О"),
    ("AC08", "л", "Л"),
    ("AC09", "д", "Д"),
    ("AC10", "ж", "Ж"),
    ("AC11", "є", "Є"),
    ("AB01", "я", "Я"),
    ("AB02", "ч", "Ч"),
    ("AB03", "с", "С"),
    ("AB04", "м", "М"),
    ("AB05", "и", "И"),
    ("AB06", "т", "Т"),
    ("AB07", "ь", "Ь"),
    ("AB08", "б", "Б"),
    ("AB09", "ю", "Ю"),
    ("AB10", ".", ","),
];

const DE_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "^", "°"),
    ("AE02", "2", "\""),
    ("AE03", "3", "§"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "ß", "?"),
    ("AE12", "´", "`"),
    ("AD06", "z", "Z"),
    ("AD11", "ü", "Ü"),
    ("AD12", "+", "*"),
    ("BKSL", "#", "'"),
    ("AC10", "ö", "Ö"),
    ("AC11", "ä", "Ä"),
    ("AB01", "y", "Y"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const CH_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "§", "°"),
    ("AE01", "1", "+"),
    ("AE02", "2", "\""),
    ("AE03", "3", "*"),
    ("AE04", "4", "ç"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "'", "?"),
    ("AE12", "^", "`"),
    ("AD06", "z", "Z"),
    ("AD11", "ü", "è"),
    ("AD12", "¨", "!"),
    ("BKSL", "$", "£"),
    ("AC10", "ö", "é"),
    ("AC11", "ä", "à"),
    ("AB01", "y", "Y"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const FR_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "²", "~"),
    ("AE01", "&", "1"),
    ("AE02", "é", "2"),
    ("AE03", "\"", "3"),
    ("AE04", "'", "4"),
    ("AE05", "(", "5"),
    ("AE06", "-", "6"),
    ("AE07", "è", "7"),
    ("AE08", "_", "8"),
    ("AE09", "ç", "9"),
    ("AE10", "à", "0"),
    ("AE11", ")", "°"),
    ("AD01", "a", "A"),
    ("AD02", "z", "Z"),
    ("AD11", "^", "¨"),
    ("AD12", "$", "£"),
    ("BKSL", "*", "µ"),
    ("AC01", "q", "Q"),
    ("AC10", "m", "M"),
    ("AC11", "ù", "%"),
    ("AB01", "w", "W"),
    ("AB07", ",", "?"),
    ("AB08", ";", "."),
    ("AB09", ":", "/"),
    ("AB10", "!", "§"),
];

const BE_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "²", "³"),
    ("AE01", "&", "1"),
    ("AE02", "é", "2"),
    ("AE03", "\"", "3"),
    ("AE04", "'", "4"),
    ("AE05", "(", "5"),
    ("AE06", "§", "6"),
    ("AE07", "è", "7"),
    ("AE08", "!", "8"),
    ("AE09", "ç", "9"),
    ("AE10", "à", "0"),
    ("AE11", ")", "°"),
    ("AE12", "-", "_"),
    ("AD01", "a", "A"),
    ("AD02", "z", "Z"),
    ("AD11", "^", "¨"),
    ("AD12", "$", "*"),
    ("BKSL", "µ", "£"),
    ("AC01", "q", "Q"),
    ("AC10", "m", "M"),
    ("AC11", "ù", "%"),
    ("AB01", "w", "W"),
    ("AB07", ",", "?"),
    ("AB08", ";", "."),
    ("AB09", ":", "/"),
    ("AB10", "=", "+"),
];

const ES_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "º", "ª"),
    ("AE02", "2", "\""),
    ("AE03", "3", "·"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "'", "?"),
    ("AE12", "¡", "¿"),
    ("AD11", "`", "^"),
    ("AD12", "+", "*"),
    ("BKSL", "ç", "Ç"),
    ("AC10", "ñ", "Ñ"),
    ("AC11", "´", "¨"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const LATAM_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "|", "°"),
    ("AE02", "2", "\""),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "'", "?"),
    ("AE12", "¿", "¡"),
    ("AD11", "´", "¨"),
    ("AD12", "+", "*"),
    ("BKSL", "}", "]"),
    ("AC10", "ñ", "Ñ"),
    ("AC11", "{", "["),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const IT_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "\\", "|"),
    ("AE02", "2", "\""),
    ("AE03", "3", "£"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "'", "?"),
    ("AE12", "ì", "^"),
    ("AD11", "è", "é"),
    ("AD12", "+", "*"),
    ("BKSL", "ù", "§"),
    ("AC10", "ò", "ç"),
    ("AC11", "à", "°"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const PT_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "\\", "|"),
    ("AE02", "2", "\""),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "'", "?"),
    ("AE12", "«", "»"),
    ("AD11", "+", "*"),
    ("AD12", "´", "`"),
    ("BKSL", "~", "^"),
    ("AC10", "ç", "Ç"),
    ("AC11", "º", "ª"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const BR_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "'", "\""),
    ("AE06", "6", "¨"),
    ("AD11", "´", "`"),
    ("AD12", "[", "{"),
    ("BKSL", "]", "}"),
    ("AC10", "ç", "Ç"),
    ("AC11", "~", "^"),
    ("AB10", ";", ":"),
];

const SE_FI_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "§", "½"),
    ("AE02", "2", "\""),
    ("AE04", "4", "¤"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "+", "?"),
    ("AE12", "´", "`"),
    ("AD11", "å", "Å"),
    ("AD12", "¨", "^"),
    ("BKSL", "'", "*"),
    ("AC10", "ö", "Ö"),
    ("AC11", "ä", "Ä"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const NO_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "|", "§"),
    ("AE02", "2", "\""),
    ("AE04", "4", "¤"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "+", "?"),
    ("AE12", "\\", "`"),
    ("AD11", "å", "Å"),
    ("AD12", "¨", "^"),
    ("BKSL", "'", "*"),
    ("AC10", "ø", "Ø"),
    ("AC11", "æ", "Æ"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const DK_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "½", "§"),
    ("AE02", "2", "\""),
    ("AE04", "4", "¤"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "+", "?"),
    ("AE12", "´", "`"),
    ("AD11", "å", "Å"),
    ("AD12", "¨", "^"),
    ("BKSL", "'", "*"),
    ("AC10", "æ", "Æ"),
    ("AC11", "ø", "Ø"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const CZ_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", ";", "°"),
    ("AE01", "+", "1"),
    ("AE02", "ě", "2"),
    ("AE03", "š", "3"),
    ("AE04", "č", "4"),
    ("AE05", "ř", "5"),
    ("AE06", "ž", "6"),
    ("AE07", "ý", "7"),
    ("AE08", "á", "8"),
    ("AE09", "í", "9"),
    ("AE10", "é", "0"),
    ("AE11", "=", "%"),
    ("AE12", "´", "ˇ"),
    ("AD06", "z", "Z"),
    ("AD11", "ú", "/"),
    ("AD12", ")", "("),
    ("BKSL", "¨", "'"),
    ("AC10", "ů", "\""),
    ("AC11", "§", "!"),
    ("AB01", "y", "Y"),
    ("AB08", ",", "?"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const SK_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", ";", "°"),
    ("AE01", "+", "1"),
    ("AE02", "ľ", "2"),
    ("AE03", "š", "3"),
    ("AE04", "č", "4"),
    ("AE05", "ť", "5"),
    ("AE06", "ž", "6"),
    ("AE07", "ý", "7"),
    ("AE08", "á", "8"),
    ("AE09", "í", "9"),
    ("AE10", "é", "0"),
    ("AE11", "=", "%"),
    ("AE12", "´", "ˇ"),
    ("AD06", "z", "Z"),
    ("AD11", "ú", "/"),
    ("AD12", "ä", "("),
    ("BKSL", "ň", ")"),
    ("AC10", "ô", "\""),
    ("AC11", "§", "!"),
    ("AB01", "y", "Y"),
    ("AB08", ",", "?"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const HU_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "0", "§"),
    ("AE01", "1", "'"),
    ("AE02", "2", "\""),
    ("AE03", "3", "+"),
    ("AE04", "4", "!"),
    ("AE06", "6", "/"),
    ("AE07", "7", "="),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "ö", "Ö"),
    ("AE11", "ü", "Ü"),
    ("AE12", "ó", "Ó"),
    ("AD06", "z", "Z"),
    ("AD11", "ő", "Ő"),
    ("AD12", "ú", "Ú"),
    ("BKSL", "ű", "Ű"),
    ("AC10", "é", "É"),
    ("AC11", "á", "Á"),
    ("AB01", "y", "Y"),
    ("AB08", ",", "?"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const TR_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "\"", "é"),
    ("AE02", "2", "'"),
    ("AE03", "3", "^"),
    ("AE04", "4", "+"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "*", "?"),
    ("AE12", "-", "_"),
    ("AD08", "ı", "I"),
    ("AD11", "ğ", "Ğ"),
    ("AD12", "ü", "Ü"),
    ("BKSL", ",", ";"),
    ("AC10", "ş", "Ş"),
    ("AC11", "i", "İ"),
    ("AB08", "ö", "Ö"),
    ("AB09", "ç", "Ç"),
    ("AB10", ".", ":"),
];

const GR_OVERRIDES: &[(&str, &str, &str)] = &[
    ("AD01", ";", ":"),
    ("AD02", "ς", "Σ"),
    ("AD03", "ε", "Ε"),
    ("AD04", "ρ", "Ρ"),
    ("AD05", "τ", "Τ"),
    ("AD06", "υ", "Υ"),
    ("AD07", "θ", "Θ"),
    ("AD08", "ι", "Ι"),
    ("AD09", "ο", "Ο"),
    ("AD10", "π", "Π"),
    ("AC01", "α", "Α"),
    ("AC02", "σ", "Σ"),
    ("AC03", "δ", "Δ"),
    ("AC04", "φ", "Φ"),
    ("AC05", "γ", "Γ"),
    ("AC06", "η", "Η"),
    ("AC07", "ξ", "Ξ"),
    ("AC08", "κ", "Κ"),
    ("AC09", "λ", "Λ"),
    ("AC10", "´", "¨"),
    ("AB01", "ζ", "Ζ"),
    ("AB02", "χ", "Χ"),
    ("AB03", "ψ", "Ψ"),
    ("AB04", "ω", "Ω"),
    ("AB05", "β", "Β"),
    ("AB06", "ν", "Ν"),
    ("AB07", "μ", "Μ"),
];

const IL_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", ";", "~"),
    ("AE09", "9", ")"),
    ("AE10", "0", "("),
    ("AD01", "/", "Q"),
    ("AD02", "'", "W"),
    ("AD03", "ק", "E"),
    ("AD04", "ר", "R"),
    ("AD05", "א", "T"),
    ("AD06", "ט", "Y"),
    ("AD07", "ו", "U"),
    ("AD08", "ן", "I"),
    ("AD09", "ם", "O"),
    ("AD10", "פ", "P"),
    ("AD11", "]", "}"),
    ("AD12", "[", "{"),
    ("AC01", "ש", "A"),
    ("AC02", "ד", "S"),
    ("AC03", "ג", "D"),
    ("AC04", "כ", "F"),
    ("AC05", "ע", "G"),
    ("AC06", "י", "H"),
    ("AC07", "ח", "J"),
    ("AC08", "ל", "K"),
    ("AC09", "ך", "L"),
    ("AC10", "ף", ":"),
    ("AC11", ",", "\""),
    ("AB01", "ז", "Z"),
    ("AB02", "ס", "X"),
    ("AB03", "ב", "C"),
    ("AB04", "ה", "V"),
    ("AB05", "נ", "B"),
    ("AB06", "מ", "N"),
    ("AB07", "צ", "M"),
    ("AB08", "ת", ">"),
    ("AB09", "ץ", "<"),
    ("AB10", ".", "?"),
];

const ARA_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "ذ", "ّ"),
    ("AE09", "9", ")"),
    ("AE10", "0", "("),
    ("AD01", "ض", "َ"),
    ("AD02", "ص", "ً"),
    ("AD03", "ث", "ُ"),
    ("AD04", "ق", "ٌ"),
    ("AD05", "ف", "ﻹ"),
    ("AD06", "غ", "إ"),
    ("AD07", "ع", "`"),
    ("AD08", "ه", "÷"),
    ("AD09", "خ", "×"),
    ("AD10", "ح", "؛"),
    ("AD11", "ج", "<"),
    ("AD12", "د", ">"),
    ("AC01", "ش", "ِ"),
    ("AC02", "س", "ٍ"),
    ("AC03", "ي", "]"),
    ("AC04", "ب", "["),
    ("AC05", "ل", "ﻷ"),
    ("AC06", "ا", "أ"),
    ("AC07", "ت", "ـ"),
    ("AC08", "ن", "،"),
    ("AC09", "م", "/"),
    ("AC10", "ك", ":"),
    ("AC11", "ط", "\""),
    ("AB01", "ئ", "~"),
    ("AB02", "ء", "ْ"),
    ("AB03", "ؤ", "}"),
    ("AB04", "ر", "{"),
    ("AB05", "ﻻ", "ﻵ"),
    ("AB06", "ى", "آ"),
    ("AB07", "ة", "'"),
    ("AB08", "و", ","),
    ("AB09", "ز", "."),
    ("AB10", "ظ", "؟"),
];

const JP_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "半/全", "漢字"),
    ("AE02", "2", "\""),
    ("AE06", "6", "&"),
    ("AE07", "7", "'"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "~"),
    ("AE11", "-", "="),
    ("AE12", "^", "~"),
    ("AD11", "@", "`"),
    ("AD12", "[", "{"),
    ("BKSL", "]", "}"),
    ("AC10", ";", "+"),
    ("AC11", ":", "*"),
];

const BG_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "(", ")"),
    ("AE02", "2", "?"),
    ("AE03", "3", "+"),
    ("AE04", "4", "\""),
    ("AE06", "6", "="),
    ("AE07", "7", ":"),
    ("AE08", "8", "/"),
    ("AE09", "9", "–"),
    ("AE10", "0", "№"),
    ("AE11", "-", "$"),
    ("AE12", ".", "€"),
    ("AD01", ",", ";"),
    ("AD02", "у", "У"),
    ("AD03", "е", "Е"),
    ("AD04", "и", "И"),
    ("AD05", "ш", "Ш"),
    ("AD06", "щ", "Щ"),
    ("AD07", "к", "К"),
    ("AD08", "с", "С"),
    ("AD09", "д", "Д"),
    ("AD10", "з", "З"),
    ("AD11", "ц", "Ц"),
    ("AD12", ";", "§"),
    ("BKSL", "„", "“"),
    ("AC01", "ь", "ѝ"),
    ("AC02", "я", "Я"),
    ("AC03", "а", "А"),
    ("AC04", "о", "О"),
    ("AC05", "ж", "Ж"),
    ("AC06", "г", "Г"),
    ("AC07", "т", "Т"),
    ("AC08", "н", "Н"),
    ("AC09", "в", "В"),
    ("AC10", "м", "М"),
    ("AC11", "ч", "Ч"),
    ("AB01", "ю", "Ю"),
    ("AB02", "й", "Й"),
    ("AB03", "ъ", "Ъ"),
    ("AB04", "э", "Э"),
    ("AB05", "ф", "Ф"),
    ("AB06", "х", "Х"),
    ("AB07", "п", "П"),
    ("AB08", "р", "Р"),
    ("AB09", "л", "Л"),
    ("AB10", "б", "Б"),
];

const HR_OVERRIDES: &[(&str, &str, &str)] = &[
    ("AE02", "2", "\""),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "'", "?"),
    ("AE12", "+", "*"),
    ("AD06", "z", "Z"),
    ("AD11", "š", "Š"),
    ("AD12", "đ", "Đ"),
    ("BKSL", "ž", "Ž"),
    ("AC10", "č", "Č"),
    ("AC11", "ć", "Ć"),
    ("AB01", "y", "Y"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

const LT_OVERRIDES: &[(&str, &str, &str)] = &[
    ("AE01", "ą", "Ą"),
    ("AE02", "č", "Č"),
    ("AE03", "ę", "Ę"),
    ("AE04", "ė", "Ė"),
    ("AE05", "į", "Į"),
    ("AE06", "š", "Š"),
    ("AE07", "ų", "Ų"),
    ("AE08", "ū", "Ū"),
    ("AE09", "„", "("),
    ("AE10", "“", ")"),
    ("AE12", "ž", "Ž"),
];

const EE_OVERRIDES: &[(&str, &str, &str)] = &[
    ("TLDE", "ˇ", "~"),
    ("AE02", "2", "\""),
    ("AE04", "4", "¤"),
    ("AE06", "6", "&"),
    ("AE07", "7", "/"),
    ("AE08", "8", "("),
    ("AE09", "9", ")"),
    ("AE10", "0", "="),
    ("AE11", "+", "?"),
    ("AE12", "´", "`"),
    ("AD11", "ü", "Ü"),
    ("AD12", "õ", "Õ"),
    ("BKSL", "'", "*"),
    ("AC10", "ö", "Ö"),
    ("AC11", "ä", "Ä"),
    ("AB08", ",", ";"),
    ("AB09", ".", ":"),
    ("AB10", "-", "_"),
];

fn overrides_for(layout: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    match base_layout_code(layout).as_str() {
        "gb" => GB_OVERRIDES,
        "ua" => UA_OVERRIDES,
        "de" | "at" => DE_OVERRIDES,
        "ch" => CH_OVERRIDES,
        "fr" => FR_OVERRIDES,
        "be" => BE_OVERRIDES,
        "es" => ES_OVERRIDES,
        "latam" => LATAM_OVERRIDES,
        "it" => IT_OVERRIDES,
        "pt" => PT_OVERRIDES,
        "br" => BR_OVERRIDES,
        "se" | "fi" => SE_FI_OVERRIDES,
        "no" => NO_OVERRIDES,
        "dk" => DK_OVERRIDES,
        "cz" => CZ_OVERRIDES,
        "sk" => SK_OVERRIDES,
        "hu" => HU_OVERRIDES,
        "tr" => TR_OVERRIDES,
        "gr" | "el" => GR_OVERRIDES,
        "il" | "he" => IL_OVERRIDES,
        "ara" | "ar" | "eg" | "iq" | "ma" | "sy" => ARA_OVERRIDES,
        "jp" | "ja" => JP_OVERRIDES,
        "bg" => BG_OVERRIDES,
        "hr" | "si" => HR_OVERRIDES,
        "lt" => LT_OVERRIDES,
        "ee" => EE_OVERRIDES,
        // `us`, `pl`, `ro`, `lv`, `kr`, `nl`, `ie`, `ca`, `au`, etc. share QWERTY base
        // and differentiate via `altgr_legend`.
        _ => &[],
    }
}

/// Curated AltGr / IME secondary cap legends printed on physical keyboards for global layouts.
pub fn altgr_legend(layout: &str, key_name: &str) -> &'static str {
    match base_layout_code(layout).as_str() {
        "pl" => match key_name {
            "AC01" => "ą",
            "AB03" => "ć",
            "AD03" => "ę",
            "AC09" => "ł",
            "AB06" => "ń",
            "AD09" => "ó",
            "AC02" => "ś",
            "AB02" => "ź",
            "AB01" => "ż",
            _ => "",
        },
        "ua" => match key_name {
            "AD07" => "ґ",
            "BKSL" => "\\",
            "AE01" => "¹",
            "AE02" => "²",
            "AE03" => "§",
            "AE04" => "$",
            "AE05" => "°",
            "AE11" => "—",
            "AE12" => "≠",
            _ => "",
        },
        "de" | "at" => match key_name {
            "AD01" => "@",
            "AD03" => "€",
            "AE02" => "²",
            "AE03" => "³",
            "AE07" => "{",
            "AE08" => "[",
            "AE09" => "]",
            "AE10" => "}",
            "AE11" => "\\",
            "AD12" => "~",
            "AB07" => "µ",
            _ => "",
        },
        "fr" => match key_name {
            "AD03" => "€",
            "AE02" => "~",
            "AE03" => "#",
            "AE04" => "{",
            "AE05" => "[",
            "AE06" => "|",
            "AE07" => "`",
            "AE08" => "\\",
            "AE09" => "^",
            "AE10" => "@",
            "AE11" => "]",
            "AE12" => "}",
            "AD12" => "¤",
            _ => "",
        },
        "es" => match key_name {
            "AE01" => "|",
            "AE02" => "@",
            "AE03" => "#",
            "AE04" => "~",
            "AE05" => "€",
            "AE06" => "¬",
            "AD03" => "€",
            "AD11" => "[",
            "AD12" => "]",
            "AC11" => "{",
            "BKSL" => "}",
            "TLDE" => "\\",
            _ => "",
        },
        "it" => match key_name {
            "AD03" => "€",
            "AD11" => "[",
            "AD12" => "]",
            "AC10" => "@",
            "AC11" => "#",
            _ => "",
        },
        "pt" | "br" => match key_name {
            "AE02" => "@",
            "AE03" => "£",
            "AE04" => "§",
            "AE07" => "{",
            "AE08" => "[",
            "AE09" => "]",
            "AE10" => "}",
            "AD03" => "€",
            _ => "",
        },
        "se" | "no" | "dk" | "fi" => match key_name {
            "AE02" => "@",
            "AE03" => "£",
            "AE04" => "$",
            "AE05" => "€",
            "AE07" => "{",
            "AE08" => "[",
            "AE09" => "]",
            "AE10" => "}",
            "AE11" => "\\",
            "AD03" => "€",
            "AD12" => "~",
            _ => "",
        },
        "ro" => match key_name {
            "AC01" => "ă",
            "AD01" => "â",
            "AD08" => "î",
            "AC02" => "ș",
            "AD05" => "ț",
            "AD03" => "€",
            _ => "",
        },
        "lv" => match key_name {
            "AC01" => "ā",
            "AB03" => "č",
            "AD03" => "ē",
            "AC05" => "ģ",
            "AD08" => "ī",
            "AC08" => "ķ",
            "AC09" => "ļ",
            "AB06" => "ņ",
            "AC02" => "š",
            "AD07" => "ū",
            "AB01" => "ž",
            _ => "",
        },
        "cz" | "sk" => match key_name {
            "AD01" => "\\",
            "AD02" => "|",
            "AD03" => "€",
            "AD11" => "[",
            "AD12" => "]",
            "AB08" => "<",
            "AB09" => ">",
            "AB10" => "*",
            _ => "",
        },
        "hu" => match key_name {
            "AD01" => "\\",
            "AD02" => "|",
            "AD07" => "€",
            "AD11" => "÷",
            "AD12" => "×",
            "AC10" => "$",
            "AC11" => "ß",
            "AB01" => ">",
            _ => "",
        },
        "tr" => match key_name {
            "AD01" => "@",
            "AD03" => "€",
            "AE07" => "{",
            "AE08" => "[",
            "AE09" => "]",
            "AE10" => "}",
            "AE11" => "\\",
            "AE12" => "|",
            _ => "",
        },
        "hr" | "si" => match key_name {
            "AD01" => "\\",
            "AD02" => "|",
            "AD03" => "€",
            "AD04" => "¶",
            "AC04" => "[",
            "AC05" => "]",
            "AB04" => "@",
            "AB05" => "{",
            "AB06" => "}",
            _ => "",
        },
        "ee" => match key_name {
            "AE02" => "@",
            "AE03" => "£",
            "AE04" => "$",
            "AE05" => "€",
            "AE07" => "{",
            "AE08" => "[",
            "AE09" => "]",
            "AE10" => "}",
            "AE11" => "\\",
            "AD03" => "€",
            _ => "",
        },
        "nl" | "gb" | "ie" => match key_name {
            "AD03" => "€",
            "AE04" => "€",
            _ => "",
        },
        "kr" | "ko" => match key_name {
            "AD01" => "ㅂ",
            "AD02" => "ㅈ",
            "AD03" => "ㄷ",
            "AD04" => "ㄱ",
            "AD05" => "ㅅ",
            "AD06" => "ㅛ",
            "AD07" => "ㅕ",
            "AD08" => "ㅑ",
            "AD09" => "ㅐ",
            "AD10" => "ㅔ",
            "AC01" => "ㅁ",
            "AC02" => "ㄴ",
            "AC03" => "ㅇ",
            "AC04" => "ㄹ",
            "AC05" => "ㅎ",
            "AC06" => "ㅗ",
            "AC07" => "ㅓ",
            "AC08" => "ㅏ",
            "AC09" => "ㅣ",
            "AB01" => "ㅋ",
            "AB02" => "ㅌ",
            "AB03" => "ㅊ",
            "AB04" => "ㅍ",
            "AB05" => "ㅠ",
            "AB06" => "ㅜ",
            "AB07" => "ㅡ",
            _ => "",
        },
        "jp" | "ja" => match key_name {
            "AE01" => "ぬ",
            "AE02" => "ふ",
            "AE03" => "あ",
            "AE04" => "う",
            "AE05" => "え",
            "AE06" => "お",
            "AE07" => "や",
            "AE08" => "ゆ",
            "AE09" => "よ",
            "AE10" => "わ",
            "AE11" => "ほ",
            "AE12" => "へ",
            "AD01" => "た",
            "AD02" => "て",
            "AD03" => "い",
            "AD04" => "す",
            "AD05" => "か",
            "AD06" => "ん",
            "AD07" => "な",
            "AD08" => "に",
            "AD09" => "ら",
            "AD10" => "せ",
            "AC01" => "ち",
            "AC02" => "と",
            "AC03" => "し",
            "AC04" => "は",
            "AC05" => "き",
            "AC06" => "く",
            "AC07" => "ま",
            "AC08" => "の",
            "AC09" => "り",
            "AC10" => "れ",
            "AC11" => "け",
            "AB01" => "つ",
            "AB02" => "さ",
            "AB03" => "そ",
            "AB04" => "ひ",
            "AB05" => "こ",
            "AB06" => "み",
            "AB07" => "も",
            "AB08" => "ね",
            "AB09" => "る",
            "AB10" => "め",
            _ => "",
        },
        _ => "",
    }
}

/// Built-in global keycap legend lookup for any of the 47 ANSI main-block keys (`TLDE`..`AB10`).
/// Falls back cleanly to US QWERTY for unknown layouts and never emits Russian (`ru`).
pub fn fallback_key_legend(layout: &str, key_name: &str) -> Option<KeyLegend> {
    let effective = if is_blocked_layout(layout) {
        "us"
    } else {
        layout
    };
    let ov = overrides_for(effective);
    let pair = ov
        .iter()
        .find(|&&(k, _, _)| k == key_name)
        .map(|&(_, b, s)| (b, s))
        .or_else(|| {
            US_BASE
                .iter()
                .find(|&&(k, _, _)| k == key_name)
                .map(|&(_, b, s)| (b, s))
        })?;
    let (main, shifted) = normalize_pair(pair.0, pair.1);
    let altgr = altgr_legend(effective, key_name).to_string();
    Some(KeyLegend::new(main, shifted, altgr))
}
