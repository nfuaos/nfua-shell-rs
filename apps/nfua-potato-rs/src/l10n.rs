//! App-local EN/УКР strings for `nfua-potato`.
//!
//! Ukrainian lives here (not in the shared phrase catalog) so no `.nfualang` pack has to change.
//! Any other locale falls back to the shared catalog, then to English.

use nfua_common_rs::i18n;

/// `(English, Ukrainian)` pairs. Keys are the exact English strings used in the code.
const UK: &[(&str, &str)] = &[
    // Window / header
    ("Potato Mode", "Режим «Картопля»"),
    ("POTATO MODE", "РЕЖИМ «КАРТОПЛЯ»"),
    ("ON", "УВІМКНЕНО"),
    ("OFF", "ВИМКНЕНО"),
    ("Refresh", "Оновити"),
    ("Thaw All", "Розморозити все"),
    // Main button
    ("UNFREEZE & RESTORE", "РОЗМОРОЗИТИ Й ВІДНОВИТИ"),
    ("Instant resume · nothing is lost", "Миттєве відновлення · нічого не втрачається"),
    ("FREEZE BACKGROUND APPS", "ЗАМОРОЗИТИ ФОНОВІ ПРОГРАМИ"),
    ("Benchmark silence · 0% background CPU/GPU", "Тиша для тестів · 0% фонового ЦП/ГП"),
    // Cards
    ("USED RAM", "ЗАЙНЯТО ОЗП"),
    ("AVAILABLE", "ДОСТУПНО"),
    ("FROZEN", "ЗАМОРОЖЕНО"),
    ("TO FREEZE", "ДО ЗАМОРОЖЕННЯ"),
    ("DESKTOP", "СТІЛЬНИЦЯ"),
    ("{n} GB", "{n} ГБ"),
    ("{n} MB", "{n} МБ"),
    ("was {x}", "було {x}"),
    ("of {x}", "із {x}"),
    ("cache −{n} MB", "кеш −{n} МБ"),
    ("cache {x}", "кеш {x}"),
    ("{n} PIDs", "{n} PID"),
    ("{n} GPU apps", "{n} з ГП"),
    ("{n} GPU · {x}", "{n} з ГП · {x}"),
    ("ready ({x})", "готово ({x})"),
    ("Black", "Чорні"),
    ("Normal", "Звичайна"),
    ("Game Mode on", "Ігровий режим увімк."),
    ("desktop stripped", "стільницю спрощено"),
    ("standby", "очікування"),
    // Options
    ("Freeze background apps (instant resume)", "Заморозити фонові програми (миттєве відновлення)"),
    ("Black wallpaper and hidden desktop icons", "Чорні шпалери й приховані значки стільниці"),
    ("Turn on Game Mode (CPU core isolation)", "Увімкнути ігровий режим (ізоляція ядер ЦП)"),
    ("Drop RAM caches (low-RAM PCs only, off for tests)", "Скинути кеш ОЗП (лише для слабких ПК, не для тестів)"),
    ("Close background windows (unsaved work may be lost)", "Закрити фонові вікна (незбережене може зникнути)"),
    // List
    ("APP (click to toggle)", "ПРОГРАМА (клацніть, щоб змінити)"),
    ("PIDS", "PID"),
    ("RAM", "ОЗП"),
    ("STATUS", "СТАН"),
    ("Frozen", "Заморожено"),
    ("Freeze", "Заморозити"),
    ("Kept", "Залишено"),
    ("System", "Система"),
    ("GPU", "ГП"),
    // Footer / banners
    (
        "Potato Mode is on. Press {btn} or run nfua-potato --off.",
        "Режим «Картопля» увімкнено. Натисніть «{btn}» або виконайте nfua-potato --off.",
    ),
    (
        "System, audio, Steam and games keep running. Apps started later run free. Click a row to keep an app.",
        "Система, звук, Steam та ігри працюють далі. Запущені пізніше програми не заморожуються. Клацніть рядок, щоб залишити програму.",
    ),
    ("Data refreshed", "Дані оновлено"),
    ("Kept running: {key}", "Залишено працювати: {key}"),
    ("Will freeze: {key}", "Буде заморожено: {key}"),
    // Engine summaries & OSD
    (
        "Blocked inside an agent session (run it yourself)",
        "Заблоковано в сеансі агента (запустіть самостійно)",
    ),
    (
        "Potato Mode is already on ({n} processes frozen)",
        "Режим «Картопля» вже увімкнено (заморожено процесів: {n})",
    ),
    ("Could not save the state before changes: {e}", "Не вдалося зберегти стан перед змінами: {e}"),
    (
        "Potato Mode on: {n} processes frozen ({g} GPU apps) · {note}",
        "Режим «Картопля» увімкнено: заморожено процесів: {n} (програм із ГП: {g}) · {note}",
    ),
    ("POTATO MODE ON", "РЕЖИМ «КАРТОПЛЯ» УВІМКНЕНО"),
    ("{n} processes frozen ({g} GPU)", "Заморожено процесів: {n} (з ГП: {g})"),
    ("POTATO MODE OFF", "РЕЖИМ «КАРТОПЛЯ» ВИМКНЕНО"),
    ("{n} processes resumed", "Відновлено процесів: {n}"),
    (
        "Normal desktop restored ({n} processes resumed)",
        "Звичайну стільницю повернуто (відновлено процесів: {n})",
    ),
    ("Thaw complete ({n} processes resumed)", "Розморожено (відновлено процесів: {n})"),
    ("Page cache dropped and memory compacted", "Кеш сторінок скинуто, пам’ять ущільнено"),
    ("Cache drop skipped (needs passwordless sudo)", "Кеш не скинуто (потрібен sudo без пароля)"),
    ("Warm page cache kept (best for benchmarks)", "Теплий кеш сторінок збережено (найкраще для тестів)"),
    (
        "Restored after a restart: desktop and Game Mode are back to normal",
        "Відновлено після перезапуску: стільниця та ігровий режим знову звичайні",
    ),
    ("Nothing to recover", "Нічого відновлювати"),
];

