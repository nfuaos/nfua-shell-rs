//! English / Ukrainian texts of the window. Card texts come from `nfua_probe_core::strings`.

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    ("Input", "Введення"),
    ("Frames", "Кадри"),
    ("System", "Система"),
    ("NFUA Latency Probe", "NFUA Проба затримок"),
    ("Raw Input · QPC µs", "Raw Input · QPC, мкс"),
    ("Windows · Composited", "Windows · з композитором"),
    ("Windows · Flip Direct", "Windows · Flip напряму"),
    ("Move the mouse in fast circles.", "Рухайте мишею швидкими колами."),
    ("Keep circling faster", "Кружляйте швидше"),
    ("Sustained motion", "Безперервний рух"),
    ("Packets", "Пакети"),
    ("Missing", "Пропущено"),
    ("Overflow", "Переповнення"),
    ("Jitter σ", "Джитер σ"),
    ("Stability", "Стабільність"),
    ("Max interval", "Найдовший інтервал"),
    ("Events per wakeup", "Подій за пробудження"),
    ("Report intervals", "Інтервали звітів"),
    ("Pointers", "Вказівники"),
    ("Auto (first that moves)", "Авто (перший, що рухається)"),
    ("Reset", "Скинути"),
    ("Export proof card", "Експорт картки"),
    ("Validate online", "Підтвердити онлайн"),
    ("Validating…", "Підтвердження…"),
    ("Validated", "Підтверджено"),
    ("copied", "скопійовано"),
    ("Validation failed", "Не вдалося підтвердити"),
    ("missing in", "пропущено з"),
    ("reports", "звітів"),
    ("{0} Hz tier", "рівень {0} Гц"),
    ("Saved", "Збережено"),
    ("Could not save", "Не вдалося зберегти"),
    ("Monitor", "Монітор"),
    ("Adapter", "Адаптер"),
    ("Start proof", "Почати перевірку"),
    ("Esc exits the proof.", "Esc завершує перевірку."),
    ("A borderless fullscreen flip-model swap chain presents every refresh for 10 s.", "Повноекранний ланцюг обміну flip-model показує кожне оновлення 10 с."),
    ("Result", "Результат"),
    ("ZERO SKIP", "БЕЗ ПРОПУСКІВ"),
    ("No proof yet.", "Перевірки ще не було."),
    ("The proof could not run", "Перевірку не вдалося запустити"),
    ("MISS", "ПРОПУСК"),
    ("LATE", "ЗАПІЗНО"),
    ("GAPS", "ПРОГАЛИНИ"),
    ("Measured", "Виміряно"),
    ("Drift σ", "Дрейф σ"),
    ("p99 frame time", "p99 часу кадру"),
    ("Presentation", "Показ"),
    ("Composed by the desktop compositor", "Композиція робочого столу"),
    ("Independent flip", "Незалежний flip"),
    ("OS", "ОС"),
    ("Build", "Збірка"),
    ("Timer resolution", "Роздільність таймера"),
    ("Desktop composition", "Композиція робочого столу"),
    ("on", "увімкнено"),
    ("off", "вимкнено"),
    ("CPU", "ЦП"),
    ("GPU", "ГП"),
    ("Logical cores", "Логічні ядра"),
    ("Power plan", "Схема живлення"),
    ("Display stack", "Графічний стек"),
    ("Mouse accel", "Акселерація миші"),
    ("Accel", "Акселерація"),
    ("current", "поточна"),
    ("finest", "найточніша"),
    ("coarsest", "найгрубша"),
    ("Hz", "Гц"),
    ("s", "с"),
    ("µs", "мкс"),
    ("ms", "мс"),
    (
        "Raw input is read on its own high-priority thread. All packets of one wakeup share its QueryPerformanceCounter receipt stamp: a batch is one interval, never lost reports.",
        "Raw input читає окремий потік із високим пріоритетом. Усі пакети одного пробудження мають одну мітку QueryPerformanceCounter: пачка — це один інтервал, а не втрачені звіти.",
    ),
    ("Incomplete", "Неповна"),
    ("needs 10 s without Esc", "потрібно 10 с без Esc"),
    ("stopped with Esc", "зупинено клавішею Esc"),
    ("the probe was closed", "пробу закрито"),
    ("timed out before 10 s of samples", "час вийшов до 10 с вибірок"),
    ("the display changed size", "змінився розмір екрана"),
    ("the proof window was minimized", "вікно перевірки згорнуто"),
    ("the proof window was hidden (occluded)", "вікно перевірки приховано (перекрито)"),
    ("Unverified: the statistics lost track", "Не підтверджено: статистика втратила відлік"),
    ("in aggregate", "сумарно"),
    ("mode", "режим"),
    ("Validation answer dropped: the numbers changed", "Відповідь відкинуто: числа вже інші"),
    ("browser not opened", "браузер не відкрито"),
    ("Mouse Polling", "Опитування миші"),
    ("Mouse", "Миша"),
    ("Keyboard / Rapid Trigger", "Клавіатура / Rapid Trigger"),
    ("Keyboard", "Клавіатура"),
    ("Frames & Skips", "Кадри й пропуски"),
    ("at least: raw input is stamped on receipt", "щонайменше: raw input позначається при отриманні"),
    ("Roll two keys or mash to start.", "Перекотіть дві клавіші або бийте по клавішах."),
    ("Foreground only", "Лише на передньому плані"),
    ("min", "мін."),
    ("Min event delta", "Мін. інтервал подій"),
    ("Fastest tap", "Найшвидший натиск"),
    ("Mean tap", "Середній натиск"),
    ("Chatter < 5 ms", "Брязкіт < 5 мс"),
    ("Key events", "Події клавіш"),
    ("Taps", "Натиски"),
    ("Keyboard raw input is not available", "Raw input клавіатури недоступний"),
    ("Recent keys", "Останні клавіші"),
    ("same report", "той самий звіт"),
    ("No keys yet.", "Клавіш ще не було."),
    ("tap", "натиск"),
    ("CHATTER", "БРЯЗКІТ"),
    ("suspected", "підозрілих"),
    ("SUSPECTED", "ПІДОЗРА"),
    ("Min receipt delta", "Мін. інтервал отримання"),
    ("delivery cadence on receipt: no USB rate", "ритм доставки за мітками отримання, не частота USB"),
    ("same batch?", "та сама пачка?"),
    ("KEY", "КЛАВ"),
    ("MOD", "МОД"),
    ("FN", "ФН"),
    ("NAV", "НАВ"),
    ("How to test", "Як перевірити"),
    ("Poll rate: roll two keys (or mash). The shortest gap between two reports is one poll period.", "Частота опитування: перекотіть дві клавіші (або бийте по клавішах). Найкоротший проміжок між двома звітами — один період опитування."),
    ("Rapid Trigger: tap one key as fast as you can. The fastest press → release is the switch's reset speed.", "Rapid Trigger: натискайте одну клавішу якомога швидше. Найшвидше натискання → відпускання — це швидкість скидання перемикача."),
    ("Chatter: a re-press or a tap under 5 ms on one key is switch bounce.", "Брязкіт: повторне натискання чи натиск, коротший за 5 мс, на одній клавіші — це дрижання контактів."),
    ("Only timings and a key class (KEY, MOD, FN, NAV) are kept, and only while this tab has the focus. No key is ever recorded or exported.", "Зберігаються лише час і клас клавіші (КЛАВ, МОД, ФН, НАВ), і лише поки ця вкладка у фокусі. Жодна клавіша не записується й не експортується."),
    ("Skipped VBlanks", "Пропущені VBlank"),
    ("Longest stall", "Найдовша затримка"),
    ("1 % worst interval", "1 % найгірших"),
];

