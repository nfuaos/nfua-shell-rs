//! English / Ukrainian strings of the HUD settings window.
//!
//! For `uk` the table below is used; other locales go through the shared catalog (English when
//! it has no entry). Key names (`Shift+F12`), `FPS`, `VSync`, codec and file type names stay as
//! they are. Templates use `{0}`, `{1}`, … and keep them in both languages.

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    // Window, header, tabs
    ("NFUA HUD Settings", "Параметри NFUA HUD"),
    ("Layout & Style", "Макет і стиль"),
    ("Metrics", "Показники"),
    ("FPS Cap & Bench", "Ліміт FPS і тест"),
    ("Hotkeys", "Гарячі клавіші"),
    ("Capture", "Захоплення"),
    ("Toggle HUD", "Перемкнути HUD"),
    ("Toggle ({0})", "Перемкнути ({0})"),
    ("Record", "Запис"),
    ("Record ({0})", "Запис ({0})"),
    ("Reset", "Скинути"),
    ("Config: {0}", "Конфігурація: {0}"),
    // Live game summary
    ("Standby — no NFUA_HUD=1 game running", "Очікування — немає гри з NFUA_HUD=1"),
    ("LIVE: {0}", "НАЖИВО: {0}"),
    (" · hidden", " · приховано"),
    (" · Zoom {0}%", " · Масштаб {0}%"),
    (" · +{0} more", " · ще {0}"),
    ("IPC off: cache directory is not private", "IPC вимкнено: каталог кешу не приватний"),
    (
        "{0} runs the v4.0 HUD layer (old IPC) — install the new layer and restart the game",
        "{0} використовує шар HUD v4.0 (старий IPC) — встановіть новий шар і перезапустіть гру",
    ),
    (
        "{0} runs an older HUD layer (no build id) — reinstall the layer and restart the game",
        "{0} використовує старіший шар HUD (без номера збірки) — перевстановіть шар і перезапустіть гру",
    ),
    (
        "{0} runs HUD layer {1} but this app is {2} — reinstall the layer and restart the game",
        "{0} використовує шар HUD {1}, а ця програма — {2}: перевстановіть шар і перезапустіть гру",
    ),
    ("{0} ignored preset \"{1}\" (shows \"{2}\") — outdated layer?", "{0} не застосував пресет «{1}» (показує «{2}») — застарілий шар?"),
    // Status flashes
    ("Save error: {0}", "Помилка збереження: {0}"),
    ("Sync failed: {0}", "Не вдалося синхронізувати: {0}"),
    ("Capture daemon updated live", "Службу захоплення оновлено наживо"),
    ("Saved (applies when the capture daemon starts)", "Збережено (діятиме після запуску служби захоплення)"),
    ("Capture settings not saved: {0}", "Параметри захоплення не збережено: {0}"),
    ("Click Reset again to restore the default look (hotkeys kept)", "Натисніть «Скинути» ще раз, щоб повернути типовий вигляд (гарячі клавіші залишаться)"),
    ("Cannot open the folder: {0}", "Не вдалося відкрити теку: {0}"),
    ("{0} not changed: {1} already uses it", "{0} не змінено: цю комбінацію вже використовує «{1}»"),
    ("{0} not changed: {1}", "{0} не змінено: {1}"),
    ("No running NFUA_HUD=1 game", "Немає запущеної гри з NFUA_HUD=1"),
    ("HUD shown ({0} game)", "HUD показано (ігор: {0})"),
    ("HUD shown ({0} games)", "HUD показано (ігор: {0})"),
    ("HUD hidden ({0} game)", "HUD приховано (ігор: {0})"),
    ("HUD hidden ({0} games)", "HUD приховано (ігор: {0})"),
    ("Stopping benchmark on {0}", "Зупинка бенчмарку в {0}"),
    ("Recording {0}s on {1}", "Запис {0} с у {1}"),
    ("IPC error: {0}", "Помилка IPC: {0}"),
    ("Preset: {0}", "Пресет: {0}"),
    ("Position: {0}", "Положення: {0}"),
    ("Theme: {0}", "Тема: {0}"),
    ("Opacity: {0}%", "Непрозорість: {0}%"),
    ("Scale: {0}", "Масштаб: {0}"),
    ("Refresh: {0} Hz", "Оновлення: {0} Гц"),
    ("Graph: {0}", "Графік: {0}"),
    ("Graph Scale: {0}", "Шкала графіка: {0}"),
    ("{0}: On", "{0}: увімкнено"),
    ("{0}: Off", "{0}: вимкнено"),
    ("FPS Limit: Unlimited", "Ліміт FPS: без обмежень"),
    ("FPS Limit: {0}", "Ліміт FPS: {0}"),
    ("Zoom: {0}%", "Масштаб: {0}%"),
    ("Zoom stays at {0}%", "Масштаб лишається {0}%"),
    ("Bench duration: {0}s", "Тривалість бенчмарку: {0} с"),
    ("Reset to NFUA Esports defaults (hotkeys kept)", "Скинуто до типових NFUA Esports (гарячі клавіші збережено)"),
    ("{0} unbound", "{0}: клавішу знято"),
    ("Hotkeys reset to defaults", "Гарячі клавіші скинуто до типових"),
    ("Desktop scale {0}% synced to games", "Масштаб стільниці {0}% передано іграм"),
    ("Rebind cancelled", "Зміну клавіші скасовано"),
    ("Rebind cancelled (window lost focus)", "Зміну клавіші скасовано (вікно втратило фокус)"),
    ("Rebind cancelled (no key pressed in 10 s)", "Зміну клавіші скасовано (за 10 с не натиснуто жодної клавіші)"),
    (
        "Could not take the keyboard for rebinding (another grab is active)",
        "Не вдалося захопити клавіатуру для зміни клавіші (її вже захопила інша програма)",
    ),
    // Preview stage
    (
        "LIVE 1:1 PREVIEW · {0} · {1}x{2} px ({3}) · Zoom {4}% · {5} · Opacity {6}%",
        "ПЕРЕГЛЯД НАЖИВО 1:1 · {0} · {1}x{2} пкс ({3}) · Масштаб {4}% · {5} · Непрозорість {6}%",
    ),
    (" fit", " вписано"),
    ("Preview REC", "Зразок REC"),
    ("Preview Toast", "Зразок підсумку"),
    // Layout & Style
    ("PRESET LAYOUT", "ПРЕСЕТ МАКЕТА"),
    ("SCREEN POSITION", "ПОЛОЖЕННЯ НА ЕКРАНІ"),
    ("SCALE & REFRESH", "МАСШТАБ І ОНОВЛЕННЯ"),
    ("Auto", "Авто"),
    ("{0} Hz", "{0} Гц"),
    ("LIVE ZOOM: {0}%", "МАСШТАБ НАЖИВО: {0}%"),
    ("COLOR THEME", "КОЛІРНА ТЕМА"),
    ("BACKGROUND OPACITY: {0}%", "НЕПРОЗОРІСТЬ ТЛА: {0}%"),
    ("FRAMETIME GRAPH", "ГРАФІК ЧАСУ КАДРУ"),
    ("Line", "Лінія"),
    ("Bars", "Стовпці"),
    ("16ms", "16 мс"),
    ("33ms", "33 мс"),
    ("sparkline", "лінія"),
    ("bar", "стовпці"),
    ("auto", "авто"),
    ("Left Neon Accent Rail", "Неонова смуга ліворуч"),
    ("1px Crisp Card Border", "Чітка рамка 1 пкс"),
    ("NFUA 3x3 Corner Logo", "Логотип NFUA 3x3 у куті"),
    // Presets, positions, themes, VSync modes (labels of the HUD config)
    ("Minimal", "Мінімальний"),
    ("Minimalist", "Мінімалістичний"),
    ("Horizontal", "Горизонтальний"),
    ("Compact", "Компактний"),
    ("Esports", "Кіберспорт"),
    ("Full Monitor", "Повний моніторинг"),
    ("TL", "ВЛ"),
    ("TC", "ВЦ"),
    ("TR", "ВП"),
    ("BL", "НЛ"),
    ("BC", "НЦ"),
    ("BR", "НП"),
    ("top-left", "вгорі ліворуч"),
    ("top-center", "вгорі по центру"),
    ("top-right", "вгорі праворуч"),
    ("bottom-left", "внизу ліворуч"),
    ("bottom-center", "внизу по центру"),
    ("bottom-right", "внизу праворуч"),
    ("Obsidian Cyan", "Обсидіановий ціан"),
    ("Esports Mint", "Кіберспортивна м'ята"),
    ("Crimson Pro", "Багряний Pro"),
    ("Amber Mono", "Бурштиновий моно"),
    ("Stealth Glass", "Скло-невидимка"),
    ("Classic Multi", "Класична"),
    ("HUD TEXT", "ТЕКСТ HUD"),
    ("Smooth", "Згладжений"),
    ("Sharp", "Чіткий"),
    ("Text: {0}", "Текст: {0}"),
    ("Off", "Вимк."),
    ("On", "Увімк."),
    ("Adaptive", "Адаптивна"),
    // Metrics
    ("PERFORMANCE", "ПРОДУКТИВНІСТЬ"),
    ("FPS Counter", "Лічильник FPS"),
    ("Frametime (ms)", "Час кадру (мс)"),
    ("1% & 0.1% Lows", "Мінімуми 1% і 0,1%"),
    ("Frametime Graph", "Графік часу кадру"),
    ("GPU Temp (°C)", "Температура GPU (°C)"),
    ("GPU Load (%)", "Навантаження GPU (%)"),
    ("GPU Core Clock", "Частота ядра GPU"),
    ("GPU Mem Clock", "Частота пам'яті GPU"),
    ("GPU Power (W)", "Потужність GPU (Вт)"),
    ("GPU VRAM (GB)", "Пам'ять GPU (ГБ)"),
    ("GPU Fan (%)", "Вентилятор GPU (%)"),
    ("CPU & RAM", "CPU і RAM"),
    ("CPU Temp (°C)", "Температура CPU (°C)"),
    ("CPU Load (%)", "Навантаження CPU (%)"),
    ("CPU Clock (MHz)", "Частота CPU (МГц)"),
    ("CPU Power (W)", "Потужність CPU (Вт)"),
    ("System RAM", "Оперативна пам'ять"),
    ("SYSTEM & EXTRAS", "СИСТЕМА Й ДОДАТКИ"),
    ("Active Scheduler", "Активний планувальник"),
    ("Resolution", "Роздільна здатність"),
    ("Local Clock", "Місцевий час"),
    ("Bench Toast", "Підсумок бенчмарку"),
    ("Show HUD at Launch", "Показ HUD при запуску"),
    // FPS Cap & Bench
    ("DRIFT-FREE VULKAN FPS LIMITER: UNLIMITED", "ОБМЕЖУВАЧ FPS VULKAN БЕЗ ДРЕЙФУ: БЕЗ ОБМЕЖЕНЬ"),
    ("DRIFT-FREE VULKAN FPS LIMITER: {0} FPS ({1} ms target)", "ОБМЕЖУВАЧ FPS VULKAN БЕЗ ДРЕЙФУ: {0} FPS (ціль {1} мс)"),
    ("VSYNC OVERRIDE (game now: {0})", "ПЕРЕВИЗНАЧЕННЯ VSYNC (у грі зараз: {0})"),
    ("VSYNC OVERRIDE", "ПЕРЕВИЗНАЧЕННЯ VSYNC"),
    ("BENCHMARK RECORDER{0} · DEFAULT DURATION: {1}s", "ЗАПИС БЕНЧМАРКУ{0} · ТИПОВА ТРИВАЛІСТЬ: {1} с"),
    ("{0}s", "{0} с"),
    ("Flash Post-Benchmark Summary Toast on HUD (8s)", "Показувати підсумок бенчмарку на HUD (8 с)"),
    ("Logs: {0}", "Журнали: {0}"),
    ("Steam Launch Option: DISABLE_MANGOHUD=1 NFUA_HUD=1 %command%", "Параметр запуску Steam: DISABLE_MANGOHUD=1 NFUA_HUD=1 %command%"),
    // Capture
    ("IN-GAME CAPTURE · GPU VIDEO ENGINE THROUGH VULKAN", "ЗАХОПЛЕННЯ В ГРІ · ВІДЕОРУШІЙ GPU ЧЕРЕЗ VULKAN"),
    ("Open Bar", "Відкрити панель"),
    ("Save Replay", "Зберегти повтор"),
    ("Screenshot", "Знімок екрана"),
    ("Status", "Стан"),
    ("CODEC", "КОДЕК"),
    ("FRAME RATE", "ЧАСТОТА КАДРІВ"),
    ("{0} fps", "{0} к/с"),
    ("BITRATE", "БІТРЕЙТ"),
    ("{0} Mbps", "{0} Мбіт/с"),
    ("INSTANT REPLAY LENGTH · about {0} MB of RAM", "ДОВЖИНА МИТТЄВОГО ПОВТОРУ · близько {0} МБ RAM"),
    ("{0} min", "{0} хв"),
    ("{0} s", "{0} с"),
    ("RECORDING FILE", "ФАЙЛ ЗАПИСУ"),
    ("Record game and desktop sound", "Записувати звук гри та стільниці"),
    ("Record the microphone on its own track", "Записувати мікрофон окремою доріжкою"),
    ("Start Instant Replay when a game starts", "Вмикати миттєвий повтор під час запуску гри"),
    ("Full-range colour (editors that expect it)", "Повний діапазон кольору (для редакторів, яким він потрібен)"),
    ("Clips: {0}", "Кліпи: {0}"),
    ("Open Folder", "Відкрити теку"),
    ("Change…", "Змінити…"),
    ("Default", "Стандартна"),
    ("Choose the clips folder", "Виберіть теку для кліпів"),
    ("Clips folder: {0}", "Тека кліпів: {0}"),
    ("Clips folder reset to the default: {0}", "Теку кліпів повернуто до стандартної: {0}"),
    ("Clips folder not changed: {0}", "Теку кліпів не змінено: {0}"),
    ("The folder dialog is already open", "Вікно вибору теки вже відкрите"),
    ("No folder dialog found (nfua-filedialog or zenity)", "Не знайдено вікна вибору теки (nfua-filedialog або zenity)"),
    ("Folder dialog failed: {0}", "Помилка вікна вибору теки: {0}"),
    ("the path is not valid text", "шлях містить неприпустимі символи"),
    ("the path has control characters", "шлях містить керівні символи"),
    ("the path is not absolute", "шлях не абсолютний"),
    ("it is not a folder", "це не тека"),
    ("it is a system folder", "це системна тека"),
    ("it is not writable", "немає дозволу на запис"),
    ("Capture hotkeys (takes Alt+Z over from the desktop overlay)", "Гарячі клавіші захоплення (забирають Alt+Z у накладки стільниці)"),
    ("Capture Bar (in game)", "Панель захоплення (у грі)"),
    ("Save Instant Replay", "Зберегти миттєвий повтор"),
    ("Start / Stop Recording", "Почати / зупинити запис"),
    ("Instant Replay On / Off", "Миттєвий повтор увімк. / вимк."),
    ("Lossless Screenshot", "Знімок без втрат"),
    ("Press keys… (Esc cancels)", "Натисніть клавіші… (Esc — скасувати)"),
    ("Unbound", "Не призначено"),
    ("Waiting…", "Очікування…"),
    ("Rebind", "Змінити"),
    ("Clear", "Очистити"),
    ("Capture daemon is not running", "Служба захоплення не працює"),
    ("Capture daemon did not answer", "Служба захоплення не відповіла"),
    // Hotkeys
    ("GLOBAL HUD HOTKEYS · work over every game (nfua-sessiond)", "ГЛОБАЛЬНІ ГАРЯЧІ КЛАВІШІ HUD · працюють у кожній грі (nfua-sessiond)"),
    ("Cycle Preset", "Наступний пресет"),
    ("Cycle VSync", "Наступний VSync"),
    ("Record Benchmark", "Записати бенчмарк"),
    ("Zoom Larger", "Збільшити масштаб"),
    ("Zoom Smaller", "Зменшити масштаб"),
    ("Same key as {0}", "Та сама клавіша, що й у «{0}»"),
    ("Also used by: {0}", "Також використовує: {0}"),
    ("Reset Defaults", "Скинути до типових"),
    ("Bindings mirror into the session hotkey list on save", "Під час збереження клавіші копіюються до списку гарячих клавіш сеансу"),
    ("Synced to {0} · click Rebind, press the combination, Esc cancels", "Синхронізовано з {0} · натисніть «Змінити», потім комбінацію; Esc — скасувати"),
    ("session hotkeys already up to date", "гарячі клавіші сеансу вже актуальні"),
    ("hotkeys active ({0})", "гарячі клавіші активні ({0})"),
    ("hotkeys saved (session picks them up)", "гарячі клавіші збережено (сеанс підхопить їх)"),
    ("the session refused the hotkeys: {0}", "сеанс відхилив гарячі клавіші: {0}"),
    // Why a key combination cannot be bound
    ("AltGr combinations can't be bound, use Ctrl, Alt or Super", "Комбінації з AltGr не можна призначити, використайте Ctrl, Alt або Super"),
    ("not a valid key combination: {0}", "неправильна комбінація клавіш: {0}"),
    ("Ctrl+Alt+Del is reserved for the security page", "Ctrl+Alt+Del зарезервовано для сторінки безпеки"),
    ("Shift with a typing key types a capital, add Ctrl, Alt or Super", "Shift із клавішею символу друкує велику літеру, додайте Ctrl, Alt або Super"),
    (
        "a typing key alone would fire while you type, add Ctrl, Alt or Super",
        "сама клавіша символу спрацьовуватиме під час набору тексту, додайте Ctrl, Alt або Super",
    ),
    ("F1-F12 alone are game keys, add Shift, Ctrl, Alt or Super", "F1-F12 без модифікаторів — ігрові клавіші, додайте Shift, Ctrl, Alt або Super"),
    ("a key alone would be taken from every app and game, add a modifier", "клавішу без модифікатора забрало б у всіх програм та ігор, додайте модифікатор"),
    ("{0} already uses {1}", "«{0}» уже використовує {1}"),
    ("{0} is already used by {1}", "{0} уже використовує «{1}»"),
];

