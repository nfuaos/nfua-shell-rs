//! 111 supported global NFUA OS locales and BCP-47 tag resolution.
//!
//! Policy: Ukrainian (`uk`), English (`en`), and 109 other global languages.
//! Russian (`ru` / `ru_*` / `ru-*`) is explicitly excluded and ignored.

/// Canonical fallback locale code.
pub const DEFAULT_LOCALE: &str = "en";

/// Metadata describing a supported NFUA OS UI locale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocaleMeta {
    /// Canonical BCP-47 language tag (e.g. `"uk"`, `"en"`, `"zh-Hant"`, `"pt-BR"`).
    pub code: &'static str,
    /// Autonym in the language's own script.
    pub native_name: &'static str,
    /// English display name.
    pub english_name: &'static str,
    /// `true` for right-to-left scripts (`ar`, `he`, `ur`, `fa`, `ps`, `ckb`, `sd`).
    pub rtl: bool,
    /// Recommended Noto font family for rendering this script.
    pub font_family_hint: &'static str,
    /// Standard POSIX UTF-8 locale identifier (e.g. `"uk_UA.UTF-8"`).
    pub posix_locale: &'static str,
}

/// Complete registry of 111 supported global locales in NFUA OS.
pub const LOCALES: &[LocaleMeta] = &[
    LocaleMeta {
        code: "en",
        native_name: "English",
        english_name: "English",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "en_US.UTF-8",
    },
    LocaleMeta {
        code: "uk",
        native_name: "Українська",
        english_name: "Ukrainian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "uk_UA.UTF-8",
    },
    LocaleMeta {
        code: "de",
        native_name: "Deutsch",
        english_name: "German",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "de_DE.UTF-8",
    },
    LocaleMeta {
        code: "fr",
        native_name: "Français",
        english_name: "French",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "fr_FR.UTF-8",
    },
    LocaleMeta {
        code: "es",
        native_name: "Español",
        english_name: "Spanish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "es_ES.UTF-8",
    },
    LocaleMeta {
        code: "pl",
        native_name: "Polski",
        english_name: "Polish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "pl_PL.UTF-8",
    },
    LocaleMeta {
        code: "ja",
        native_name: "日本語",
        english_name: "Japanese",
        rtl: false,
        font_family_hint: "Noto Sans CJK JP",
        posix_locale: "ja_JP.UTF-8",
    },
    LocaleMeta {
        code: "ko",
        native_name: "한국어",
        english_name: "Korean",
        rtl: false,
        font_family_hint: "Noto Sans CJK KR",
        posix_locale: "ko_KR.UTF-8",
    },
    LocaleMeta {
        code: "zh-Hant",
        native_name: "繁體中文",
        english_name: "Chinese (Traditional)",
        rtl: false,
        font_family_hint: "Noto Sans CJK TC",
        posix_locale: "zh_TW.UTF-8",
    },
    LocaleMeta {
        code: "zh-Hans",
        native_name: "简体中文",
        english_name: "Chinese (Simplified)",
        rtl: false,
        font_family_hint: "Noto Sans CJK SC",
        posix_locale: "zh_CN.UTF-8",
    },
    LocaleMeta {
        code: "ar",
        native_name: "العربية",
        english_name: "Arabic",
        rtl: true,
        font_family_hint: "Noto Sans Arabic",
        posix_locale: "ar_SA.UTF-8",
    },
    LocaleMeta {
        code: "he",
        native_name: "עברית",
        english_name: "Hebrew",
        rtl: true,
        font_family_hint: "Noto Sans Hebrew",
        posix_locale: "he_IL.UTF-8",
    },
    LocaleMeta {
        code: "tr",
        native_name: "Türkçe",
        english_name: "Turkish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "tr_TR.UTF-8",
    },
    LocaleMeta {
        code: "it",
        native_name: "Italiano",
        english_name: "Italian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "it_IT.UTF-8",
    },
    LocaleMeta {
        code: "pt-BR",
        native_name: "Português (Brasil)",
        english_name: "Portuguese (Brazil)",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "pt_BR.UTF-8",
    },
    LocaleMeta {
        code: "pt",
        native_name: "Português",
        english_name: "Portuguese",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "pt_PT.UTF-8",
    },
    LocaleMeta {
        code: "nl",
        native_name: "Nederlands",
        english_name: "Dutch",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "nl_NL.UTF-8",
    },
    LocaleMeta {
        code: "sv",
        native_name: "Svenska",
        english_name: "Swedish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sv_SE.UTF-8",
    },
    LocaleMeta {
        code: "no",
        native_name: "Norsk",
        english_name: "Norwegian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "nb_NO.UTF-8",
    },
    LocaleMeta {
        code: "da",
        native_name: "Dansk",
        english_name: "Danish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "da_DK.UTF-8",
    },
    LocaleMeta {
        code: "fi",
        native_name: "Suomi",
        english_name: "Finnish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "fi_FI.UTF-8",
    },
    LocaleMeta {
        code: "cs",
        native_name: "Čeština",
        english_name: "Czech",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "cs_CZ.UTF-8",
    },
    LocaleMeta {
        code: "sk",
        native_name: "Slovenčina",
        english_name: "Slovak",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sk_SK.UTF-8",
    },
    LocaleMeta {
        code: "hu",
        native_name: "Magyar",
        english_name: "Hungarian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "hu_HU.UTF-8",
    },
    LocaleMeta {
        code: "ro",
        native_name: "Română",
        english_name: "Romanian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ro_RO.UTF-8",
    },
    LocaleMeta {
        code: "bg",
        native_name: "Български",
        english_name: "Bulgarian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "bg_BG.UTF-8",
    },
    LocaleMeta {
        code: "hr",
        native_name: "Hrvatski",
        english_name: "Croatian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "hr_HR.UTF-8",
    },
    LocaleMeta {
        code: "sr-Latn",
        native_name: "Srpski (latinica)",
        english_name: "Serbian (Latin)",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sr_RS@latin",
    },
    LocaleMeta {
        code: "sl",
        native_name: "Slovenščina",
        english_name: "Slovenian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sl_SI.UTF-8",
    },
    LocaleMeta {
        code: "lt",
        native_name: "Lietuvių",
        english_name: "Lithuanian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "lt_LT.UTF-8",
    },
    LocaleMeta {
        code: "lv",
        native_name: "Latviešu",
        english_name: "Latvian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "lv_LV.UTF-8",
    },
    LocaleMeta {
        code: "et",
        native_name: "Eesti",
        english_name: "Estonian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "et_EE.UTF-8",
    },
    LocaleMeta {
        code: "el",
        native_name: "Ελληνικά",
        english_name: "Greek",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "el_GR.UTF-8",
    },
    LocaleMeta {
        code: "vi",
        native_name: "Tiếng Việt",
        english_name: "Vietnamese",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "vi_VN.UTF-8",
    },
    LocaleMeta {
        code: "th",
        native_name: "ไทย",
        english_name: "Thai",
        rtl: false,
        font_family_hint: "Noto Sans Thai",
        posix_locale: "th_TH.UTF-8",
    },
    LocaleMeta {
        code: "id",
        native_name: "Bahasa Indonesia",
        english_name: "Indonesian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "id_ID.UTF-8",
    },
    LocaleMeta {
        code: "ms",
        native_name: "Bahasa Melayu",
        english_name: "Malay",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ms_MY.UTF-8",
    },
    LocaleMeta {
        code: "tl",
        native_name: "Tagalog",
        english_name: "Tagalog",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "tl_PH.UTF-8",
    },
    LocaleMeta {
        code: "hi",
        native_name: "हिन्दी",
        english_name: "Hindi",
        rtl: false,
        font_family_hint: "Noto Sans Devanagari",
        posix_locale: "hi_IN.UTF-8",
    },
    LocaleMeta {
        code: "bn",
        native_name: "বাংলা",
        english_name: "Bengali",
        rtl: false,
        font_family_hint: "Noto Sans Bengali",
        posix_locale: "bn_BD.UTF-8",
    },
    LocaleMeta {
        code: "ta",
        native_name: "தமிழ்",
        english_name: "Tamil",
        rtl: false,
        font_family_hint: "Noto Sans Tamil",
        posix_locale: "ta_IN.UTF-8",
    },
    LocaleMeta {
        code: "ur",
        native_name: "اردو",
        english_name: "Urdu",
        rtl: true,
        font_family_hint: "Noto Sans Arabic",
        posix_locale: "ur_PK.UTF-8",
    },
    LocaleMeta {
        code: "fa",
        native_name: "فارسی",
        english_name: "Persian",
        rtl: true,
        font_family_hint: "Noto Sans Arabic",
        posix_locale: "fa_IR.UTF-8",
    },
    LocaleMeta {
        code: "ka",
        native_name: "ქართული",
        english_name: "Georgian",
        rtl: false,
        font_family_hint: "Noto Sans Georgian",
        posix_locale: "ka_GE.UTF-8",
    },
    LocaleMeta {
        code: "hy",
        native_name: "Հայերեն",
        english_name: "Armenian",
        rtl: false,
        font_family_hint: "Noto Sans Armenian",
        posix_locale: "hy_AM.UTF-8",
    },
    LocaleMeta {
        code: "az",
        native_name: "Azərbaycan",
        english_name: "Azerbaijani",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "az_AZ.UTF-8",
    },
    LocaleMeta {
        code: "kk",
        native_name: "Қазақша",
        english_name: "Kazakh",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "kk_KZ.UTF-8",
    },
    LocaleMeta {
        code: "uz",
        native_name: "Oʻzbekcha",
        english_name: "Uzbek",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "uz_UZ.UTF-8",
    },
    LocaleMeta {
        code: "ca",
        native_name: "Català",
        english_name: "Catalan",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ca_ES.UTF-8",
    },
    LocaleMeta {
        code: "eu",
        native_name: "Euskara",
        english_name: "Basque",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "eu_ES.UTF-8",
    },
    LocaleMeta {
        code: "is",
        native_name: "Íslenska",
        english_name: "Icelandic",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "is_IS.UTF-8",
    },
    LocaleMeta {
        code: "ga",
        native_name: "Gaeilge",
        english_name: "Irish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ga_IE.UTF-8",
    },
    LocaleMeta {
        code: "cy",
        native_name: "Cymraeg",
        english_name: "Welsh",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "cy_GB.UTF-8",
    },
    LocaleMeta {
        code: "gd",
        native_name: "Gàidhlig",
        english_name: "Scottish Gaelic",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "gd_GB.UTF-8",
    },
    LocaleMeta {
        code: "gl",
        native_name: "Galego",
        english_name: "Galician",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "gl_ES.UTF-8",
    },
    LocaleMeta {
        code: "sq",
        native_name: "Shqip",
        english_name: "Albanian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sq_AL.UTF-8",
    },
    LocaleMeta {
        code: "bs",
        native_name: "Bosanski",
        english_name: "Bosnian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "bs_BA.UTF-8",
    },
    LocaleMeta {
        code: "mk",
        native_name: "Македонски",
        english_name: "Macedonian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "mk_MK.UTF-8",
    },
    LocaleMeta {
        code: "mt",
        native_name: "Malti",
        english_name: "Maltese",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "mt_MT.UTF-8",
    },
    LocaleMeta {
        code: "lb",
        native_name: "Lëtzebuergesch",
        english_name: "Luxembourgish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "lb_LU.UTF-8",
    },
    LocaleMeta {
        code: "fo",
        native_name: "Føroyskt",
        english_name: "Faroese",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "fo_FO.UTF-8",
    },
    LocaleMeta {
        code: "fy",
        native_name: "Frysk",
        english_name: "Western Frisian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "fy_NL.UTF-8",
    },
    LocaleMeta {
        code: "br",
        native_name: "Brezhoneg",
        english_name: "Breton",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "br_FR.UTF-8",
    },
    LocaleMeta {
        code: "oc",
        native_name: "Occitan",
        english_name: "Occitan",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "oc_FR.UTF-8",
    },
    LocaleMeta {
        code: "co",
        native_name: "Corsu",
        english_name: "Corsican",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "co_FR.UTF-8",
    },
    LocaleMeta {
        code: "af",
        native_name: "Afrikaans",
        english_name: "Afrikaans",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "af_ZA.UTF-8",
    },
    LocaleMeta {
        code: "sw",
        native_name: "Kiswahili",
        english_name: "Swahili",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sw_KE.UTF-8",
    },
    LocaleMeta {
        code: "am",
        native_name: "አማርኛ",
        english_name: "Amharic",
        rtl: false,
        font_family_hint: "Noto Sans Ethiopic",
        posix_locale: "am_ET.UTF-8",
    },
    LocaleMeta {
        code: "zu",
        native_name: "isiZulu",
        english_name: "Zulu",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "zu_ZA.UTF-8",
    },
    LocaleMeta {
        code: "xh",
        native_name: "isiXhosa",
        english_name: "Xhosa",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "xh_ZA.UTF-8",
    },
    LocaleMeta {
        code: "yo",
        native_name: "Yorùbá",
        english_name: "Yoruba",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "yo_NG.UTF-8",
    },
    LocaleMeta {
        code: "ig",
        native_name: "Igbo",
        english_name: "Igbo",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ig_NG.UTF-8",
    },
    LocaleMeta {
        code: "ha",
        native_name: "Hausa",
        english_name: "Hausa",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ha_NG.UTF-8",
    },
    LocaleMeta {
        code: "so",
        native_name: "Soomaali",
        english_name: "Somali",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "so_SO.UTF-8",
    },
    LocaleMeta {
        code: "rw",
        native_name: "Ikinyarwanda",
        english_name: "Kinyarwanda",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "rw_RW.UTF-8",
    },
    LocaleMeta {
        code: "mg",
        native_name: "Malagasy",
        english_name: "Malagasy",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "mg_MG.UTF-8",
    },
    LocaleMeta {
        code: "ne",
        native_name: "नेपाली",
        english_name: "Nepali",
        rtl: false,
        font_family_hint: "Noto Sans Devanagari",
        posix_locale: "ne_NP.UTF-8",
    },
    LocaleMeta {
        code: "si",
        native_name: "සිංහල",
        english_name: "Sinhala",
        rtl: false,
        font_family_hint: "Noto Sans Sinhala",
        posix_locale: "si_LK.UTF-8",
    },
    LocaleMeta {
        code: "my",
        native_name: "မြန်မာ",
        english_name: "Burmese",
        rtl: false,
        font_family_hint: "Noto Sans Myanmar",
        posix_locale: "my_MM.UTF-8",
    },
    LocaleMeta {
        code: "km",
        native_name: "ខ្មែរ",
        english_name: "Khmer",
        rtl: false,
        font_family_hint: "Noto Sans Khmer",
        posix_locale: "km_KH.UTF-8",
    },
    LocaleMeta {
        code: "lo",
        native_name: "ລາວ",
        english_name: "Lao",
        rtl: false,
        font_family_hint: "Noto Sans Lao",
        posix_locale: "lo_LA.UTF-8",
    },
    LocaleMeta {
        code: "mn",
        native_name: "Монгол",
        english_name: "Mongolian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "mn_MN.UTF-8",
    },
    LocaleMeta {
        code: "ps",
        native_name: "پښتو",
        english_name: "Pashto",
        rtl: true,
        font_family_hint: "Noto Sans Arabic",
        posix_locale: "ps_AF.UTF-8",
    },
    LocaleMeta {
        code: "ku",
        native_name: "Kurdî",
        english_name: "Kurdish",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ku_TR.UTF-8",
    },
    LocaleMeta {
        code: "ckb",
        native_name: "کوردیی ناوەندی",
        english_name: "Central Kurdish",
        rtl: true,
        font_family_hint: "Noto Sans Arabic",
        posix_locale: "ckb_IQ.UTF-8",
    },
    LocaleMeta {
        code: "sd",
        native_name: "سنڌي",
        english_name: "Sindhi",
        rtl: true,
        font_family_hint: "Noto Sans Arabic",
        posix_locale: "sd_PK.UTF-8",
    },
    LocaleMeta {
        code: "tk",
        native_name: "Türkmençe",
        english_name: "Turkmen",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "tk_TM.UTF-8",
    },
    LocaleMeta {
        code: "ky",
        native_name: "Кыргызча",
        english_name: "Kyrgyz",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ky_KG.UTF-8",
    },
    LocaleMeta {
        code: "tg",
        native_name: "Тоҷикӣ",
        english_name: "Tajik",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "tg_TJ.UTF-8",
    },
    LocaleMeta {
        code: "pa",
        native_name: "ਪੰਜਾਬੀ",
        english_name: "Punjabi",
        rtl: false,
        font_family_hint: "Noto Sans Gurmukhi",
        posix_locale: "pa_IN.UTF-8",
    },
    LocaleMeta {
        code: "gu",
        native_name: "ગુજરાતી",
        english_name: "Gujarati",
        rtl: false,
        font_family_hint: "Noto Sans Gujarati",
        posix_locale: "gu_IN.UTF-8",
    },
    LocaleMeta {
        code: "mr",
        native_name: "मराठी",
        english_name: "Marathi",
        rtl: false,
        font_family_hint: "Noto Sans Devanagari",
        posix_locale: "mr_IN.UTF-8",
    },
    LocaleMeta {
        code: "te",
        native_name: "తెలుగు",
        english_name: "Telugu",
        rtl: false,
        font_family_hint: "Noto Sans Telugu",
        posix_locale: "te_IN.UTF-8",
    },
    LocaleMeta {
        code: "kn",
        native_name: "ಕನ್ನಡ",
        english_name: "Kannada",
        rtl: false,
        font_family_hint: "Noto Sans Kannada",
        posix_locale: "kn_IN.UTF-8",
    },
    LocaleMeta {
        code: "ml",
        native_name: "മലയാളം",
        english_name: "Malayalam",
        rtl: false,
        font_family_hint: "Noto Sans Malayalam",
        posix_locale: "ml_IN.UTF-8",
    },
    LocaleMeta {
        code: "or",
        native_name: "ଓଡ଼ିଆ",
        english_name: "Odia",
        rtl: false,
        font_family_hint: "Noto Sans Oriya",
        posix_locale: "or_IN.UTF-8",
    },
    LocaleMeta {
        code: "jv",
        native_name: "Basa Jawa",
        english_name: "Javanese",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "jv_ID.UTF-8",
    },
    LocaleMeta {
        code: "su",
        native_name: "Basa Sunda",
        english_name: "Sundanese",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "su_ID.UTF-8",
    },
    LocaleMeta {
        code: "mi",
        native_name: "Māori",
        english_name: "Māori",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "mi_NZ.UTF-8",
    },
    LocaleMeta {
        code: "eo",
        native_name: "Esperanto",
        english_name: "Esperanto",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "eo_US.UTF-8",
    },
    LocaleMeta {
        code: "bo",
        native_name: "བོད་སྐད་",
        english_name: "Tibetan",
        rtl: false,
        font_family_hint: "Noto Serif Tibetan",
        posix_locale: "bo_CN.UTF-8",
    },
    LocaleMeta {
        code: "as",
        native_name: "অসমীয়া",
        english_name: "Assamese",
        rtl: false,
        font_family_hint: "Noto Sans Bengali",
        posix_locale: "as_IN.UTF-8",
    },
    LocaleMeta {
        code: "ceb",
        native_name: "Cebuano",
        english_name: "Cebuano",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ceb_PH.UTF-8",
    },
    LocaleMeta {
        code: "haw",
        native_name: "ʻŌlelo Hawaiʻi",
        english_name: "Hawaiian",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "haw_US.UTF-8",
    },
    LocaleMeta {
        code: "sm",
        native_name: "Gagana Sāmoa",
        english_name: "Samoan",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sm_WS.UTF-8",
    },
    LocaleMeta {
        code: "sn",
        native_name: "chiShona",
        english_name: "Shona",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "sn_ZW.UTF-8",
    },
    LocaleMeta {
        code: "ny",
        native_name: "Chichewa",
        english_name: "Chichewa",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "ny_MW.UTF-8",
    },
    LocaleMeta {
        code: "st",
        native_name: "Sesotho",
        english_name: "Southern Sotho",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "st_ZA.UTF-8",
    },
    LocaleMeta {
        code: "ti",
        native_name: "ትግርኛ",
        english_name: "Tigrinya",
        rtl: false,
        font_family_hint: "Noto Sans Ethiopic",
        posix_locale: "ti_ET.UTF-8",
    },
    LocaleMeta {
        code: "om",
        native_name: "Oromoo",
        english_name: "Oromo",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "om_ET.UTF-8",
    },
    LocaleMeta {
        code: "qu",
        native_name: "Runasimi",
        english_name: "Quechua",
        rtl: false,
        font_family_hint: "Noto Sans",
        posix_locale: "qu_PE.UTF-8",
    },
];

