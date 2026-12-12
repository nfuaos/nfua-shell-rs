//! App-local Ukrainian strings for the presets wheel, its configurator and the state model.
//!
//! The shared catalog (`nfua_common_rs::i18n`) is mirrored into the external `.nfualang` packs,
//! so new rows there would force every pack to be rebuilt. Strings that only this app shows live
//! here instead: Ukrainian comes from [`UK`], every other language falls back to the shared
//! catalog (`i18n::tr`, which returns the English text when no entry exists). Templates use
//! `{name}`-style placeholders that callers fill with [`fill`].

use std::borrow::Cow;

use nfua_common_rs::i18n;

/// `(English, Ukrainian)` rows, sorted by the English key (checked by a unit test).
pub const UK: &[(&str, &str)] = &[
    // Tile brush "base" (the shared catalog's «Базова (Base)» is for other apps).
    ("Base", "Основний"),
    (
        "Not deleted: {n} rule(s) use this pattern; change them first.",
        "Не видалено: правил із цим шаблоном — {n}. Спершу змініть їх.",
    ),
    ("Preset", "Набір"),
    ("Reset all presets to defaults?", "Скинути всі набори до типових?"),
    (
        "This removes the selected preset from the wheel.",
        "Вибраний набір буде прибрано з колеса.",
    ),
    (
        "Your current wheel presets will be replaced with the default set until you save or close without saving.",
        "Поточні набори колеса буде замінено типовими. Збережіть, щоб залишити зміну, або закрийте без збереження, щоб її скасувати.",
    ),
    (
        "a lock on the presets state file is held by another process: try again",
        "файл стану наборів заблоковано іншим процесом: спробуйте ще раз",
    ),
    ("between {min} and {max} presets", "від {min} до {max} наборів"),
    (
        "no compositor control for this window manager",
        "цей менеджер вікон не керує композитором",
    ),
    (
        "preset {name}: icon_file must be a path or null",
        "набір «{name}»: icon_file має бути шляхом або null",
    ),
    ("preset {n} is not an object", "набір {n} не є об’єктом"),
    ("preset {n}: a name of 1 to 32 characters", "набір {n}: назва від 1 до 32 символів"),
    (
        "skipped: the current value could not be read, so it could not be put back",
        "пропущено: поточне значення не вдалося прочитати, тож його не можна було б повернути",
    ),
    (
        "the presets state file was damaged and was set aside as {file}: nothing was changed",
        "файл стану наборів пошкоджено, його відкладено як {file}: нічого не змінено",
    ),
    ("two presets are called {name}", "два набори мають назву «{name}»"),
];

fn lookup_uk(en: &str) -> Option<&'static str> {
    UK.binary_search_by(|(k, _)| (*k).cmp(en)).ok().map(|i| UK[i].1)
}

/// Same as [`t`] but as a plain `&'static str` (for APIs taking `&str`).
pub fn ts(en: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        if let Some(uk) = lookup_uk(en) {
            return uk;
        }
    }
    i18n::tr(en)
}

/// Translate `en` for the active locale (app-local Ukrainian first, then the shared catalog).
pub fn t(en: &'static str) -> Cow<'static, str> {
    Cow::Borrowed(ts(en))
}

/// Translate a `{placeholder}` template and fill it with `(name, value)` pairs.
pub fn fill(en: &'static str, args: &[(&str, &str)]) -> String {
    let mut s = ts(en).to_owned();
    for (k, v) in args {
        s = s.replace(&format!("{{{k}}}"), v);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uk_table_is_sorted_unique_and_placeholders_match() {
        for w in UK.windows(2) {
            assert!(w[0].0 < w[1].0, "UK table not sorted/unique at {:?}", w[1].0);
        }
        let ph = |s: &str| {
            let mut v: Vec<String> = s
                .split('{')
                .skip(1)
                .filter_map(|p| p.split_once('}').map(|(a, _)| a.to_string()))
                .collect();
            v.sort();
            v
        };
        for (en, uk) in UK {
            assert!(!en.is_empty() && !uk.is_empty());
            assert_eq!(ph(en), ph(uk), "placeholders differ for {en:?}");
            for ch in ['ы', 'э', 'ё', 'ъ', 'Ы', 'Э', 'Ё', 'Ъ'] {
                assert!(!uk.contains(ch), "non-Ukrainian letter in {uk:?}");
            }
        }
    }

    #[test]
    fn lookup_finds_rows_from_every_block() {
        assert_eq!(lookup_uk("Reset all presets to defaults?"), Some("Скинути всі набори до типових?"));
        assert_eq!(lookup_uk("two presets are called {name}"), Some("два набори мають назву «{name}»"));
        assert_eq!(lookup_uk("not a row"), None);
    }

    #[test]
    fn t_falls_back_to_english_outside_uk() {
        let _g = crate::test_locale_guard("en");
        assert_eq!(t("two presets are called {name}"), "two presets are called {name}");
        assert_eq!(ts("Preset"), "Preset");
        assert_eq!(fill("between {min} and {max} presets", &[("min", "2"), ("max", "6")]), "between 2 and 6 presets");
        drop(_g);
        let _g = crate::test_locale_guard("uk");
        assert_eq!(fill("two presets are called {name}", &[("name", "A")]), "два набори мають назву «A»");
        assert_eq!(ts("Preset"), "Набір");
    }
}