/// Translate `en` for the active locale. The window's own Ukrainian comes first: the shared
/// catalog may know a word in another sense ("Capture" of a screenshot tool).
pub fn tr(en: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    i18n::tr(en)
}

/// `tr(en)` with `{0}`, `{1}`, … replaced by `args` in order.
pub fn trf(en: &'static str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = tr(en).to_string();
    for (i, a) in args.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), &a.to_string());
    }
    out
}

/// A label that is not a literal here (a preset, theme or action name of the HUD config). Only
/// the table above is asked: the shared catalog must not turn a proper name like "Mailbox" into
/// another word. Unknown labels stay as they are.
pub fn label(en: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    en
}

/// The session sync status (`hotkeys::sync_hotkeys`) as the user should read it.
pub fn sync_status(msg: &str) -> String {
    for exact in ["session hotkeys already up to date", "hotkeys saved (session picks them up)"] {
        if msg == exact {
            return tr(exact).to_string();
        }
    }
    if let Some(inner) = msg.strip_prefix("hotkeys active (").and_then(|r| r.strip_suffix(')')) {
        return trf("hotkeys active ({0})", &[&inner]);
    }
    if let Some(rest) = msg.strip_prefix("the session refused the hotkeys: ") {
        return trf("the session refused the hotkeys: {0}", &[&rest]);
    }
    msg.to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    /// Holds the process-wide locale at `code` for one test, then puts the old one back.
    pub(crate) struct LocaleGuard {
        prev: String,
        _lock: MutexGuard<'static, ()>,
    }

    impl LocaleGuard {
        pub(crate) fn set(code: &str) -> Self {
            let lock = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = i18n::active_locale();
            i18n::set_active_locale(code).unwrap();
            Self { prev, _lock: lock }
        }

        pub(crate) fn switch(&self, code: &str) {
            i18n::set_active_locale(code).unwrap();
        }
    }

    impl Drop for LocaleGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev);
        }
    }

    fn placeholders(s: &str) -> Vec<&str> {
        let mut v: Vec<&str> = s.match_indices('{').filter_map(|(i, _)| s[i..].find('}').map(|j| &s[i..i + j + 1])).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn every_string_has_a_real_ukrainian_text() {
        let mut seen = std::collections::HashSet::new();
        for (en, uk) in UK {
            assert!(seen.insert(*en), "duplicate {en}");
            assert_ne!(en, uk, "{en} is not translated");
            // Letters that exist in Russian but never in Ukrainian.
            assert!(!uk.chars().any(|c| "ыэёъЫЭЁЪ".contains(c)), "{uk}");
            assert_eq!(placeholders(en), placeholders(uk), "placeholders differ: {en}");
        }
    }

    #[test]
    fn every_tr_call_in_the_sources_is_in_the_table() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            for call in ["tr(\"", "trf(\""] {
                let mut rest = text.as_str();
                while let Some(i) = rest.find(call) {
                    // `tr(` must not be the end of a longer name.
                    let prev = rest[..i].chars().last();
                    rest = &rest[i + call.len()..];
                    if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let Some(end) = rest.find('"') else { break };
                    let lit = &rest[..end];
                    if !lit.contains('\\') && !UK.iter().any(|(e, _)| *e == lit) {
                        missing.push(format!("{}: {lit}", e.file_name().to_string_lossy()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }

    /// Labels that come from the HUD config and the capture keys are all in the table.
    #[test]
    fn config_labels_are_translated() {
        use nfua_hud::config::{HudAction, HudPosition, HudPreset, HudTheme, VsyncMode};
        let mut names: Vec<&'static str> = Vec::new();
        names.extend(HudPreset::ALL.iter().map(|p| p.label()));
        names.extend(HudTheme::ALL.iter().map(|t| t.label()));
        names.extend(HudPosition::ALL.iter().flat_map(|p| [p.short_label(), p.as_str()]));
        names.extend(HudAction::ALL.iter().map(|a| a.label()));
        names.extend(crate::hotkeys::CapKey::ALL.iter().map(|k| k.label()));
        names.extend(VsyncMode::ALL.iter().map(|m| m.label()).filter(|l| *l != "Mailbox"));
        for n in names {
            assert!(UK.iter().any(|(e, _)| *e == n), "{n} is not in the table");
        }
        let g = LocaleGuard::set("uk");
        assert_eq!(label("Mailbox"), "Mailbox", "a proper name stays");
        assert_eq!(trf("Recording {0}s on {1}", &[&30, &"game"]), "Запис 30 с у game");
        assert_eq!(sync_status("hotkeys active (7 keys)"), "гарячі клавіші активні (7 keys)");
        g.switch("en");
        assert_eq!(sync_status("hotkeys active (7 keys)"), "hotkeys active (7 keys)");
        assert_eq!(tr("Rebind"), "Rebind");
    }
}