/// Return the index into [`LOCALES`] for a canonical locale `code`.
pub fn locale_index(code: &str) -> Option<usize> {
    LOCALES.iter().position(|m| m.code.eq_ignore_ascii_case(code))
}

/// Look up exact canonical metadata by BCP-47 `code` (case-insensitive).
pub fn find_locale(code: &str) -> Option<&'static LocaleMeta> {
    locale_index(code).map(|i| &LOCALES[i])
}

/// Normalize a BCP-47 or POSIX locale tag into lowercase hyphenated form without charset.
fn normalize_tag(raw: &str) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase().replace('_', "-");
    let has_latin_mod = lower.ends_with("@latin") || lower.contains("@latin.");
    let no_mod = lower.split('@').next().unwrap_or("");
    let base = no_mod.split('.').next().unwrap_or("").trim_matches('-');
    if base.is_empty() || base == "c" || base == "posix" {
        return None;
    }
    Some((base.to_string(), has_latin_mod))
}

/// Return `true` when `tag` refers to the excluded `ru` locale family.
pub fn is_blocked_locale_tag(tag: &str) -> bool {
    let Some((norm, _)) = normalize_tag(tag) else {
        return false;
    };
    let primary = norm.split('-').next().unwrap_or("");
    matches!(primary, "ru" | "rus")
}

