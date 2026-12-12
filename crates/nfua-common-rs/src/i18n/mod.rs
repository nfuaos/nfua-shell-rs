//! Global NFUA OS multi-language internationalization (i18n) engine.
//!
//! Supports 111 global languages (Ukrainian `uk`, English `en`, and 109 other
//! languages; Russian `ru` is excluded by policy) with:
//! - Lock-free atomic fast path for [`t`]
//! - BCP-47 & POSIX tag normalization with base-tag fallback in [`t_for`]
//! - RTL detection via [`is_rtl`]
//! - Atomic persistence in `~/.config/nfua/locale.json` (plus isolated
//!   [`load_locale_from`] / [`save_locale_to`] helpers)
//! - Safe system locale detection via [`detect_system_locale`]

pub mod catalog;
pub mod locales;
pub mod packs;
pub mod phrases;
pub mod phrases_ext;

pub use catalog::MsgKey;
pub use locales::{
    find_locale, is_blocked_locale_tag, locale_index, resolve_locale, try_resolve_locale,
    LocaleMeta, DEFAULT_LOCALE, LOCALES,
};
pub use packs::{
    clear_missing_pack_cache, has_external_pack, installed_external_packs, validate_pack_bytes,
};
pub use phrases::{has_full_translation, tr, tr_dyn, tr_dyn_locale, tr_locale};
pub use phrases_ext::EXT_PHRASE_COUNT;

use crate::config;
use crate::paths::{self, XdgKind};
use serde_json::{Map, Value};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const LOCALE_ENV: &str = "NFUA_LOCALE_FILE";
const UNINIT_LOCALE: usize = usize::MAX;

static ACTIVE_LOCALE_IDX: AtomicUsize = AtomicUsize::new(UNINIT_LOCALE);
static LOCALE_INIT_LOCK: Mutex<()> = Mutex::new(());

/// Path to the user's persisted locale config (`$NFUA_LOCALE_FILE` or `~/.config/nfua/locale.json`).
pub fn locale_file() -> PathBuf {
    env::var_os(LOCALE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            paths::xdg_base(XdgKind::Config)
                .join(paths::ROOT)
                .join("locale.json")
        })
}

/// Read and validate a canonical locale code from an explicit JSON file path.
///
/// Returns `None` if the file is missing, unreadable, malformed JSON, or holds
/// an unsupported / excluded (`ru*`) locale tag.
pub fn load_locale_from(path: &Path) -> Option<String> {
    let map = config::read_checked(path).ok()?;
    for key in ["locale", "language", "code"] {
        if let Some(raw) = map.get(key).and_then(Value::as_str) {
            if let Some(meta) = locales::try_resolve_locale(raw) {
                return Some(meta.code.to_string());
            }
            return None;
        }
    }
    None
}

/// Validate `code` and atomically persist its canonical BCP-47 tag into `path`.
///
/// Rejects unsupported or excluded (`ru*`) locale codes without modifying `path`.
pub fn save_locale_to(path: &Path, code: &str) -> Result<(), String> {
    let meta = locales::try_resolve_locale(code)
        .ok_or_else(|| format!("unsupported locale: {code:?}"))?;
    let mut patch = Map::new();
    patch.insert("locale".into(), Value::String(meta.code.to_string()));
    config::merge_write(path, &patch, &[], true)?;
    Ok(())
}

/// Detect the preferred supported locale from explicit `NFUA_LANG`, `LC_ALL`, and `LANG` values.
///
/// Ignores POSIX `C`/`POSIX` and excluded `ru*` values, falling back to `"en"`.
pub fn detect_system_locale_from(
    nfua_lang: Option<&str>,
    lc_all: Option<&str>,
    lang: Option<&str>,
) -> &'static str {
    for raw in [nfua_lang, lc_all, lang].into_iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || locales::is_blocked_locale_tag(trimmed) {
            continue;
        }
        if let Some(meta) = locales::try_resolve_locale(trimmed) {
            return meta.code;
        }
    }
    DEFAULT_LOCALE
}

/// Detect the system locale safely from `NFUA_LANG`, `LC_ALL`, and `LANG`,
/// ignoring `ru*` and falling back to `"en"`.
pub fn detect_system_locale() -> String {
    let nfua_lang = env::var("NFUA_LANG").ok();
    let lc_all = env::var("LC_ALL").ok();
    let lang = env::var("LANG").ok();
    detect_system_locale_from(nfua_lang.as_deref(), lc_all.as_deref(), lang.as_deref()).to_string()
}