/// Ukrainian for `ui_lang` = `GetUserDefaultUILanguage()` with primary language 0x22.
pub fn lang_of(ui_lang: u16) -> &'static str {
    if ui_lang & 0x3ff == 0x22 {
        "uk"
    } else {
        "en"
    }
}

pub fn tr(lang: &str, en: &'static str) -> &'static str {
    if lang == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    en
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUSSIAN_ONLY: [char; 8] = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];

    #[test]
    fn every_ui_string_has_real_ukrainian() {
        for (en, uk) in UK {
            assert_ne!(en, uk, "{en}");
            assert!(!uk.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{uk}");
        }
        assert_eq!(lang_of(0x0422), "uk");
        assert_eq!(lang_of(0x0409), "en");
        assert_eq!(tr("uk", "Validate online"), "Підтвердити онлайн");
        assert_eq!(tr("en", "Validate online"), "Validate online");
    }

    #[test]
    fn every_tr_call_in_the_sources_is_in_the_table() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            assert!(!text.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{}", e.path().display());
            let mut rest = text.as_str();
            while let Some(i) = rest.find("t(\"") {
                let prev = rest[..i].chars().last();
                rest = &rest[i + 3..];
                if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let Some(end) = rest.find("\")") else { break };
                let lit = &rest[..end];
                if !lit.contains('\\') && !UK.iter().any(|(e, _)| *e == lit) {
                    missing.push(lit.to_string());
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:?}");
    }
}
