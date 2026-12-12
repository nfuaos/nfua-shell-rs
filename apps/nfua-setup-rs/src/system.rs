//! Curated languages, time zones and keyboard layouts for the wizard, plus small helpers that
//! suggest a region, a user name and a computer name.
//!
//! English and Ukrainian first, then major international choices.

use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct LocaleChoice {
    /// `uk_UA.UTF-8`
    pub code: &'static str,
    /// Name in its own language.
    pub native: &'static str,
    /// Name in English.
    pub english: &'static str,
    /// Suggested keyboard layout (xkb).
    pub keyboard: &'static str,
    /// Suggested time zone.
    pub timezone: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct KeyboardChoice {
    /// xkb layout (`ua`), optionally with a variant (`ua(winkeys)`).
    pub code: &'static str,
    pub name: &'static str,
}

const fn l(code: &'static str, native: &'static str, english: &'static str, keyboard: &'static str, timezone: &'static str) -> LocaleChoice {
    LocaleChoice { code, native, english, keyboard, timezone }
}

pub const LOCALES: &[LocaleChoice] = &[
    l("en_US.UTF-8", "English (United States)", "English (United States)", "us", "America/New_York"),
    l("uk_UA.UTF-8", "Українська", "Ukrainian", "ua", "Europe/Kyiv"),
    l("en_GB.UTF-8", "English (United Kingdom)", "English (United Kingdom)", "gb", "Europe/London"),
    l("en_CA.UTF-8", "English (Canada)", "English (Canada)", "us", "America/Toronto"),
    l("en_AU.UTF-8", "English (Australia)", "English (Australia)", "us", "Australia/Sydney"),
    l("en_IE.UTF-8", "English (Ireland)", "English (Ireland)", "ie", "Europe/Dublin"),
    l("de_DE.UTF-8", "Deutsch", "German", "de", "Europe/Berlin"),
    l("de_AT.UTF-8", "Deutsch (Österreich)", "German (Austria)", "at", "Europe/Vienna"),
    l("de_CH.UTF-8", "Deutsch (Schweiz)", "German (Switzerland)", "ch", "Europe/Zurich"),
    l("fr_FR.UTF-8", "Français", "French", "fr", "Europe/Paris"),
    l("fr_CA.UTF-8", "Français (Canada)", "French (Canada)", "ca", "America/Toronto"),
    l("fr_BE.UTF-8", "Français (Belgique)", "French (Belgium)", "be", "Europe/Brussels"),
    l("es_ES.UTF-8", "Español", "Spanish", "es", "Europe/Madrid"),
    l("es_MX.UTF-8", "Español (México)", "Spanish (Mexico)", "latam", "America/Mexico_City"),
    l("it_IT.UTF-8", "Italiano", "Italian", "it", "Europe/Rome"),
    l("pt_PT.UTF-8", "Português", "Portuguese", "pt", "Europe/Lisbon"),
    l("pt_BR.UTF-8", "Português (Brasil)", "Portuguese (Brazil)", "br", "America/Sao_Paulo"),
    l("nl_NL.UTF-8", "Nederlands", "Dutch", "nl", "Europe/Amsterdam"),
    l("pl_PL.UTF-8", "Polski", "Polish", "pl", "Europe/Warsaw"),
    l("cs_CZ.UTF-8", "Čeština", "Czech", "cz", "Europe/Prague"),
    l("sk_SK.UTF-8", "Slovenčina", "Slovak", "sk", "Europe/Bratislava"),
    l("hu_HU.UTF-8", "Magyar", "Hungarian", "hu", "Europe/Budapest"),
    l("ro_RO.UTF-8", "Română", "Romanian", "ro", "Europe/Bucharest"),
    l("bg_BG.UTF-8", "Български", "Bulgarian", "bg", "Europe/Sofia"),
    l("el_GR.UTF-8", "Ελληνικά", "Greek", "gr", "Europe/Athens"),
    l("hr_HR.UTF-8", "Hrvatski", "Croatian", "hr", "Europe/Zagreb"),
    l("sl_SI.UTF-8", "Slovenščina", "Slovenian", "si", "Europe/Ljubljana"),
    l("sr_RS@latin", "Srpski (latinica)", "Serbian (Latin)", "rs(latin)", "Europe/Belgrade"),
    l("lt_LT.UTF-8", "Lietuvių", "Lithuanian", "lt", "Europe/Vilnius"),
    l("lv_LV.UTF-8", "Latviešu", "Latvian", "lv", "Europe/Riga"),
    l("et_EE.UTF-8", "Eesti", "Estonian", "ee", "Europe/Tallinn"),
    l("fi_FI.UTF-8", "Suomi", "Finnish", "fi", "Europe/Helsinki"),
    l("sv_SE.UTF-8", "Svenska", "Swedish", "se", "Europe/Stockholm"),
    l("da_DK.UTF-8", "Dansk", "Danish", "dk", "Europe/Copenhagen"),
    l("nb_NO.UTF-8", "Norsk bokmål", "Norwegian", "no", "Europe/Oslo"),
    l("ka_GE.UTF-8", "ქართული", "Georgian", "ge", "Asia/Tbilisi"),
    l("hy_AM.UTF-8", "Հայերեն", "Armenian", "am", "Asia/Yerevan"),
    l("az_AZ.UTF-8", "Azərbaycan", "Azerbaijani", "az", "Asia/Baku"),
    l("kk_KZ.UTF-8", "Қазақша", "Kazakh", "kz", "Asia/Almaty"),
    l("uz_UZ.UTF-8", "Oʻzbekcha", "Uzbek", "uz(latin)", "Asia/Tashkent"),
    l("ca_ES.UTF-8", "Català", "Catalan", "es(cat)", "Europe/Madrid"),
    l("eu_ES.UTF-8", "Euskara", "Basque", "es", "Europe/Madrid"),
    l("tr_TR.UTF-8", "Türkçe", "Turkish", "tr", "Europe/Istanbul"),
    l("he_IL.UTF-8", "עברית", "Hebrew", "il", "Asia/Jerusalem"),
    l("ar_SA.UTF-8", "العربية", "Arabic", "ara", "Asia/Riyadh"),
    l("ar_EG.UTF-8", "العربية", "Arabic", "ara", "Africa/Cairo"),
    l("fa_IR.UTF-8", "فارسی", "Persian", "ir", "Asia/Tehran"),
    l("ur_PK.UTF-8", "اردو", "Urdu", "pk", "Asia/Karachi"),
    l("hi_IN.UTF-8", "हिन्दी", "Hindi", "in", "Asia/Kolkata"),
    l("bn_BD.UTF-8", "বাংলা", "Bengali", "bd", "Asia/Dhaka"),
    l("ta_IN.UTF-8", "தமிழ்", "Tamil", "in(tam)", "Asia/Kolkata"),
    l("th_TH.UTF-8", "ไทย", "Thai", "th", "Asia/Bangkok"),
    l("ja_JP.UTF-8", "日本語", "Japanese", "jp", "Asia/Tokyo"),
    l("ko_KR.UTF-8", "한국어", "Korean", "kr", "Asia/Seoul"),
    l("zh_CN.UTF-8", "中文（简体）", "Chinese (Simplified)", "cn", "Asia/Shanghai"),
    l("zh_TW.UTF-8", "中文（繁體）", "Chinese (Traditional)", "tw", "Asia/Taipei"),
    l("vi_VN.UTF-8", "Tiếng Việt", "Vietnamese", "vn", "Asia/Ho_Chi_Minh"),
    l("id_ID.UTF-8", "Bahasa Indonesia", "Indonesian", "id", "Asia/Jakarta"),
    l("ms_MY.UTF-8", "Bahasa Melayu", "Malay", "us", "Asia/Kuala_Lumpur"),
    l("tl_PH.UTF-8", "Tagalog", "Tagalog", "ph", "Asia/Manila"),
    l("is_IS.UTF-8", "Íslenska", "Icelandic", "is", "Atlantic/Reykjavik"),
    l("ga_IE.UTF-8", "Gaeilge", "Irish", "ie", "Europe/Dublin"),
    l("cy_GB.UTF-8", "Cymraeg", "Welsh", "gb", "Europe/London"),
    l("gd_GB.UTF-8", "Gàidhlig", "Scottish Gaelic", "gb(gla)", "Europe/London"),
    l("gl_ES.UTF-8", "Galego", "Galician", "es", "Europe/Madrid"),
    l("sq_AL.UTF-8", "Shqip", "Albanian", "al", "Europe/Tirane"),
    l("bs_BA.UTF-8", "Bosanski", "Bosnian", "ba", "Europe/Sarajevo"),
    l("mk_MK.UTF-8", "Македонски", "Macedonian", "mk", "Europe/Skopje"),
    l("mt_MT.UTF-8", "Malti", "Maltese", "mt", "Europe/Malta"),
    l("lb_LU.UTF-8", "Lëtzebuergesch", "Luxembourgish", "fr", "Europe/Luxembourg"),
    l("fo_FO.UTF-8", "Føroyskt", "Faroese", "fo", "Atlantic/Faroe"),
    l("fy_NL.UTF-8", "Frysk", "Western Frisian", "nl", "Europe/Amsterdam"),
    l("br_FR.UTF-8", "Brezhoneg", "Breton", "fr(bre)", "Europe/Paris"),
    l("oc_FR.UTF-8", "Occitan", "Occitan", "fr(oci)", "Europe/Paris"),
    l("af_ZA.UTF-8", "Afrikaans", "Afrikaans", "za", "Africa/Johannesburg"),
    l("sw_KE.UTF-8", "Kiswahili", "Swahili", "ke", "Africa/Nairobi"),
    l("am_ET.UTF-8", "አማርኛ", "Amharic", "et", "Africa/Addis_Ababa"),
    l("zu_ZA.UTF-8", "isiZulu", "Zulu", "za", "Africa/Johannesburg"),
    l("xh_ZA.UTF-8", "isiXhosa", "Xhosa", "za", "Africa/Johannesburg"),
    l("yo_NG.UTF-8", "Yorùbá", "Yoruba", "ng(yoruba)", "Africa/Lagos"),
    l("ig_NG.UTF-8", "Igbo", "Igbo", "ng(igbo)", "Africa/Lagos"),
    l("ha_NG.UTF-8", "Hausa", "Hausa", "ng(hausa)", "Africa/Lagos"),
    l("so_SO.UTF-8", "Soomaali", "Somali", "us", "Africa/Mogadishu"),
    l("rw_RW.UTF-8", "Ikinyarwanda", "Kinyarwanda", "us", "Africa/Kigali"),
    l("mg_MG.UTF-8", "Malagasy", "Malagasy", "fr", "Indian/Antananarivo"),
    l("ne_NP.UTF-8", "नेपाली", "Nepali", "np", "Asia/Kathmandu"),
    l("si_LK.UTF-8", "සිංහල", "Sinhala", "lk", "Asia/Colombo"),
    l("my_MM.UTF-8", "မြန်မာ", "Burmese", "mm", "Asia/Yangon"),
    l("km_KH.UTF-8", "ខ្មែរ", "Khmer", "kh", "Asia/Phnom_Penh"),
    l("lo_LA.UTF-8", "ລາວ", "Lao", "la", "Asia/Vientiane"),
    l("mn_MN.UTF-8", "Монгол", "Mongolian", "mn", "Asia/Ulaanbaatar"),
    l("ps_AF.UTF-8", "پښتو", "Pashto", "af(ps)", "Asia/Kabul"),
    l("ku_TR.UTF-8", "Kurdî", "Kurdish", "tr(ku)", "Europe/Istanbul"),
    l("ckb_IQ.UTF-8", "کوردیی ناوەندی", "Central Kurdish", "iq(ku_ara)", "Asia/Baghdad"),
    l("sd_PK.UTF-8", "سنڌي", "Sindhi", "pk(snd)", "Asia/Karachi"),
    l("tk_TM.UTF-8", "Türkmençe", "Turkmen", "tm", "Asia/Ashgabat"),
    l("ky_KG.UTF-8", "Кыргызча", "Kyrgyz", "kg", "Asia/Bishkek"),
    l("tg_TJ.UTF-8", "Тоҷикӣ", "Tajik", "tj", "Asia/Dushanbe"),
    l("pa_IN.UTF-8", "ਪੰਜਾਬੀ", "Punjabi", "in(guru)", "Asia/Kolkata"),
    l("gu_IN.UTF-8", "ગુજરાતી", "Gujarati", "in(guj)", "Asia/Kolkata"),
    l("mr_IN.UTF-8", "मराठी", "Marathi", "in(marathi)", "Asia/Kolkata"),
    l("te_IN.UTF-8", "తెలుగు", "Telugu", "in(tel)", "Asia/Kolkata"),
    l("kn_IN.UTF-8", "ಕನ್ನಡ", "Kannada", "in(kan)", "Asia/Kolkata"),
    l("ml_IN.UTF-8", "മലയാളം", "Malayalam", "in(mal)", "Asia/Kolkata"),
    l("or_IN.UTF-8", "ଓଡ଼ିଆ", "Odia", "in(ori)", "Asia/Kolkata"),
    l("su_ID.UTF-8", "Basa Sunda", "Sundanese", "id", "Asia/Jakarta"),
    l("mi_NZ.UTF-8", "Māori", "Māori", "nz(mao)", "Pacific/Auckland"),
    l("eo_US.UTF-8", "Esperanto", "Esperanto", "epo", "UTC"),
    l("bo_CN.UTF-8", "བོད་སྐད་", "Tibetan", "cn(tib)", "Asia/Shanghai"),
    l("as_IN.UTF-8", "অসমীয়া", "Assamese", "in(asm-kagapa)", "Asia/Kolkata"),
    l("sm_WS.UTF-8", "Gagana Sāmoa", "Samoan", "us", "Pacific/Apia"),
    l("st_ZA.UTF-8", "Sesotho", "Southern Sotho", "za", "Africa/Johannesburg"),
    l("ti_ET.UTF-8", "ትግርኛ", "Tigrinya", "et", "Africa/Addis_Ababa"),
    l("om_ET.UTF-8", "Oromoo", "Oromo", "us", "Africa/Addis_Ababa"),
    l("quz_PE.UTF-8", "Runasimi", "Quechua", "latam", "America/Lima"),
    l("en_ZW.UTF-8", "English (Zimbabwe)", "English (Zimbabwe)", "za", "Africa/Harare"),
];

const fn k(code: &'static str, name: &'static str) -> KeyboardChoice {
    KeyboardChoice { code, name }
}

pub const KEYBOARDS: &[KeyboardChoice] = &[
    k("us", "English (US)"),
    k("ua", "Ukrainian"),
    k("ua(winkeys)", "Ukrainian (alternative)"),
    k("ua(phonetic)", "Ukrainian (phonetic)"),
    k("us(intl)", "English (US, international)"),
    k("us(dvorak)", "English (Dvorak)"),
    k("us(colemak)", "English (Colemak)"),
    k("gb", "English (UK)"),
    k("ie", "Irish"),
    k("de", "German"),
    k("at", "German (Austria)"),
    k("ch", "German (Switzerland)"),
    k("ch(fr)", "French (Switzerland)"),
    k("fr", "French"),
    k("ca", "French (Canada)"),
    k("be", "Belgian"),
    k("es", "Spanish"),
    k("latam", "Spanish (Latin American)"),
    k("it", "Italian"),
    k("pt", "Portuguese"),
    k("br", "Portuguese (Brazil)"),
    k("nl", "Dutch"),
    k("pl", "Polish"),
    k("cz", "Czech"),
    k("sk", "Slovak"),
    k("hu", "Hungarian"),
    k("ro", "Romanian"),
    k("bg", "Bulgarian"),
    k("gr", "Greek"),
    k("hr", "Croatian"),
    k("si", "Slovenian"),
    k("rs", "Serbian"),
    k("rs(latin)", "Serbian (Latin)"),
    k("lt", "Lithuanian"),
    k("lv", "Latvian"),
    k("ee", "Estonian"),
    k("fi", "Finnish"),
    k("se", "Swedish"),
    k("dk", "Danish"),
    k("no", "Norwegian"),
    k("is", "Icelandic"),
    k("ge", "Georgian"),
    k("am", "Armenian"),
    k("az", "Azerbaijani"),
    k("kz", "Kazakh"),
    k("uz(latin)", "Uzbek (Latin)"),
    k("es(cat)", "Catalan"),
    k("tr", "Turkish"),
    k("il", "Hebrew"),
    k("ara", "Arabic"),
    k("ir", "Persian"),
    k("pk", "Urdu"),
    k("in", "Indian"),
    k("in(tam)", "Tamil"),
    k("bd", "Bengali"),
    k("th", "Thai"),
    k("jp", "Japanese"),
    k("kr", "Korean"),
    k("cn", "Chinese"),
    k("tw", "Taiwanese"),
    k("vn", "Vietnamese"),
    k("id", "Indonesian"),
    k("ph", "Filipino"),
    k("al", "Albanian"),
    k("ba", "Bosnian"),
    k("mk", "Macedonian"),
    k("mt", "Maltese"),
    k("fo", "Faroese"),
    k("gb(gla)", "Scottish Gaelic"),
    k("fr(bre)", "Breton"),
    k("fr(oci)", "Occitan"),
    k("za", "English (South Africa)"),
    k("ke", "Swahili (Kenya)"),
    k("et", "Amharic"),
    k("ng(yoruba)", "Yoruba"),
    k("ng(igbo)", "Igbo"),
    k("ng(hausa)", "Hausa"),
    k("np", "Nepali"),
    k("lk", "Sinhala"),
    k("mm", "Burmese"),
    k("kh", "Khmer"),
    k("la", "Lao"),
    k("mn", "Mongolian"),
    k("af(ps)", "Pashto"),
    k("tr(ku)", "Kurdish (Turkey)"),
    k("iq(ku_ara)", "Kurdish (Iraq, Arabic)"),
    k("pk(snd)", "Sindhi"),
    k("tm", "Turkmen"),
    k("kg", "Kyrgyz"),
    k("tj", "Tajik"),
    k("in(guru)", "Punjabi (Gurmukhi)"),
    k("in(guj)", "Gujarati"),
    k("in(marathi)", "Marathi"),
    k("in(tel)", "Telugu"),
    k("in(kan)", "Kannada"),
    k("in(mal)", "Malayalam"),
    k("in(ori)", "Odia"),
    k("in(asm-kagapa)", "Assamese"),
    k("nz(mao)", "Māori"),
    k("epo", "Esperanto"),
    k("cn(tib)", "Tibetan"),
    k("us(haw)", "Hawaiian"),
];

/// Curated time zones (the validator also accepts any zone present in the target's zoneinfo).
pub const TIMEZONES: &[&str] = &[
    "UTC",
    "Etc/UTC",
    "Europe/Kyiv",
    "Europe/London",
    "Europe/Dublin",
    "Europe/Lisbon",
    "Europe/Madrid",
    "Europe/Paris",
    "Europe/Brussels",
    "Europe/Amsterdam",
    "Europe/Berlin",
    "Europe/Zurich",
    "Europe/Vienna",
    "Europe/Rome",
    "Europe/Prague",
    "Europe/Bratislava",
    "Europe/Warsaw",
    "Europe/Budapest",
    "Europe/Ljubljana",
    "Europe/Zagreb",
    "Europe/Belgrade",
    "Europe/Bucharest",
    "Europe/Chisinau",
    "Europe/Sofia",
    "Europe/Athens",
    "Europe/Istanbul",
    "Europe/Vilnius",
    "Europe/Riga",
    "Europe/Tallinn",
    "Europe/Helsinki",
    "Europe/Stockholm",
    "Europe/Oslo",
    "Europe/Copenhagen",
    "Europe/Tirane",
    "Europe/Sarajevo",
    "Europe/Skopje",
    "Europe/Malta",
    "Europe/Luxembourg",
    "Atlantic/Reykjavik",
    "Atlantic/Faroe",
    "Asia/Tbilisi",
    "Asia/Yerevan",
    "Asia/Baku",
    "Asia/Almaty",
    "Asia/Tashkent",
    "Asia/Ashgabat",
    "Asia/Bishkek",
    "Asia/Dushanbe",
    "Asia/Kabul",
    "Asia/Baghdad",
    "Asia/Jerusalem",
    "Asia/Riyadh",
    "Asia/Dubai",
    "Asia/Tehran",
    "Asia/Karachi",
    "Asia/Kolkata",
    "Asia/Kathmandu",
    "Asia/Colombo",
    "Asia/Dhaka",
    "Asia/Yangon",
    "Asia/Bangkok",
    "Asia/Phnom_Penh",
    "Asia/Vientiane",
    "Asia/Ho_Chi_Minh",
    "Asia/Kuala_Lumpur",
    "Asia/Jakarta",
    "Asia/Singapore",
    "Asia/Manila",
    "Asia/Shanghai",
    "Asia/Taipei",
    "Asia/Ulaanbaatar",
    "Asia/Seoul",
    "Asia/Tokyo",
    "Australia/Perth",
    "Australia/Adelaide",
    "Australia/Brisbane",
    "Australia/Sydney",
    "Pacific/Auckland",
    "Pacific/Apia",
    "Africa/Cairo",
    "Africa/Lagos",
    "Africa/Nairobi",
    "Africa/Addis_Ababa",
    "Africa/Kigali",
    "Africa/Mogadishu",
    "Africa/Harare",
    "Africa/Blantyre",
    "Africa/Johannesburg",
    "Indian/Antananarivo",
    "America/St_Johns",
    "America/Halifax",
    "America/Toronto",
    "America/New_York",
    "America/Chicago",
    "America/Denver",
    "America/Phoenix",
    "America/Los_Angeles",
    "America/Anchorage",
    "Pacific/Honolulu",
    "America/Mexico_City",
    "America/Bogota",
    "America/Lima",
    "America/Santiago",
    "America/Sao_Paulo",
    "America/Argentina/Buenos_Aires",
];

/// Language codes that are never offered.
const EXCLUDED_LANGS: &[&str] = &["ru"];
/// Keyboard layouts that are never offered.
const EXCLUDED_LAYOUTS: &[&str] = &["ru"];

/// Offline default (the shipped installer's): US English, New York, US keyboard.
pub fn default_region() -> crate::plan::RegionConfig {
    crate::plan::RegionConfig {
        locale: "en_US.UTF-8".into(),
        timezone: "America/New_York".into(),
        kb_layout: "us".into(),
        kb_extra: None,
        kb_switch: crate::plan::default_kb_switch(),
    }
}

/// Return `true` if `posix` is one of the 7 `i18n::LOCALES` raw POSIX tags missing from Ubuntu's
/// glibc `/usr/share/i18n/locales/`.
pub fn is_missing_glibc_posix_locale(posix: &str) -> bool {
    matches!(
        posix,
        "co_FR.UTF-8"
            | "jv_ID.UTF-8"
            | "ceb_PH.UTF-8"
            | "haw_US.UTF-8"
            | "sn_ZW.UTF-8"
            | "ny_MW.UTF-8"
            | "qu_PE.UTF-8"
    )
}

/// Map the 7 glibc-missing `i18n::LOCALES` `posix_locale` strings to valid Ubuntu glibc UTF-8
/// locales; all other valid locales pass through unchanged.
pub fn glibc_posix_locale(posix: &str) -> &str {
    match posix {
        "co_FR.UTF-8" => "fr_FR.UTF-8",
        "jv_ID.UTF-8" => "id_ID.UTF-8",
        "ceb_PH.UTF-8" => "tl_PH.UTF-8",
        "haw_US.UTF-8" => "en_US.UTF-8",
        "sn_ZW.UTF-8" => "en_ZW.UTF-8",
        "ny_MW.UTF-8" => "en_GB.UTF-8",
        "qu_PE.UTF-8" => "quz_PE.UTF-8",
        other => other,
    }
}

/// Canonical region defaults `(glibc_posix_locale, keyboard, timezone)` for the 7 languages whose
/// `i18n::LOCALES` `posix_locale` has no glibc definition.
fn missing_glibc_region(bcp47_code: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match bcp47_code {
        "co" => Some(("fr_FR.UTF-8", "fr", "Europe/Paris")),
        "jv" => Some(("id_ID.UTF-8", "id", "Asia/Jakarta")),
        "ceb" => Some(("tl_PH.UTF-8", "ph", "Asia/Manila")),
        "haw" => Some(("en_US.UTF-8", "us(haw)", "Pacific/Honolulu")),
        "sn" => Some(("en_ZW.UTF-8", "za", "Africa/Harare")),
        "ny" => Some(("en_GB.UTF-8", "gb", "Africa/Blantyre")),
        "qu" => Some(("quz_PE.UTF-8", "latam", "America/Lima")),
        _ => None,
    }
}

fn is_non_latin_keyboard(kb: &str) -> bool {
    matches!(
        kb,
        "ua" | "bg"
            | "mk"
            | "gr"
            | "ge"
            | "am"
            | "kz"
            | "kg"
            | "tj"
            | "mn"
            | "et"
            | "il"
            | "ara"
            | "ir"
            | "af(ps)"
            | "iq(ku_ara)"
            | "pk"
            | "pk(snd)"
            | "in"
            | "in(tam)"
            | "in(guru)"
            | "in(guj)"
            | "in(marathi)"
            | "in(tel)"
            | "in(kan)"
            | "in(mal)"
            | "in(ori)"
            | "in(asm-kagapa)"
            | "np"
            | "lk"
            | "bd"
            | "mm"
            | "kh"
            | "la"
            | "th"
            | "jp"
            | "kr"
            | "cn"
            | "cn(tib)"
            | "tw"
    )
}

fn region_from_choice(posix: &str, keyboard: &str, timezone: &str) -> crate::plan::RegionConfig {
    let latin = !is_non_latin_keyboard(keyboard);
    let (kb_layout, kb_extra) = if keyboard == "us" || latin {
        (keyboard.to_string(), None)
    } else {
        ("us".to_string(), Some(keyboard.to_string()))
    };
    crate::plan::RegionConfig {
        locale: posix.into(),
        timezone: timezone.into(),
        kb_layout,
        kb_extra,
        kb_switch: crate::plan::default_kb_switch(),
    }
}

/// The region a language suggests; a non-Latin layout gets `us` first and itself as the extra
/// layout (so passwords and shortcuts keep working), e.g. Ukrainian -> `us` + `ua`.
/// Accepts either a POSIX locale (`uk_UA.UTF-8`) or any BCP-47 tag supported by `nfua_common_rs::i18n` (`uk`, `ja`, `sr-Latn`).
pub fn region_for_locale(code: &str) -> Option<crate::plan::RegionConfig> {
    if nfua_common_rs::i18n::is_blocked_locale_tag(code) {
        return None;
    }
    if let Some(c) = LOCALES.iter().find(|c| c.code == code) {
        return Some(region_from_choice(c.code, c.keyboard, c.timezone));
    }
    let meta = nfua_common_rs::i18n::try_resolve_locale(code)?;
    if let Some((posix, kb, tz)) = missing_glibc_region(meta.code) {
        return Some(region_from_choice(posix, kb, tz));
    }
    let mapped_posix = glibc_posix_locale(meta.posix_locale);
    if let Some(c) = LOCALES.iter().find(|c| c.code == mapped_posix) {
        return Some(region_from_choice(c.code, c.keyboard, c.timezone));
    }
    Some(crate::plan::RegionConfig {
        locale: mapped_posix.into(),
        timezone: "UTC".into(),
        kb_layout: "us".into(),
        kb_extra: None,
        kb_switch: crate::plan::default_kb_switch(),
    })
}

pub fn is_known_locale(code: &str) -> bool {
    !is_missing_glibc_posix_locale(code)
        && (LOCALES.iter().any(|c| c.code == code)
            || nfua_common_rs::i18n::LOCALES
                .iter()
                .any(|m| m.posix_locale == code))
}

/// A locale the validator accepts: curated, or `ll_CC.UTF-8` shaped, never an excluded language or
/// a missing-glibc placeholder locale.
pub fn locale_allowed(code: &str) -> bool {
    if nfua_common_rs::i18n::is_blocked_locale_tag(code) || is_missing_glibc_posix_locale(code) {
        return false;
    }
    if is_known_locale(code) {
        return true;
    }
    let Some((ll, rest)) = code.split_once('_') else { return false };
    if EXCLUDED_LANGS.contains(&ll) {
        return false;
    }
    let Some((cc, enc)) = rest.split_once('.') else { return false };
    (2..=3).contains(&ll.len())
        && ll.chars().all(|c| c.is_ascii_lowercase())
        && cc.len() == 2
        && cc.chars().all(|c| c.is_ascii_uppercase())
        && enc == "UTF-8"
}

/// A keyboard layout code the validator accepts (`ua`, `us(intl)`), never an excluded one.
pub fn keyboard_allowed(code: &str) -> bool {
    let (layout, variant) = crate::postinstall::split_layout(code);
    if layout.is_empty() || EXCLUDED_LAYOUTS.contains(&layout) {
        return false;
    }
    KEYBOARDS.iter().any(|k| k.code == code)
        || (layout.len() <= 8
            && layout.chars().all(|c| c.is_ascii_lowercase())
            && variant.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

/// A time zone name that is safe to use as a path below zoneinfo.
pub fn timezone_well_formed(tz: &str) -> bool {
    !tz.is_empty()
        && !tz.starts_with('/')
        && !tz.contains("..")
        && tz.chars().all(|c| c.is_ascii_alphanumeric() || "_+-/".contains(c))
        && tz != "Europe/Moscow"
}

/// True when `path` is a regular file beginning with the 4-byte `TZif` magic header
/// (rejecting metadata files such as `leapseconds`, `tzdata.zi`, `zone.tab`, or `iso3166.tab`).
pub fn is_valid_tzif_file(path: &std::path::Path) -> bool {
    use std::io::Read as _;
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let Ok(md) = f.metadata() else { return false };
    if !md.is_file() {
        return false;
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == *b"TZif"
}

pub fn timezone_allowed(tz: &str) -> bool {
    TIMEZONES.contains(&tz)
        || (timezone_well_formed(tz) && is_valid_tzif_file(&std::path::Path::new("/usr/share/zoneinfo").join(tz)))
}

/// A user name from a full name: first word, ASCII lower case (`"Олена Петренко"` gives nothing
/// usable, so the wizard keeps the field empty; `"Anna Smith"` -> `anna`).
pub fn suggest_username(full_name: &str) -> String {
    let first = full_name.split_whitespace().next().unwrap_or("");
    let mut out: String = first
        .chars()
        .filter_map(|c| {
            let c = c.to_ascii_lowercase();
            (c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-').then_some(c)
        })
        .take(32)
        .collect();
    while out.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        out.remove(0);
    }
    out
}

/// The computer name template of the shipped installer: `${first}-pc`.
pub fn suggest_hostname(username: &str) -> String {
    let base: String = username.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(60).collect();
    if base.is_empty() {
        "nfua-system".into()
    } else {
        format!("{base}-pc")
    }
}

/// Systemd `environment.d` drop-in configuring Fcitx5 IME variables for GTK, Qt, and X11.
pub const IME_DROPIN_FILENAME: &str = "65-nfua-ime.conf";

/// Exact `environment.d` body written when a selected language requires Fcitx5 IME.
pub const IME_ENV_BODY: &str = "GTK_IM_MODULE=fcitx\nQT_IM_MODULE=fcitx\nXMODIFIERS=@im=fcitx\n";

/// Optional on-demand input method and font pack for CJK and complex-script languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanguageExtraPack {
    pub title: &'static str,
    pub description: &'static str,
    pub apt_packages: &'static [&'static str],
    pub needs_fcitx5: bool,
}

const ZH_HANS_PACKAGES: &[&str] = &[
    "fcitx5",
    "fcitx5-chinese-addons",
    "fcitx5-frontend-gtk3",
    "fcitx5-frontend-gtk4",
    "fcitx5-frontend-qt6",
    "fonts-noto-cjk",
];
const ZH_HANT_PACKAGES: &[&str] = &[
    "fcitx5",
    "fcitx5-chinese-addons",
    "fcitx5-frontend-gtk3",
    "fcitx5-frontend-gtk4",
    "fcitx5-frontend-qt6",
    "fonts-noto-cjk",
];
const JA_PACKAGES: &[&str] = &[
    "fcitx5",
    "fcitx5-mozc",
    "fcitx5-frontend-gtk3",
    "fcitx5-frontend-gtk4",
    "fcitx5-frontend-qt6",
    "fonts-noto-cjk",
];
const KO_PACKAGES: &[&str] = &[
    "fcitx5",
    "fcitx5-hangul",
    "fcitx5-frontend-gtk3",
    "fcitx5-frontend-gtk4",
    "fcitx5-frontend-qt6",
    "fonts-noto-cjk",
];
const VI_PACKAGES: &[&str] = &[
    "fcitx5",
    "fcitx5-unikey",
    "fcitx5-frontend-gtk3",
    "fcitx5-frontend-gtk4",
    "fcitx5-frontend-qt6",
];
const COMPLEX_SCRIPT_FONT_PACKAGES: &[&str] = &["fonts-noto-core", "fonts-noto-extra"];

/// Resolve any supported BCP-47 or POSIX locale tag to its optional on-demand IME / font pack.
///
/// Standard Latin and Cyrillic languages return `None` because they work out of the box on the ISO.
pub fn language_extra_pack(code: &str) -> Option<LanguageExtraPack> {
    if nfua_common_rs::i18n::is_blocked_locale_tag(code) {
        return None;
    }
    let meta = nfua_common_rs::i18n::try_resolve_locale(code)?;
    match meta.code {
        "zh-Hans" => Some(LanguageExtraPack {
            title: "Chinese (Simplified) input (Fcitx5) & Noto CJK fonts",
            description: "Installs Fcitx5 Chinese input methods, GTK/Qt bridges, and Noto CJK fonts.",
            apt_packages: ZH_HANS_PACKAGES,
            needs_fcitx5: true,
        }),
        "zh-Hant" => Some(LanguageExtraPack {
            title: "Chinese (Traditional) input (Fcitx5) & Noto CJK fonts",
            description: "Installs Fcitx5 Chinese input methods, GTK/Qt bridges, and Noto CJK fonts.",
            apt_packages: ZH_HANT_PACKAGES,
            needs_fcitx5: true,
        }),
        "ja" => Some(LanguageExtraPack {
            title: "Japanese input (Fcitx5 Mozc) & Noto CJK fonts",
            description: "Installs Fcitx5 Mozc Japanese IME, GTK/Qt bridges, and Noto CJK fonts.",
            apt_packages: JA_PACKAGES,
            needs_fcitx5: true,
        }),
        "ko" => Some(LanguageExtraPack {
            title: "Korean input (Fcitx5 Hangul) & Noto CJK fonts",
            description: "Installs Fcitx5 Hangul Korean IME, GTK/Qt bridges, and Noto CJK fonts.",
            apt_packages: KO_PACKAGES,
            needs_fcitx5: true,
        }),
        "vi" => Some(LanguageExtraPack {
            title: "Vietnamese input (Fcitx5 Unikey)",
            description: "Installs Fcitx5 Unikey input method and GTK/Qt bridges.",
            apt_packages: VI_PACKAGES,
            needs_fcitx5: true,
        }),
        "hi" | "bn" | "ta" | "te" | "kn" | "ml" | "mr" | "gu" | "pa" | "or" | "as" | "ne"
        | "si" | "th" | "km" | "lo" | "my" | "bo" | "am" | "ti" | "ar" | "he" | "fa" | "ur"
        | "ps" | "ckb" | "sd" | "mn" | "ka" | "hy" => Some(LanguageExtraPack {
            title: "Extended Noto script fonts pack",
            description: "Installs Noto Core & Extra font families for complete complex-script glyphs.",
            apt_packages: COMPLEX_SCRIPT_FONT_PACKAGES,
            needs_fcitx5: false,
        }),
        _ => None,
    }
}

/// Generate `/etc/environment.d/65-nfua-ime.conf` content when `pack.needs_fcitx5` is true.
pub fn ime_environment_conf(pack: &LanguageExtraPack) -> Option<&'static str> {
    pack.needs_fcitx5.then_some(IME_ENV_BODY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_clean_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for c in LOCALES {
            assert!(seen.insert(c.code), "duplicate {}", c.code);
            assert!(!c.code.starts_with("ru"), "excluded language listed");
            assert!(TIMEZONES.contains(&c.timezone), "{} suggests unlisted {}", c.code, c.timezone);
            assert!(keyboard_allowed(c.keyboard));
        }
        let mut seen = std::collections::HashSet::new();
        for kb in KEYBOARDS {
            assert!(seen.insert(kb.code), "duplicate {}", kb.code);
            assert!(!kb.code.starts_with("ru"));
        }
        assert!(!TIMEZONES.contains(&"Europe/Moscow"));
        assert_eq!(LOCALES[0].code, "en_US.UTF-8");
        assert_eq!(LOCALES[1].code, "uk_UA.UTF-8");
        assert_eq!(KEYBOARDS[1].code, "ua");
    }

    #[test]
    fn validators() {
        assert!(locale_allowed("uk_UA.UTF-8"));
        assert!(locale_allowed("eo_XX.UTF-8"), "well-formed locales pass");
        assert!(!locale_allowed("ru_RU.UTF-8"));
        assert!(!locale_allowed("ru_UA.UTF-8"));
        assert!(!locale_allowed("en_US"));
        assert!(!locale_allowed("../etc"));
        assert!(keyboard_allowed("ua(winkeys)"));
        assert!(keyboard_allowed("us"));
        assert!(!keyboard_allowed("ru"));
        assert!(!keyboard_allowed("ru(phonetic)"));
        assert!(!keyboard_allowed("US"));
        assert!(!keyboard_allowed("us;rm -rf"));
        assert!(timezone_allowed("Europe/Kyiv"));
        assert!(timezone_allowed("Etc/UTC"));
        assert!(!timezone_allowed("leapseconds"));
        assert!(!timezone_allowed("tzdata.zi"));
        assert!(!timezone_allowed("zone.tab"));
        assert!(!timezone_allowed("../../etc/passwd"));
        assert!(!timezone_allowed("/etc/passwd"));
        assert!(!timezone_allowed("Europe/Moscow"));
        let td = crate::testutil::TempDir::new("tzif-check");
        let fake_tz = td.path().join("valid");
        let fake_not_tz = td.path().join("leapseconds");
        std::fs::write(&fake_tz, b"TZif2\0\0\0rest").unwrap();
        std::fs::write(&fake_not_tz, b"# leap seconds data\n").unwrap();
        assert!(is_valid_tzif_file(&fake_tz));
        assert!(!is_valid_tzif_file(&fake_not_tz));
    }

    #[test]
    fn suggestions() {
        let r = region_for_locale("uk_UA.UTF-8").unwrap();
        assert_eq!((r.kb_layout.as_str(), r.kb_extra.as_deref(), r.timezone.as_str()), ("us", Some("ua"), "Europe/Kyiv"));
        let r = region_for_locale("de_DE.UTF-8").unwrap();
        assert_eq!((r.kb_layout.as_str(), r.kb_extra.as_deref()), ("de", None));
        assert!(region_for_locale("xx_YY.UTF-8").is_none());
        let d = default_region();
        assert_eq!((d.locale.as_str(), d.timezone.as_str(), d.kb_layout.as_str()), ("en_US.UTF-8", "America/New_York", "us"));
        assert_eq!(suggest_username("Anna Smith"), "anna");
        assert_eq!(suggest_username("  O'Neil  "), "oneil");
        assert_eq!(suggest_username("Олена"), "");
        assert_eq!(suggest_username("42Bob"), "bob");
        assert_eq!(suggest_hostname("anna"), "anna-pc");
        assert_eq!(suggest_hostname(""), "nfua-system");
    }

    #[test]
    fn all_111_i18n_languages_map_to_valid_region_without_russian() {
        use nfua_common_rs::i18n;
        assert_eq!(i18n::LOCALES.len(), 111);
        for meta in i18n::LOCALES {
            assert!(!meta.code.to_ascii_lowercase().starts_with("ru"));
            assert!(!meta.posix_locale.to_ascii_lowercase().starts_with("ru"));
            let r_code = region_for_locale(meta.code)
                .unwrap_or_else(|| panic!("missing region_for_locale for {}", meta.code));
            let r_posix = region_for_locale(meta.posix_locale)
                .unwrap_or_else(|| panic!("missing region_for_locale for {}", meta.posix_locale));
            assert_eq!(r_code, r_posix, "mismatch for {}", meta.code);
            assert!(locale_allowed(&r_code.locale), "disallowed locale {}", r_code.locale);
            assert!(timezone_allowed(&r_code.timezone), "disallowed tz {}", r_code.timezone);
            assert!(keyboard_allowed(&r_code.kb_layout), "disallowed kb {}", r_code.kb_layout);
            assert!(!r_code.kb_layout.starts_with("ru"));
            if let Some(extra) = &r_code.kb_extra {
                assert!(keyboard_allowed(extra), "disallowed extra kb {extra}");
                assert!(!extra.starts_with("ru"));
            }
        }
        for non_latin in [
            "uk", "ja", "ko", "zh-Hans", "zh-Hant", "ar", "he", "bg", "el", "th", "hi", "bn", "ta",
            "ur", "fa", "ka", "hy", "kk", "mk", "am", "ti", "ne", "si", "my", "km", "lo", "mn",
            "ps", "ckb", "sd", "ky", "tg", "pa", "gu", "mr", "te", "kn", "ml", "or", "bo", "as",
        ] {
            let r = region_for_locale(non_latin).unwrap();
            assert_eq!(r.kb_layout, "us", "{non_latin} should keep US primary");
            assert!(r.kb_extra.is_some(), "{non_latin} should suggest secondary layout");
        }
        // Only Esperanto ("eo") uses UTC; every other locale has a geographic zoneinfo timezone.
        for meta in i18n::LOCALES {
            let r = region_for_locale(meta.code).unwrap();
            if meta.code != "eo" {
                assert_ne!(r.timezone, "UTC", "{} still fell back to UTC", meta.code);
            }
            assert!(!is_missing_glibc_posix_locale(&r.locale), "{} returned broken glibc locale {}", meta.code, r.locale);
            assert!(
                std::path::Path::new("/usr/share/zoneinfo").join(&r.timezone).is_file(),
                "{} zone {} missing on host",
                meta.code,
                r.timezone
            );
        }
        for (raw, mapped) in [
            ("co_FR.UTF-8", "fr_FR.UTF-8"),
            ("jv_ID.UTF-8", "id_ID.UTF-8"),
            ("ceb_PH.UTF-8", "tl_PH.UTF-8"),
            ("haw_US.UTF-8", "en_US.UTF-8"),
            ("sn_ZW.UTF-8", "en_ZW.UTF-8"),
            ("ny_MW.UTF-8", "en_GB.UTF-8"),
            ("qu_PE.UTF-8", "quz_PE.UTF-8"),
        ] {
            assert!(is_missing_glibc_posix_locale(raw));
            assert!(!locale_allowed(raw), "{raw} must not be passed raw to glibc");
            assert_eq!(glibc_posix_locale(raw), mapped);
            assert!(locale_allowed(mapped));
        }
        assert!(region_for_locale("ru").is_none());
        assert!(region_for_locale("ru_RU.UTF-8").is_none());
    }

    #[test]
    fn language_extra_pack_resolver_covers_cjk_complex_and_standard() {
        let zh_s = language_extra_pack("zh-Hans").unwrap();
        assert!(zh_s.needs_fcitx5);
        assert!(zh_s.apt_packages.contains(&"fcitx5-chinese-addons"));
        assert!(zh_s.apt_packages.contains(&"fonts-noto-cjk"));
        assert_eq!(language_extra_pack("zh-Hant").unwrap().apt_packages, zh_s.apt_packages);

        let ja = language_extra_pack("ja").unwrap();
        assert!(ja.needs_fcitx5);
        assert!(ja.apt_packages.contains(&"fcitx5-mozc"));
        assert_eq!(
            ime_environment_conf(&ja),
            Some("GTK_IM_MODULE=fcitx\nQT_IM_MODULE=fcitx\nXMODIFIERS=@im=fcitx\n")
        );

        let ko = language_extra_pack("ko").unwrap();
        assert!(ko.needs_fcitx5);
        assert!(ko.apt_packages.contains(&"fcitx5-hangul"));

        let vi = language_extra_pack("vi").unwrap();
        assert!(vi.needs_fcitx5);
        assert!(vi.apt_packages.contains(&"fcitx5-unikey"));
        assert!(!vi.apt_packages.contains(&"fonts-noto-cjk"));

        for complex in ["th", "hi", "ar", "he", "ka", "hy", "bo", "am", "ckb"] {
            let p = language_extra_pack(complex).unwrap();
            assert!(!p.needs_fcitx5);
            assert_eq!(p.apt_packages, ["fonts-noto-core", "fonts-noto-extra"]);
            assert_eq!(ime_environment_conf(&p), None);
        }

        for std_lang in ["en", "uk", "de", "fr", "es", "pl", "ru"] {
            assert!(language_extra_pack(std_lang).is_none(), "{std_lang}");
        }
    }
}