fn lookup_uk(en: &str) -> Option<&'static str> {
    UK.iter().find(|(k, _)| *k == en).map(|(_, v)| *v)
}

fn is_uk(locale: &str) -> bool {
    locale == "uk" || locale.starts_with("uk-") || locale.starts_with("uk_")
}

/// Translate a static English UI string for the active locale.
pub fn t(en: &'static str) -> &'static str {
    if is_uk(i18n::current_locale()) {
        if let Some(u) = lookup_uk(en) {
            return u;
        }
    }
    i18n::tr(en)
}

/// Translate `en`, then replace each `{name}` placeholder.
pub fn tf(en: &'static str, args: &[(&str, &str)]) -> String {
    fill(t(en), args)
}

fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in args {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// Ukrainian text for `en` regardless of the active locale (tests and width checks).
#[cfg(test)]
pub fn uk_of(en: &str) -> &'static str {
    lookup_uk(en).unwrap_or_else(|| panic!("missing Ukrainian for {en:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn keys_are_unique_and_placeholders_match() {
        let mut seen = HashSet::new();
        for (en, uk) in UK {
            assert!(seen.insert(*en), "duplicate key {en:?}");
            assert!(!uk.trim().is_empty(), "empty Ukrainian for {en:?}");
            for ph in ["{n}", "{x}", "{d}", "{g}", "{e}", "{key}", "{note}", "{btn}"] {
                assert_eq!(en.contains(ph), uk.contains(ph), "placeholder {ph} mismatch in {en:?}");
            }
        }
    }

    #[test]
    fn ukrainian_has_no_russian_letters() {
        for (en, uk) in UK {
            for bad in ['ы', 'Ы', 'э', 'Э', 'ъ', 'Ъ', 'ё', 'Ё'] {
                assert!(!uk.contains(bad), "Russian letter {bad} in {en:?} -> {uk:?}");
            }
        }
    }

    /// Every `t("…")` / `tf("…")` literal in the app's sources has a Ukrainian entry.
    #[test]
    fn every_ui_string_in_the_sources_is_translated() {
        let sources = [
            include_str!("ui.rs"),
            include_str!("engine.rs"),
            include_str!("main.rs"),
        ];
        let mut missing = Vec::new();
        let mut found = 0usize;
        for src in sources {
            for marker in ["t(\"", "tf(\"", "uk_of(\""] {
                let mut rest = src;
                while let Some(pos) = rest.find(marker) {
                    let before = rest[..pos].chars().last();
                    rest = &rest[pos + marker.len()..];
                    if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let Some(end) = rest.find('"') else { break };
                    let key = &rest[..end];
                    found += 1;
                    if lookup_uk(key).is_none() {
                        missing.push(key.to_string());
                    }
                }
            }
        }
        assert!(found > 50, "source scan found only {found} strings");
        assert!(missing.is_empty(), "untranslated strings: {missing:?}");
    }

    #[test]
    fn fill_replaces_placeholders() {
        assert_eq!(fill("{n} processes resumed", &[("n", "3")]), "3 processes resumed");
        assert_eq!(fill(uk_of("{n} processes resumed"), &[("n", "3")]), "Відновлено процесів: 3");
    }
}