fn load_initial_locale_index() -> usize {
    if let Some(saved) = load_locale_from(&locale_file()) {
        return locales::resolve_locale_index(&saved);
    }
    let detected = detect_system_locale();
    locales::resolve_locale_index(&detected)
}

fn active_index() -> usize {
    let idx = ACTIVE_LOCALE_IDX.load(Ordering::Acquire);
    if idx < LOCALES.len() {
        return idx;
    }
    let _guard = LOCALE_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let idx = ACTIVE_LOCALE_IDX.load(Ordering::Acquire);
    if idx < LOCALES.len() {
        return idx;
    }
    let init_idx = load_initial_locale_index();
    ACTIVE_LOCALE_IDX.store(init_idx, Ordering::Release);
    init_idx
}

/// Translate `key` using the currently active cached locale (lock-free fast path).
pub fn t(key: MsgKey) -> &'static str {
    let meta = &LOCALES[active_index()];
    catalog::lookup_canonical(meta.code, key)
}

/// Translate `key` for an arbitrary BCP-47 or POSIX `lang` tag with base-tag
/// fallback and `"en"` fallback for unknown or excluded tags.
pub fn t_for(lang: &str, key: MsgKey) -> &'static str {
    let meta = locales::resolve_locale(lang);
    catalog::lookup_canonical(meta.code, key)
}

/// Format [`MsgKey::ItemsCount`] for `lang` with `{count}` substituted.
pub fn format_items_count(lang: &str, count: usize) -> String {
    t_for(lang, MsgKey::ItemsCount).replace("{count}", &count.to_string())
}

/// Return `true` when `lang` (after BCP-47 resolution) uses a right-to-left script.
pub fn is_rtl(lang: &str) -> bool {
    locales::resolve_locale(lang).rtl
}

/// Return `true` when the currently active cached locale uses a right-to-left script.
pub fn is_active_rtl() -> bool {
    LOCALES[active_index()].rtl
}

/// Return the canonical BCP-47 code of the active cached locale (lock-free fast path).
#[inline]
pub fn current_locale() -> &'static str {
    LOCALES[active_index()].code
}

/// Return the canonical BCP-47 code of the active cached locale.
pub fn active_locale() -> String {
    current_locale().to_string()
}

/// Return the [`LocaleMeta`] of the active cached locale.
pub fn active_locale_meta() -> &'static LocaleMeta {
    &LOCALES[active_index()]
}

/// Switch the in-memory cached active locale to `code` (validating against the
/// 111 supported locales and rejecting `ru*` or unknown codes).
pub fn set_active_locale(code: &str) -> Result<(), String> {
    let meta = locales::try_resolve_locale(code)
        .ok_or_else(|| format!("unsupported locale: {code:?}"))?;
    let idx = locales::locale_index(meta.code)
        .ok_or_else(|| format!("missing index for locale: {}", meta.code))?;
    let _guard = LOCALE_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ACTIVE_LOCALE_IDX.store(idx, Ordering::Release);
    Ok(())
}

/// Switch the active locale in memory AND persist it to [`locale_file`].
pub fn persist_active_locale(code: &str) -> Result<(), String> {
    let meta = locales::try_resolve_locale(code)
        .ok_or_else(|| format!("unsupported locale: {code:?}"))?;
    save_locale_to(&locale_file(), meta.code)?;
    set_active_locale(meta.code)
}