/// Resolve any BCP-47 or POSIX locale string to a supported [`LocaleMeta`] using
/// script/region aliases and base-tag fallback. Returns `None` for unknown,
/// POSIX `C`/`POSIX`, or excluded `ru*` tags.
pub fn try_resolve_locale(tag: &str) -> Option<&'static LocaleMeta> {
    let (norm, has_latin_mod) = normalize_tag(tag)?;
    let primary = norm.split('-').next().unwrap_or("");
    if matches!(primary, "ru" | "rus") {
        return None;
    }

    if has_latin_mod && primary == "sr" {
        return find_locale("sr-Latn");
    }

    // 1. Exact canonical match (handles "pt-BR", "zh-Hant", "zh-Hans", "sr-Latn", etc.).
    if let Some(meta) = find_locale(&norm) {
        return Some(meta);
    }

    // 2. Script, regional, and legacy ISO-639 aliases before base-tag fallback.
    let alias = match norm.as_str() {
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant-tw" | "zh-hant-hk" | "zh-hant-mo" => {
            Some("zh-Hant")
        }
        "zh" | "zh-cn" | "zh-sg" | "zh-hans-cn" | "zh-hans-sg" => Some("zh-Hans"),
        "sr" | "sr-rs" | "sr-me" | "sr-ba" | "sr-latn-rs" | "sr-latn-me" | "sr-latn-ba" => {
            Some("sr-Latn")
        }
        "nb" | "nb-no" | "nn" | "nn-no" | "no-no" => Some("no"),
        "fil" | "fil-ph" => Some("tl"),
        "iw" | "iw-il" => Some("he"),
        "in" | "in-id" => Some("id"),
        "jw" | "jw-id" => Some("jv"),
        "ku-arab" | "ku-arab-iq" | "ku-iq" => Some("ckb"),
        "kmr" | "kmr-tr" => Some("ku"),
        "nya" | "nya-mw" => Some("ny"),
        _ => None,
    };
    if let Some(target) = alias {
        return find_locale(target);
    }

    // 3. Multi-subtag prefix aliases (e.g. "zh-Hant-*" / "zh-Hans-*" / "pt-BR-*").
    if norm.starts_with("zh-hant-") {
        return find_locale("zh-Hant");
    }
    if norm.starts_with("zh-hans-") {
        return find_locale("zh-Hans");
    }
    if norm.starts_with("pt-br-") {
        return find_locale("pt-BR");
    }
    if norm.starts_with("sr-latn-") {
        return find_locale("sr-Latn");
    }
    if norm.starts_with("ku-arab-") {
        return find_locale("ckb");
    }
    if primary == "iw" {
        return find_locale("he");
    }
    if primary == "in" {
        return find_locale("id");
    }
    if primary == "jw" {
        return find_locale("jv");
    }
    if primary == "fil" {
        return find_locale("tl");
    }
    if primary == "kmr" {
        return find_locale("ku");
    }
    if primary == "nya" {
        return find_locale("ny");
    }

    // 4. Primary base-tag fallback (e.g. "uk-UA" -> "uk", "pt-PT" -> "pt", "en-GB" -> "en").
    find_locale(primary)
}

/// Resolve any tag to a supported [`LocaleMeta`], falling back to `"en"` when
/// unknown, empty, `C`/`POSIX`, or excluded.
pub fn resolve_locale(tag: &str) -> &'static LocaleMeta {
    try_resolve_locale(tag).unwrap_or(&LOCALES[0])
}

/// Resolve any tag to its index inside [`LOCALES`], falling back to `0` (`"en"`).
pub fn resolve_locale_index(tag: &str) -> usize {
    let code = resolve_locale(tag).code;
    locale_index(code).unwrap_or(0)
}
