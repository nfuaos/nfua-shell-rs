//! Disk Cleanup texts the shared catalog does not have, in Ukrainian: mostly the reasons App
//! Installer's helper gives when old kernels cannot be removed.
//!
//! For `uk` the tables below come first; every other locale goes through the shared catalog
//! (English when it has no entry).

use std::borrow::Cow;

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    (
        "a restore is waiting for the next restart; old kernels are removed after it",
        "Чекає відновлення; старі ядра буде видалено після перезапуску",
    ),
    ("another package manager is running", "Працює інший менеджер пакетів"),
    (
        "finish the interrupted install first (some packages are half set up)",
        "Спочатку завершіть перерване встановлення пакетів",
    ),
    (
        "there is no other kernel that can start this computer; nothing is removed",
        "Немає іншого ядра, з яким цей ПК запуститься; нічого не видаляється",
    ),
    (
        "the running kernel could not be told; nothing is removed",
        "Не вдалося визначити запущене ядро; нічого не видаляється",
    ),
    ("no NFUA or generic kernel package was found", "Не знайдено жодного пакета ядра NFUA або generic"),
    ("the removal list did not settle", "Не вдалося остаточно скласти список для видалення"),
    ("old kernels cannot be removed now", "Старі ядра зараз не можна видалити"),
];

/// Sentences with one changing part, `{}` in both languages.
pub const UK_TEMPLATES: &[(&str, &str)] = &[
    ("{} is open. Close it to clean its cache.", "Програму {} відкрито. Закрийте її, щоб очистити кеш."),
    ("removing these kernels would also remove: {}", "Видалення цих ядер також видалить: {}"),
    ("removing these kernels would install or change {}", "Видалення цих ядер встановило б або змінило б {}"),
    ("the kernel packages could not be read: {}", "Не вдалося прочитати пакети ядер: {}"),
    ("The request was not accepted: {}", "Запит не прийнято: {}"),
    ("The clean-up did not finish: {}", "Очищення не завершено: {}"),
];

/// Translate a reason or message for `locale`.
pub fn tr_dyn_locale<'a>(locale: &str, en: &'a str) -> Cow<'a, str> {
    if i18n::resolve_locale(locale).code == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return Cow::Borrowed(uk);
        }
        for (en_t, uk_t) in UK_TEMPLATES {
            let (head, tail) = en_t.split_once("{}").unwrap_or((en_t, ""));
            if en.len() > head.len() + tail.len() && en.starts_with(head) && en.ends_with(tail) {
                // The changing part may itself be a known reason ("did not finish: <why>").
                let part = tr_dyn_locale(locale, &en[head.len()..en.len() - tail.len()]);
                return Cow::Owned(uk_t.replacen("{}", &part, 1));
            }
        }
    }
    i18n::tr_dyn_locale(locale, en)
}

/// Translate a reason or message for the active locale.
pub fn tr_dyn(en: &str) -> Cow<'_, str> {
    tr_dyn_locale(i18n::current_locale(), en)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_string_has_a_real_ukrainian_text() {
        let mut seen = std::collections::HashSet::new();
        for (en, uk) in UK.iter().chain(UK_TEMPLATES) {
            assert!(seen.insert(*en), "duplicate {en}");
            assert_ne!(en, uk, "{en} is not translated");
            // Letters that exist in Russian but never in Ukrainian.
            assert!(!uk.chars().any(|c| "ыэёъЫЭЁЪ".contains(c)), "{uk}");
        }
        for (en, uk) in UK_TEMPLATES {
            assert_eq!(en.matches("{}").count(), 1, "{en}");
            assert_eq!(uk.matches("{}").count(), 1, "{uk}");
        }
    }

    #[test]
    fn helper_reasons_and_templates_translate() {
        assert_eq!(
            tr_dyn_locale("uk", "another package manager is running"),
            "Працює інший менеджер пакетів"
        );
        assert_eq!(
            tr_dyn_locale("uk_UA.UTF-8", "removing these kernels would also remove: a, b"),
            "Видалення цих ядер також видалить: a, b"
        );
        assert_eq!(
            tr_dyn_locale("uk", "Firefox is open. Close it to clean its cache."),
            "Програму Firefox відкрито. Закрийте її, щоб очистити кеш."
        );
        // English and the catalog stay as they were.
        assert_eq!(tr_dyn_locale("en", "another package manager is running"), "another package manager is running");
        assert_eq!(tr_dyn_locale("uk", "snap is not installed"), i18n::tr_locale("uk", "snap is not installed"));
        assert_eq!(
            tr_dyn_locale("uk", "The clean-up did not finish: another package manager is running"),
            "Очищення не завершено: Працює інший менеджер пакетів"
        );
        // A template with nothing in the gap is not a match.
        assert_eq!(tr_dyn_locale("uk", " is open. Close it to clean its cache."), " is open. Close it to clean its cache.");
    }

    /// A refused kernel clean-up shows its reason on one line of the category row. In the default
    /// 700 px window every Ukrainian reason fits that line at every scale, as the English does.
    #[test]
    fn kernel_reasons_fit_the_row_in_the_default_window() {
        use crate::ui::{s, FONT_SMALL_LPX};
        use nfua_common_rs::text::{FontRole, TextEngine};
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts available: skipped");
            return;
        };
        for sc in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            for loc in ["en", "uk"] {
                // Same geometry as a category card in `render`: 700 px window, 16 px margins, a
                // scroll bar, icon well, toggle and the size pill of a refused kernel row.
                let size_str = if loc == "en" {
                    format!("{} avail", crate::fmt_size::fmt_size(0))
                } else {
                    format!(
                        "{} · {}",
                        crate::fmt_size::fmt_size(0),
                        i18n::tr_locale(loc, "Available").to_lowercase()
                    )
                };
                let cards_w = s(700.0, sc) - s(16.0, sc) * 2 - s(10.0, sc) - s(8.0, sc);
                let tog_x = cards_w - s(14.0, sc) - s(40.0, sc);
                let sz_w = (text.measure_width(&size_str, FONT_SMALL_LPX, sc, FontRole::UiBold) + s(18.0, sc))
                    .max(s(62.0, sc));
                let mid_right = tog_x - s(10.0, sc) - sz_w - s(10.0, sc);
                let mid_w = mid_right - (s(13.0, sc) + s(36.0, sc) + s(12.0, sc));
                for (en, _) in UK {
                    let shown = tr_dyn_locale(loc, en);
                    let w = text.measure_width(&shown, FONT_SMALL_LPX, sc, FontRole::UiRegular);
                    assert!(w <= mid_w, "{loc} @{sc}: {shown:?} is {w} px, row has {mid_w}");
                }
            }
        }
    }

    #[test]
    fn every_tr_call_in_the_sources_is_in_the_table() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("tr(\"") {
                // `tr(` must not be the end of a longer name.
                let prev = rest[..i].chars().last();
                rest = &rest[i + 4..];
                if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let Some(end) = rest.find("\")") else { break };
                let lit = &rest[..end];
                if !lit.contains('\\') && tr_dyn_locale("uk", lit) == lit {
                    missing.push(format!("{}: {lit}", e.file_name().to_string_lossy()));
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }
}