/// Reload the active cached locale from [`locale_file`] or [`detect_system_locale`].
pub fn reload_active_locale() -> String {
    let _guard = LOCALE_INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let idx = load_initial_locale_index();
    ACTIVE_LOCALE_IDX.store(idx, Ordering::Release);
    LOCALES[idx].code.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    pub(super) static ACTIVE_TEST_MUTEX: Mutex<()> = Mutex::new(());

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "nfua-i18n-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_locales_count_is_exact_111_and_unique() {
        assert_eq!(LOCALES.len(), 111, "expected exactly 111 supported locales");

        let mut codes = HashSet::new();
        let mut posix_set = HashSet::new();
        for meta in LOCALES {
            assert!(!meta.code.is_empty());
            assert!(!meta.native_name.trim().is_empty());
            assert!(!meta.english_name.trim().is_empty());
            assert!(!meta.font_family_hint.trim().is_empty());
            assert!(!meta.posix_locale.trim().is_empty());
            assert!(
                codes.insert(meta.code),
                "duplicate locale code: {}",
                meta.code
            );
            assert!(
                posix_set.insert(meta.posix_locale),
                "duplicate posix_locale: {}",
                meta.posix_locale
            );
        }

        let original_50 = [
            "en", "uk", "de", "fr", "es", "pl", "ja", "ko", "zh-Hant", "zh-Hans", "ar", "he", "tr",
            "it", "pt-BR", "pt", "nl", "sv", "no", "da", "fi", "cs", "sk", "hu", "ro", "bg", "hr",
            "sr-Latn", "sl", "lt", "lv", "et", "el", "vi", "th", "id", "ms", "tl", "hi", "bn",
            "ta", "ur", "fa", "ka", "hy", "az", "kk", "uz", "ca", "eu",
        ];
        assert_eq!(original_50.len(), 50);
        let actual_first_50: Vec<&str> = LOCALES[..50].iter().map(|m| m.code).collect();
        assert_eq!(
            actual_first_50, original_50,
            "first 50 locales must remain untouched in order"
        );

        let expected = [
            "en", "uk", "de", "fr", "es", "pl", "ja", "ko", "zh-Hant", "zh-Hans", "ar", "he", "tr",
            "it", "pt-BR", "pt", "nl", "sv", "no", "da", "fi", "cs", "sk", "hu", "ro", "bg", "hr",
            "sr-Latn", "sl", "lt", "lv", "et", "el", "vi", "th", "id", "ms", "tl", "hi", "bn",
            "ta", "ur", "fa", "ka", "hy", "az", "kk", "uz", "ca", "eu", "is", "ga", "cy", "gd",
            "gl", "sq", "bs", "mk", "mt", "lb", "fo", "fy", "br", "oc", "co", "af", "sw", "am",
            "zu", "xh", "yo", "ig", "ha", "so", "rw", "mg", "ne", "si", "my", "km", "lo", "mn",
            "ps", "ku", "ckb", "sd", "tk", "ky", "tg", "pa", "gu", "mr", "te", "kn", "ml", "or",
            "jv", "su", "mi", "eo", "bo", "as", "ceb", "haw", "sm", "sn", "ny", "st", "ti", "om",
            "qu",
        ];
        assert_eq!(expected.len(), 111);
        for code in expected {
            assert!(
                find_locale(code).is_some(),
                "missing expected locale code: {code}"
            );
        }
    }

    #[test]
    fn test_no_russian_anywhere_in_locales_or_catalog() {
        for meta in LOCALES {
            let lower_code = meta.code.to_ascii_lowercase();
            assert!(
                !lower_code.starts_with("ru"),
                "locale code must not start with 'ru': {}",
                meta.code
            );
            assert!(
                !meta.english_name.to_ascii_lowercase().contains("russian"),
                "english_name must not mention Russian: {}",
                meta.english_name
            );
            assert!(
                !meta.native_name.to_lowercase().contains("рус"),
                "native_name must not be Russian: {}",
                meta.native_name
            );
            assert!(
                !meta.posix_locale.to_ascii_lowercase().starts_with("ru"),
                "posix_locale must not start with 'ru': {}",
                meta.posix_locale
            );

            for &key in MsgKey::ALL {
                let text = t_for(meta.code, key);
                let lower = text.to_lowercase();
                assert!(
                    !lower.contains("рус") && !lower.contains("russian") && !lower.contains("росс"),
                    "Russian text found in ({}, {:?}): {text}",
                    meta.code,
                    key
                );
            }
        }

        for blocked in [
            "ru",
            "RU",
            "ru-RU",
            "ru_RU",
            "ru_RU.UTF-8",
            "ru_UA.UTF-8",
            "rus",
            "ru-Latn",
        ] {
            assert!(
                is_blocked_locale_tag(blocked),
                "expected blocked tag for {blocked}"
            );
            assert!(
                try_resolve_locale(blocked).is_none(),
                "blocked tag {blocked} must not resolve"
            );
            assert_eq!(resolve_locale(blocked).code, "en");
            for &key in MsgKey::ALL {
                assert_eq!(t_for(blocked, key), t_for("en", key));
            }
        }
    }

    #[test]
    fn test_all_111_locales_resolve_all_keys_non_empty() {
        assert_eq!(MsgKey::ALL.len(), MsgKey::COUNT);
        let mut names = HashSet::new();
        for (idx, &key) in MsgKey::ALL.iter().enumerate() {
            assert_eq!(key as usize, idx);
            assert!(names.insert(key.key_name()));
        }

        for meta in LOCALES {
            for &key in MsgKey::ALL {
                let text = t_for(meta.code, key);
                assert!(
                    !text.trim().is_empty(),
                    "empty translation for ({}, {:?})",
                    meta.code,
                    key
                );
            }
            assert!(
                t_for(meta.code, MsgKey::ItemsCount).contains("{count}"),
                "ItemsCount for {} must preserve {{count}} placeholder",
                meta.code
            );
            assert!(
                t_for(meta.code, MsgKey::WelcomeToNfua).contains("NFUA OS"),
                "WelcomeToNfua for {} must mention NFUA OS",
                meta.code
            );
            assert!(
                t_for(meta.code, MsgKey::InstallNfua).contains("NFUA OS"),
                "InstallNfua for {} must mention NFUA OS",
                meta.code
            );

            if meta.code != "en" {
                assert_ne!(
                    t_for(meta.code, MsgKey::WelcomeToNfua),
                    t_for("en", MsgKey::WelcomeToNfua),
                    "{} WelcomeToNfua should be translated",
                    meta.code
                );
                assert_ne!(
                    t_for(meta.code, MsgKey::Settings),
                    t_for("en", MsgKey::Settings),
                    "{} Settings should be translated",
                    meta.code
                );
                assert_ne!(
                    t_for(meta.code, MsgKey::Language),
                    t_for("en", MsgKey::Language),
                    "{} Language should be translated",
                    meta.code
                );
            }
        }

        // Flagship locales must provide distinct native translations (not bare English fallback).
        let flagship = [
            "uk", "de", "fr", "es", "pl", "it", "pt-BR", "pt", "nl", "ja", "ko", "zh-Hans",
            "zh-Hant", "tr", "cs", "sv", "no", "da", "fi", "hu", "ro", "el", "vi", "id", "ar",
            "he", "hi",
        ];
        for code in flagship {
            assert_ne!(
                t_for(code, MsgKey::Settings),
                t_for("en", MsgKey::Settings),
                "{code} Settings should be translated"
            );
            assert_ne!(
                t_for(code, MsgKey::WelcomeToNfua),
                t_for("en", MsgKey::WelcomeToNfua),
                "{code} WelcomeToNfua should be translated"
            );
            assert_ne!(
                t_for(code, MsgKey::ShutDown),
                t_for("en", MsgKey::ShutDown),
                "{code} ShutDown should be translated"
            );
        }
    }

    #[test]
    fn test_ukrainian_translations_accuracy() {
        assert_eq!(t_for("uk", MsgKey::Ok), "Гаразд");
        assert_eq!(t_for("uk", MsgKey::Cancel), "Скасувати");
        assert_eq!(t_for("uk", MsgKey::Apply), "Застосувати");
        assert_eq!(t_for("uk", MsgKey::Close), "Закрити");
        assert_eq!(t_for("uk", MsgKey::Save), "Зберегти");
        assert_eq!(t_for("uk", MsgKey::Delete), "Видалити");
        assert_eq!(t_for("uk", MsgKey::Search), "Пошук");
        assert_eq!(t_for("uk", MsgKey::NewFolder), "Нова тека");
        assert_eq!(t_for("uk", MsgKey::TaskManager), "Диспетчер завдань");
        assert_eq!(t_for("uk", MsgKey::Settings), "Параметри");
        assert_eq!(t_for("uk", MsgKey::Files), "Файли");
        assert_eq!(t_for("uk", MsgKey::Restart), "Перезапуск");
        assert_eq!(t_for("uk", MsgKey::ShutDown), "Вимкнути");
        assert_eq!(t_for("uk", MsgKey::Trash), "Кошик");
        assert_eq!(t_for("uk", MsgKey::ThisComputer), "Цей комп'ютер");
        assert_eq!(
            t_for("uk", MsgKey::WelcomeToNfua),
            "Ласкаво просимо до NFUA OS"
        );
        assert_eq!(t_for("uk", MsgKey::InstallNfua), "Установити NFUA OS");
        assert_eq!(
            t_for("uk", MsgKey::TryLive),
            "Спробувати без установлення"
        );
        assert_eq!(format_items_count("uk-UA", 12), "12 елементів");

        // Ensure zero non-Ukrainian Cyrillic letters ('ы', 'э', 'ё', 'ъ') in Ukrainian catalog.
        let forbidden = ['ы', 'э', 'ё', 'ъ', 'Ы', 'Э', 'Ё', 'Ъ'];
        for &key in MsgKey::ALL {
            let s = t_for("uk", key);
            assert!(
                !s.chars().any(|c| forbidden.contains(&c)),
                "unexpected non-Ukrainian Cyrillic character in {:?}: {s}",
                key
            );
        }
    }

    #[test]
    fn test_rtl_flags_accurate() {
        let rtl_codes: Vec<&str> = LOCALES
            .iter()
            .filter(|m| m.rtl)
            .map(|m| m.code)
            .collect();
        assert_eq!(
            rtl_codes,
            vec!["ar", "he", "ur", "fa", "ps", "ckb", "sd"]
        );

        for rtl_tag in [
            "ar",
            "ar-SA",
            "ar_EG.UTF-8",
            "he",
            "he-IL",
            "iw-IL",
            "fa",
            "ur",
            "ps",
            "ps-AF",
            "ckb",
            "ckb_IQ.UTF-8",
            "ku-Arab",
            "ku-IQ",
            "sd",
            "sd_PK.UTF-8",
        ] {
            assert!(is_rtl(rtl_tag), "expected RTL for {rtl_tag}");
        }
        for ltr_tag in [
            "en",
            "uk",
            "uk-UA",
            "ja",
            "ko",
            "zh-Hans",
            "zh-Hant",
            "hi",
            "ku",
            "mk",
            "mn",
            "bo",
            "ti",
            "am",
            "ru",
            "unknown",
        ] {
            assert!(!is_rtl(ltr_tag), "expected LTR for {ltr_tag}");
        }
    }

    #[test]
    fn test_bcp47_normalization_and_fallbacks() {
        assert_eq!(resolve_locale("uk-UA").code, "uk");
        assert_eq!(resolve_locale("uk_UA.UTF-8").code, "uk");
        assert_eq!(resolve_locale("pt-PT").code, "pt");
        assert_eq!(resolve_locale("pt-BR").code, "pt-BR");
        assert_eq!(resolve_locale("pt_BR.UTF-8").code, "pt-BR");
        assert_eq!(resolve_locale("zh-TW").code, "zh-Hant");
        assert_eq!(resolve_locale("zh_HK.UTF-8").code, "zh-Hant");
        assert_eq!(resolve_locale("zh-CN").code, "zh-Hans");
        assert_eq!(resolve_locale("zh").code, "zh-Hans");
        assert_eq!(resolve_locale("nb_NO.UTF-8").code, "no");
        assert_eq!(resolve_locale("nn-NO").code, "no");
        assert_eq!(resolve_locale("sr_RS@latin").code, "sr-Latn");
        assert_eq!(resolve_locale("sr-RS").code, "sr-Latn");
        assert_eq!(resolve_locale("fil-PH").code, "tl");
        assert_eq!(resolve_locale("iw-IL").code, "he");
        assert_eq!(resolve_locale("in-ID").code, "id");
        assert_eq!(resolve_locale("jw-ID").code, "jv");
        assert_eq!(resolve_locale("ku-Arab").code, "ckb");
        assert_eq!(resolve_locale("kmr-TR").code, "ku");
        assert_eq!(resolve_locale("nya-MW").code, "ny");
        assert_eq!(resolve_locale("ckb_IQ.UTF-8").code, "ckb");
        assert_eq!(resolve_locale("bo_CN.UTF-8").code, "bo");
        assert_eq!(resolve_locale("eo_US.UTF-8").code, "eo");
        assert_eq!(resolve_locale("mi-NZ").code, "mi");
        assert_eq!(resolve_locale("haw-US").code, "haw");
        assert_eq!(resolve_locale("en-GB").code, "en");
        assert_eq!(resolve_locale("de-AT").code, "de");
        assert_eq!(resolve_locale("unknown-XX").code, "en");
        assert_eq!(resolve_locale("").code, "en");
        assert_eq!(resolve_locale("C.UTF-8").code, "en");
        assert_eq!(resolve_locale("POSIX").code, "en");

        assert_eq!(t_for("uk-UA", MsgKey::Settings), "Параметри");
        assert_eq!(t_for("pt-PT", MsgKey::Settings), "Definições");
        assert_eq!(t_for("pt-BR", MsgKey::Settings), "Configurações");
        assert_eq!(t_for("is-IS", MsgKey::Settings), "Stillingar");
        assert_eq!(t_for("bo-CN", MsgKey::Settings), "སྒྲིག་འགོད");
        assert_eq!(t_for("unknown", MsgKey::Settings), "Settings");
    }

    #[test]
    fn test_locale_persistence_roundtrip_in_temp_dir() {
        let dir = make_temp_dir("persist");
        let cfg = dir.join("nfua").join("locale.json");

        assert_eq!(load_locale_from(&cfg), None);

        save_locale_to(&cfg, "uk-UA").expect("save uk-UA");
        assert_eq!(load_locale_from(&cfg), Some("uk".to_string()));

        save_locale_to(&cfg, "pt-BR").expect("save pt-BR");
        assert_eq!(load_locale_from(&cfg), Some("pt-BR".to_string()));

        // Invalid or blocked locale writes must fail without overwriting valid config.
        assert!(save_locale_to(&cfg, "ru").is_err());
        assert!(save_locale_to(&cfg, "ru_RU.UTF-8").is_err());
        assert!(save_locale_to(&cfg, "xx-NONE").is_err());
        assert_eq!(load_locale_from(&cfg), Some("pt-BR".to_string()));

        // Corrupted or blocked on-disk content must safely return None.
        let bad = dir.join("bad.json");
        fs::write(&bad, "{not-valid-json").unwrap();
        assert_eq!(load_locale_from(&bad), None);

        let blocked = dir.join("blocked.json");
        fs::write(&blocked, "{\"locale\":\"ru_RU.UTF-8\"}\n").unwrap();
        assert_eq!(load_locale_from(&blocked), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_detect_system_locale_priority_and_ru_filtering() {
        assert_eq!(
            detect_system_locale_from(Some("uk-UA"), Some("de_DE.UTF-8"), Some("fr_FR.UTF-8")),
            "uk"
        );
        assert_eq!(
            detect_system_locale_from(None, Some("zh_TW.UTF-8"), Some("en_US.UTF-8")),
            "zh-Hant"
        );
        assert_eq!(
            detect_system_locale_from(None, Some("C.UTF-8"), Some("pl_PL.UTF-8")),
            "pl"
        );
        assert_eq!(
            detect_system_locale_from(Some("ru_RU.UTF-8"), Some("ru"), Some("uk_UA.UTF-8")),
            "uk"
        );
        assert_eq!(
            detect_system_locale_from(Some("ru_RU.UTF-8"), None, Some("ru")),
            "en"
        );
        assert_eq!(
            detect_system_locale_from(None, Some("POSIX"), Some("unknown_XX")),
            "en"
        );
        assert_eq!(detect_system_locale_from(None, None, None), "en");
    }

    #[test]
    fn test_active_locale_and_fast_path_t() {
        let _guard = ACTIVE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let prev = active_locale();

        set_active_locale("uk-UA").expect("set uk");
        assert_eq!(active_locale(), "uk");
        assert_eq!(current_locale(), "uk");
        assert_eq!(t(MsgKey::Ok), "Гаразд");
        assert_eq!(t(MsgKey::Restart), "Перезапуск");
        assert_eq!(tr("Navigation pane"), "Панель навігації");
        assert_eq!(tr("Find a setting"), "Знайти параметр");
        assert_eq!(tr_dyn("Device Manager").as_ref(), "Диспетчер пристроїв");
        assert!(!is_active_rtl());

        set_active_locale("de").expect("set de");
        assert_eq!(current_locale(), "de");
        assert_eq!(tr("Navigation pane"), "Navigationsbereich");

        set_active_locale("ar").expect("set ar");
        assert_eq!(active_locale(), "ar");
        assert_eq!(active_locale_meta().font_family_hint, "Noto Sans Arabic");
        assert!(is_active_rtl());

        assert!(set_active_locale("ru").is_err());
        assert!(set_active_locale("xx-YY").is_err());
        assert_eq!(active_locale(), "ar");

        set_active_locale(&prev).expect("restore previous locale");
    }
}
