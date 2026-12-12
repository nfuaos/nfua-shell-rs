//! Localization helpers (all NFUA OS languages via `nfua_common_rs::i18n` catalog + local `uk` fallback)
//! for `nfua-syscheck-rs`.
//!
//! Only rendered GUI / desktop-notification display strings are localized here; backend scan structs,
//! `--json` schemas, CLI flags, and unit-tested backend strings stay canonical English.

use crate::audio_net::AudioNetScan;
use crate::checkup::{self, Overall, Report, Status, STEP_COUNT};
use crate::eac::{EacGate, EacScan};
use crate::esports_grade::{EsportsGradeReport, LatencyCheck};
use crate::gpu_display::{GpuDisplayScan, QuickVramTestResult};
use crate::hw_audit::HwAuditScan;
use crate::processes::ProcessScan;
use crate::shell_report::ShellScan;
use crate::storage_mem::{QuickRamTestResult, StorageMemScan};
use crate::stress::{self, StressKind};
use std::borrow::Cow;

pub fn reload() {
    nfua_common_rs::i18n::reload_active_locale();
}

pub fn locale() -> &'static str {
    nfua_common_rs::i18n::current_locale()
}

pub fn is_en() -> bool {
    locale() == "en"
}

pub fn is_uk() -> bool {
    locale() == "uk"
}

pub fn tr(key: &'static str) -> &'static str {
    let cat = nfua_common_rs::i18n::tr(key);
    if cat != key {
        return cat;
    }
    if is_uk() {
        if let Some(uk) = uk_fallback(key) {
            return uk;
        }
    }
    key
}

pub fn tr_dyn_or(text: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(text);
    }
    let cat = nfua_common_rs::i18n::tr_dyn(text);
    if cat.as_ref() != text {
        return cat;
    }
    if is_uk() {
        if let Some(uk) = uk_fallback(text) {
            return Cow::Borrowed(uk);
        }
    }
    Cow::Borrowed(text)
}

fn fmt_tpl(tpl: &str, args: &[&str]) -> String {
    let mut out = String::with_capacity(tpl.len() + args.iter().map(|s| s.len()).sum::<usize>());
    let bytes = tpl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2] == b'}'
        {
            let idx = (bytes[i + 1] - b'0') as usize;
            if let Some(val) = args.get(idx) {
                out.push_str(val);
                i += 3;
                continue;
            }
        }
        let ch = tpl[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn uk_plural(n: i64, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let a = n.abs() % 100;
    let b = a % 10;
    if (11..=14).contains(&a) {
        many
    } else if b == 1 {
        one
    } else if (2..=4).contains(&b) {
        few
    } else {
        many
    }
}

fn uk_fallback(key: &str) -> Option<&'static str> {
    Some(match key {
        // Window, Chrome & Navigation
        "System Check" => "Перевірка системи",
        "Health Diagnostics" => "Діагностика справності",
        "NFUA OS" => "NFUA OS",
        "Processes, GPU & Gaming" => "Процеси, GPU та ігри",
        "Graphics, Display & Video" => "Графіка, дисплей і відео",
        "Audio & Network" => "Аудіо та мережа",
        "Storage, Memory & Packages" => "Диски, пам'ять і пакунки",
        "Shell Integrity & Export" => "Цілісність оболонки й звіт",
        "Stress & Stability" => "Стрес-тест і стабільність",
        "Full PC Checkup" => "Повна перевірка ПК",
        "Shell Integrity & Support Export" => "Цілісність оболонки та експорт звіту",
        "Shell Health (nfua-shell --doctor) & Failed Units" => {
            "Стан оболонки (nfua-shell --doctor) і несправні юніти"
        }
        "Stress & Stability Lab" => "Лабораторія навантаження та стабільності",
        "1-Click Full PC Checkup" => "Повна перевірка ПК в 1 клік",

        // Badges & Categories
        "PASS" => "ПРОЙДЕНО",
        "WARN" => "УВАГА",
        "FAIL" => "ЗБІЙ",
        "INFO" => "ІНФО",
        "ISSUE" => "ПРОБЛЕМА",
        "SKIP" => "ПРОПУСК",
        "SCAN" => "СКАН",
        "SCORE" => "БАЛ",
        "Processes" => "Процеси",
        "Hardware" => "Обладнання",
        "Graphics" => "Графіка",
        "VRAM" => "Відеопам'ять",
        "Display" => "Дисплей",
        "Audio" => "Аудіо",
        "Bluetooth" => "Bluetooth",
        "Network" => "Мережа",
        "Storage" => "Сховище",
        "Memory" => "Пам'ять",
        "Shell" => "Оболонка",
        "Anti-Cheat" => "Античит",

        // Hero Banner & Filter Bar
        "Scanning…" => "Сканування…",
        "Re-run Check" => "Повторити перевірку",
        "Export Report" => "Експортувати звіт",
        "Run Check Again" => "Запустити перевірку знову",
        "Scanning System Health…" => "Перевірка стану системи…",
        "Issues Found" => "Виявлено проблеми",
        "Attention Needed" => "Потрібна увага",
        "System Healthy" => "Система справна",
        "All" => "Усі",
        "Issues" => "Проблеми",
        "Warnings" => "Попередження",
        "Passed" => "Пройдено",
        "Across all 5 diagnostic areas" => "По всіх 5 розділах діагностики",
        "No failing checks — all scanned diagnostics are clear of critical errors." => {
            "Критичних збоїв немає — усі виконані перевірки без серйозних помилок."
        }
        "No warnings detected across processes, hardware, display, audio, storage, or shell." => {
            "Попереджень не виявлено у процесах, обладнанні, дисплеї, аудіо, дисках та оболонці."
        }
        "No checks have passed yet — diagnostics may still be scanning." => {
            "Жодна перевірка ще не завершилась — сканування може тривати."
        }
        "No diagnostic checks found." => "Діагностичних перевірок не знайдено.",
        "Show All Checks" => "Показати всі перевірки",
        "Open…" => "Відкрити…",

        // Diagnostic Card Titles & Actions
        "Invisible GPU Processes & Game Leftovers" => {
            "Приховані GPU-процеси та залишки ігор"
        }
        "Re-scan" => "Пересканувати",
        "Gaming Hardware Path & Latency Audit" => {
            "Аудит ігрового обладнання та затримок"
        }
        "Gaming Hardware Path & Latency Audit (Read-Only)" => {
            "Аудит шляху ігрового обладнання та затримок (лише читання)"
        }
        "GPU Driver, Decode, Vulkan & Environment" => {
            "Драйвер ГП, декодування, Vulkan і середовище"
        }
        "2-Tier GPU VRAM Health & Memory Test" => {
            "Дворівнева діагностика та тест VRAM ГП"
        }
        "VRAM Test" => "Тест VRAM",
        "Display Link & Cable Health" => "Канал дисплея та стан кабелю",
        "Live Display Link, DSC & Cable Telemetry" => {
            "Телеметрія каналу дисплея, DSC і кабелю"
        }
        "Live Display Link, DSC & Cable Health Telemetry" => {
            "Телеметрія каналу дисплея, DSC і стану кабелю"
        }
        "Audio Stack (PipeWire & WirePlumber)" => {
            "Аудіостек (PipeWire і WirePlumber)"
        }
        "Audio Stack (PipeWire, WirePlumber, Dummy Output, BT HFP)" => {
            "Аудіостек (PipeWire, WirePlumber, фіктивний вихід, BT HFP)"
        }
        "Restart Audio" => "Перезапустити аудіо",
        "Bluetooth Controller (Firmware & USB Radio)" => {
            "Контролер Bluetooth (прошивка й USB-радіомодуль)"
        }
        "Network Troubleshooter (Link, Router & DNS)" => {
            "Діагностика мережі (канал, роутер і DNS)"
        }
        "Network Troubleshooter (Link → Router → DNS → Internet)" => {
            "Діагностика мережі (Канал → Роутер → DNS → Інтернет)"
        }
        "Flush DNS" => "Очистити DNS",
        "Storage, Drives & Packages" => "Сховище, диски та пакунки",
        "Storage, TRIM, NTFS & Packages" => "Сховище, TRIM, NTFS і пакунки",
        "Check SMART" => "Перевірити SMART",
        "Repair Packages" => "Відновити пакунки",
        "System Memory Health & Live Test" => "Стан оперативної пам'яті та живий тест",
        "3-Tier RAM Diagnostics (EDAC, MCE & Live Test)" => {
            "Трирівнева діагностика ОЗП (EDAC, MCE і живий тест)"
        }
        "3-Tier RAM Diagnostics" => "Трирівнева діагностика ОЗП",
        "Quick RAM Test" => "Швидкий тест ОЗП",
        "Shell Health & Background Services" => "Стан оболонки та фонові служби",
        "Running quick VRAM pattern test…" => "Виконується швидкий тест шаблонів VRAM…",
        "Running VRAM Test…" => "Тест VRAM…",
        "Clear the local DNS resolver cache now? Active lookups will re-resolve fresh addresses." => {
            "Очистити локальний кеш DNS зараз? Активні запити отримають свіжі адреси."
        }
        "Shell Integrity & Failed Systemd Units" => {
            "Цілісність оболонки та проблемні юніти systemd"
        }
        "Run Doctor" => "Запустити Doctor",
        "Restart Service" => "Перезапустити службу",
        "Copy Fix Command" => "Копіювати команду виправлення",
        "Re-check" => "Перевірити ще раз",
        "Anti-Cheat Readiness (Kernel & Boot Security)" => {
            "Готовність до античитів (ядро і безпека завантаження)"
        }

        // Placeholder & Diagnostic Pending Texts
        "Scanning running processes, hidden GPU handles, and Wine/Proton helpers…" => {
            "Сканування запущених процесів, прихованих дескрипторів ГП і помічників Wine/Proton…"
        }
        "Auditing USB controller topology and PCIe link widths…" => {
            "Перевірка топології USB-контролерів і ширини ліній PCIe…"
        }
        "Inspecting DRM adapters, Vulkan ICDs, and hardware video decode…" => {
            "Перевірка адаптерів DRM, Vulkan ICD та апаратного відеодекодування…"
        }
        "Scanning kernel DRM logs and GPU VRAM RAS counters…" => {
            "Сканування DRM-журналу ядра та лічильників RAS VRAM…"
        }
        "Reading EDID, SCDC, and DPCD display link telemetry…" => {
            "Зчитування телеметрії EDID, SCDC і DPCD каналу дисплея…"
        }
        "Checking PipeWire, WirePlumber, and default audio sink…" => {
            "Перевірка PipeWire, WirePlumber і типового пристрою виведення…"
        }
        "Inspecting kernel journal for USB Bluetooth firmware lockups…" => {
            "Пошук блокувань прошивки USB Bluetooth у журналі ядра…"
        }
        "Checking network interfaces, gateway route, and DNS resolvers…" => {
            "Перевірка мережевих інтерфейсів, маршруту шлюзу та DNS-серверів…"
        }
        "Checking filesystem capacity, TRIM timer, NTFS mounts, and dpkg/apt…" => {
            "Перевірка місця у ФС, таймера TRIM, томів NTFS і dpkg/apt…"
        }
        "Checking EDAC hardware ECC counters, MCE logs, OOM kills, and DMI…" => {
            "Перевірка лічильників EDAC ECC, журналу MCE, подій OOM і DMI…"
        }
        "Running nfua-shell --doctor and checking failed systemd units…" => {
            "Виконання nfua-shell --doctor і перевірка несправних юнітів systemd…"
        }
        "Checking Secure Boot, TPM, kernel lockdown, IOMMU, kexec, and boot parameters…" => {
            "Перевірка Secure Boot, TPM, блокування ядра, IOMMU, kexec і параметрів завантаження…"
        }
        "Scanning processes and gaming hardware…" => {
            "Сканування процесів та ігрового обладнання…"
        }
        "Scanning graphics, display links, and VRAM health…" => {
            "Сканування графіки, підключень дисплея та стану VRAM…"
        }
        "Testing link, gateway, DNS, and internet reachability…" => {
            "Перевірка каналу, шлюзу, DNS і доступу до інтернету…"
        }
        "Scanning audio stack…" => "Сканування аудіопідсистеми…",
        "Scanning network configuration…" => "Сканування конфігурації мережі…",
        "Scanning storage, SMART, and package health…" => {
            "Сканування дисків, SMART і цілісності пакунків…"
        }
        "Running shell integrity checks…" => "Перевірка цілісності оболонки…",
        "Click Scan Processes to inspect hidden GPU handles, Wine/Proton orphans, and wakeups." => {
            "Натисніть «Сканувати процеси», щоб перевірити приховані дескриптори ГП, залишки Wine/Proton і пробудження."
        }
        "On-demand pattern check has not been run yet." => {
            "Перевірку шаблонів VRAM на вимогу ще не запускали."
        }
        "Live RAM pattern test has not been run yet." => {
            "Живий тест шаблонів ОЗП ще не запускали."
        }
        "Running live RAM pattern test (preserving OS headroom)…" => {
            "Виконується живий тест шаблонів ОЗП (із запасом пам'яті для ОС)…"
        }
        "Recent watchdog/cleanup history: none yet." => {
            "Недавня історія нагляду й очищення: поки порожньо."
        }
        "Recent watchdog/cleanup history:" => "Недавня історія нагляду й очищення:",

        // Card Controls & Table Headers
        "Esports Latency Grade" => "Кіберспортивний клас затримки",
        "Re-audit" => "Повторний аудит",
        "Auditing direct scanout, display sync, idle RAM, timers, CPU governor & input…" => {
            "Аудит прямого виведення, синхронізації дисплея, вільної ОЗП, таймерів, регулятора ЦП і введення…"
        }
        "Checking…" => "Перевірка…",
        "Read-only check of this PC's boot security. Click a row to show or hide its fix." => {
            "Перевірка безпеки завантаження ПК (лише читання). Натисніть рядок, щоб показати або приховати спосіб виправлення."
        }
        "Read-only check of this PC's boot security." => {
            "Перевірка безпеки завантаження цього ПК (лише читання)."
        }
        "Scan Processes" => "Сканувати процеси",
        "Close Cleanly (SIGTERM)" => "Закрити коректно (SIGTERM)",
        "Ignore App" => "Ігнорувати програму",
        "Process" => "Процес",
        "PID" => "PID",
        "Idle / CPU" => "Простій / ЦП",
        "Reason" => "Причина",
        "No stuck hidden GPU processes or orphaned helpers detected." => {
            "Завислих прихованих GPU-процесів або осиротілих модулів не виявлено."
        }
        "Device" => "Пристрій",
        "Bus / Path" => "Шина / шлях",
        "Status" => "Стан",
        "Advice" => "Порада",
        "No USB gaming peripherals or PCIe GPU/NVMe devices detected." => {
            "Ігрових USB-пристроїв або пристроїв PCIe GPU/NVMe не виявлено."
        }
        "Scan Graphics" => "Сканувати графіку",
        "Run Quick VRAM Pattern Test" => "Запустити швидкий тест VRAM",
        "Output" => "Вихід",
        "Mode" => "Режим",
        "Link Rate" => "Швидкість",
        "Compression" => "Стиснення",
        "Cable Health" => "Кабель",
        "No active display connectors reported." => "Активних відеовиходів не знайдено.",
        "Restart Audio Stack" => "Перезапустити аудіостек",
        "Test Internet Reachability" => "Перевірити інтернет",
        "Flush DNS Cache" => "Очистити кеш DNS",
        "Check SMART & Packages" => "Перевірити SMART і пакунки",
        "Run Quick Live RAM Test" => "Запустити швидкий живий тест ОЗП",
        "Cancel" => "Скасувати",
        "Boot Memory Test & Instructions" => "Тест пам'яті під час завантаження",
        "Run Shell Doctor" => "Запустити Doctor оболонки",
        "Restart Failed Shell Service" => "Перезапустити проблемну службу оболонки",
        "Opt-In Background Watchdog (0 MB Idle RAM via Systemd Timer)" => {
            "Фоновий нагляд (0 МБ у простої через таймер systemd)"
        }
        "Enable background System Check timer (every 2-3 hours; skips fullscreen games)" => {
            "Увімкнути фоновий таймер перевірки системи (кожні 2–3 год; пропускає повноекранні ігри)"
        }
        "Watchdog mode:" => "Режим нагляду:",
        "Notify in Action Center (default, safest)" => {
            "Сповіщати в Центрі дій (типово, найбезпечніше)"
        }
        "Auto-close clearly stuck idle hidden GPU apps" => {
            "Автозакривати явно завислі фонові GPU-програми"
        }
        "Privacy-Scrubbed Support Report" => "Знеособлений звіт підтримки",
        "Copy Support Report" => "Копіювати звіт підтримки",
        "Save Support Report (.txt)…" => "Зберегти звіт (.txt)…",
        "Automatically removes username, home path, hostname, LAN/host IPs, MACs, serials, UUIDs, and tokens." => {
            "Автоматично видаляє ім'я користувача, домашній каталог, ім'я хоста, IP-адреси, MAC-адреси, серійні номери, UUID і токени."
        }

        // Modals, Dialogs & About
        "OK" => "ОК",
        "Close" => "Закрити",
        "Action Completed" => "Дію виконано",
        "Save Support Report" => "Зберегти звіт підтримки",
        "Select a flagged process row first." => "Спочатку виберіть рядок виявленого процесу.",
        "Close Cleanly" => "Закрити коректно",
        "Restart" => "Перезапустити",
        "Restart PipeWire and WirePlumber now? Active audio/calls may pause briefly." => {
            "Перезапустити PipeWire та WirePlumber зараз? Відтворення аудіо або дзвінки можуть ненадовго перерватися."
        }
        "No failed user systemd units or stopped shell services detected." => {
            "Несправних юнітів systemd користувача або зупинених служб оболонки не виявлено."
        }
        "Diagnostics are scanning; please try again in a moment." => {
            "Триває діагностика; будь ласка, спробуйте за мить."
        }
        "Privacy-scrubbed Support Report copied to clipboard." => {
            "Знеособлений звіт підтримки скопійовано до буфера обміну."
        }
        "Boot Memory Test" => "Тест пам'яті під час завантаження",
        "About System Check" => "Про Перевірку системи",
        "On-demand NFUA OS health diagnostics, hardware latency audit, and opt-in background watchdog." => {
            "Діагностика справності NFUA OS на вимогу, аудит апаратних затримок і фоновий нагляд за бажанням."
        }
        "Processes, GPU & Gaming latency audit" => {
            "Аудит процесів, ГП та ігрових затримок"
        }
        "GPU VRAM health & Display Link cable telemetry" => {
            "Діагностика VRAM ГП і телеметрія каналу дисплея та кабелю"
        }
        "Audio, Bluetooth & 4-step Network troubleshooter" => {
            "Усунення несправностей аудіо, Bluetooth та 4-крокова діагностика мережі"
        }
        "System memory diagnostics, storage & privacy-scrubbed Support Export" => {
            "Діагностика пам'яті, диски й експорт знеособленого звіту"
        }
        "Stress & Stability Lab: CPU, RAM, GPU and combined power burn with thermal cutoffs" => {
            "Лабораторія стабільності: навантаження ЦП, ОЗП, ГП та сумісний тест із термолімітами"
        }
        "1 – 7" => "1 – 7",
        "← / → / Ctrl+Tab" => "← / → / Ctrl+Tab",
        "↑ / ↓ / PgUp / PgDn" => "↑ / ↓ / PgUp / PgDn",
        "1 – 6" => "1 – 6",
        "Switch diagnostic tab" => "Перемкнути вкладку діагностики",
        "Esc" => "Esc",
        "Stop a running stress test" => "Зупинити активний стрес-тест",
        "F5" => "F5",
        "Run All Checks" => "Запустити всі перевірки",
        "PgUp / PgDn" => "PgUp / PgDn",
        "Scroll page" => "Прокрутити сторінку",
        "Clear filter / close menu" => "Скинути фільтр / закрити меню",

        // Full PC Checkup tab (`checkup_ui.rs`)
        "Seven checks in one go: monitor link, USB polling, mouse flatness, CPU / RAM / GPU stress, then storage health, network jitter and anti-cheat readiness. Problems are listed first, each with where to look." => {
            "Сім перевірок за один запуск: підключення монітора, опитування USB, лінійність миші, навантаження ЦП / ОЗП / ГП, стан дисків, джитер мережі та готовність до античитів. Проблеми показуються першими із підказками."
        }
        "Burn length" => "Тривалість навантаження",
        "Normal · 10 s per burn" => "Звичайний · 10 с на цикл",
        "Quick · 3 s per burn" => "Швидкий · 3 с на тест",
        "STOP" => "СТОП",
        "Run 1-Click Full PC Checkup" => "Запустити повну перевірку в 1 клік",
        "Esc or STOP ends the checkup at once." => "Esc або СТОП негайно зупиняє перевірку.",
        "Leaving this tab or closing the window stops a running checkup." => {
            "Перехід на іншу вкладку або закриття вікна зупиняє перевірку."
        }
        "Working..." => "Виконання...",
        "USB" => "USB",
        "Mouse" => "Миша",
        "CPU" => "ЦП",
        "RAM" => "ОЗП",
        "GPU" => "ГП",
        "Disk · Net" => "Диск · Мережа",
        "RUNNING" => "ТРИВАЄ",
        "What's Good · What's Off · Where to Look" => {
            "Що в нормі · Що не так · Куди дивитись"
        }
        "Results appear below as each step finishes." => {
            "Результати з'являтимуться нижче після завершення кожного кроку."
        }
        "WHAT'S OFF · WHERE TO LOOK" => "ЩО НЕ ТАК · КУДИ ДИВИТИСЬ",
        "WHAT'S GOOD" => "ЩО В НОРМІ",
        "Open →" => "Відкрити →",
        "Monitor & Cable Link" => "Монітор і кабельне з'єднання",
        "USB Ports & Polling Cleanliness" => "Порти USB і якість опитування",
        "Mouse 1:1 Flatness" => "Лінійність миші 1:1",
        "CPU Stability Burn" => "Стрес-тест стабільності ЦП",
        "RAM Bit-Flip Check" => "Перевірка бітових помилок ОЗП",
        "GPU Thermal & Shader Stress" => "Термальне й шейдерне навантаження ГП",
        "Storage SMART, Network Jitter & Anti-Cheat" => {
            "SMART дисків, джитер мережі й античит"
        }

        // Stress & Stability tab (`stress_ui.rs`)
        "Hardware Stress & Stability" => "Апаратне навантаження та стабільність",
        "Finds unstable overclocks, undervolts, memory timings and weak cooling. Every test stops itself at its thermal limit, and Esc stops it at once." => {
            "Виявляє нестабільний розгін, андервольт, таймінги пам'яті та слабке охолодження. Кожен тест автоматично зупиняється за термолімітом, а Esc перериває його миттєво."
        }
        "CPU Burn" => "Навантаження ЦП",
        "RAM Test" => "Тест ОЗП",
        "GPU Burn" => "Навантаження ГП",
        "Power (CPU+GPU)" => "Живлення (ЦП+ГП)",
        "Per-core checksum burn" => "Перевірка контрольних сум по ядрах",
        "4-pattern bit-flip verify" => "4 шаблони, перевірка бітів",
        "Offscreen shader burn" => "Позаекранний шейдер-тест",
        "CPU + GPU together" => "ЦП + ГП одночасно",
        "1 min" => "1 хв",
        "5 min" => "5 хв",
        "15 min" => "15 хв",
        "30 min" => "30 хв",
        "Manual (∞)" => "Вручну (∞)",
        "All Cores" => "Усі ядра",
        "Half Cores" => "Половина ядер",
        "Single Core" => "Одне ядро",
        "75% RAM" => "75% ОЗП",
        "Duration" => "Тривалість",
        "Cores" => "Ядра",
        "RAM slice" => "Частка ОЗП",
        "GPU cutoff" => "Поріг ГП",
        "STOP TEST" => "ЗУПИНИТИ ТЕСТ",
        "Start Test" => "Запустити тест",
        "Esc or STOP TEST ends the run and frees every thread." => {
            "Esc або ЗУПИНИТИ ТЕСТ перериває запуск і звільняє всі потоки."
        }
        "Leaving this tab or closing the window stops a running test." => {
            "Перехід на іншу вкладку або закриття вікна зупиняє запущений тест."
        }
        "CPU TEMP" => "ТЕМП. ЦП",
        "CPU CLOCK" => "ЧАСТОТА ЦП",
        "MHz, average" => "МГц, середнє",
        "CPU PACKAGE" => "ПАКЕТ ЦП",
        "energy counter not readable" => "лічильник енергії недоступний",
        "watts" => "ват",
        "HW ERRORS" => "ЗБОЇ ЗАЛІЗА",
        "machine-check / ECC Δ" => "помилки MCE / ECC Δ",
        "GPU TEMP" => "ТЕМП. ГП",
        "GPU LOAD" => "ЗАВАНТ. ГП",
        "utilisation" => "завантаження",
        "GPU POWER" => "ЖИВЛЕННЯ ГП",
        "board watts" => "Вт споживання",
        "FPS" => "FPS",
        "offscreen render" => "позаекранний рендер",
        "FAN" => "ВЕНТИЛЯТОР",
        "GPU fan duty" => "оберти кулера ГП",
        "CORE / MEM" => "ЯДРО / ПАМ'ЯТЬ",
        "MHz" => "МГц",
        "THROTTLING" => "ТРОТТЛІНГ",
        "None" => "Немає",
        "clock limit reasons" => "причини зниження частот",
        "RENDERER" => "РЕНДЕРЕР",
        "Software" => "Програмний",
        "ERRORS" => "ПОМИЛКИ",
        "checksum + bit flips" => "суми + бітові збої",
        "CPU LOAD" => "ЗАВАНТ. ЦП",
        "whole system" => "уся система",
        "CHECKED BATCHES" => "ПЕРЕВІРЕНІ ПАРТІЇ",
        "vs golden checksums" => "проти еталонних сум",
        "THREADS" => "ПОТОКИ",
        "BIT-FLIP ERRORS" => "ПОМИЛКИ ІНВЕРСІЇ БІТІВ",
        "UNSTABLE RAM" => "НЕСТАБІЛЬНА ОЗП",
        "0 = pass" => "0 = норма",
        "TESTED" => "ПЕРЕВІРЕНО",
        "safe slice of free RAM" => "безпечна частка вільної ОЗП",
        "PATTERN" => "ШАБЛОН",
        "4 patterns, cycling" => "4 шаблони, циклічно",
        "PASSES" => "ПРОХОДИ",
        "completed patterns" => "завершено шаблонів",
        "BANDWIDTH" => "ПРОПУСК. ЗДАТН.",
        "Zeros / Ones" => "Нулі / Одиниці",
        "Checkerboard" => "Шахівниця",
        "Stride + Invert" => "Крок + Інверсія",
        "Random Verify" => "Випадк. перевірка",
        "Live Telemetry" => "Телеметрія наживо",
        "READY" => "ГОТОВО",
        "Choose a test and press Start Test. Live readings appear here twice a second." => {
            "Виберіть тест і натисніть «Запустити тест». Дані наживо оновлюються двічі на секунду."
        }
        "STOPPED SAFELY" => "БЕЗПЕЧНО ЗУПИНЕНО",
        "0 ERRORS — STABLE" => "0 ПОМИЛОК — СТАБІЛЬНО",
        "IDLE" => "ОЧІКУВАННЯ",
        "Elapsed 00:00" => "Минуло 00:00",
        "Duration: " => "Тривалість: ",
        "Done" => "Готово",
        "Manual — runs until stopped" => "Вручну — до зупинки",
        "Per-Core Status" => "Стан по ядрах",
        "every core matches its golden checksum" => {
            "усі ядра збігаються з еталонною контрольною сумою"
        }
        "GPU temperature (°C)" => "Температура ГП (°C)",
        "CPU temperature (°C)" => "Температура ЦП (°C)",
        "GPU load (%)" => "Завантаження ГП (%)",
        "CPU load (%)" => "Завантаження ЦП (%)",
        "History appears here while a test runs." => {
            "Графік з'явиться тут під час виконання тесту."
        }
        "All-Zeros & All-Ones" => "Усі нулі та всі одиниці",
        "Alternating Checkerboard" => "Чергування «шахівницею»",
        "64-Byte Cache-Line Stride & Inversion" => "64-байтовий крок кеш-лінії та інверсія",
        "Xoshiro256++ Random Fill + Verify" => "Випадкове заповнення Xoshiro256++ і звірка",

        // EAC titles & fixes
        "UEFI Secure Boot" => "Безпечне завантаження UEFI (Secure Boot)",
        "TPM 2.0 Device" => "Модуль TPM 2.0",
        "Measured Boot (SHA-256 PCRs)" => "Виміряне завантаження (SHA-256 PCR)",
        "Kernel Lockdown" => "Блокування ядра (Lockdown)",
        "BPF Linux Security Module" => "Модуль безпеки BPF LSM",
        "IOMMU Enabled (No Passthrough)" => "IOMMU увімкнено (без passthrough)",
        "kexec Disabled at Boot" => "kexec вимкнено під час завантаження",
        "Kernel Boot Parameters" => "Параметри завантаження ядра",
        "Enable UEFI Secure Boot in the firmware setup (UEFI / Standard mode, not CSM / Legacy)." => {
            "Увімкніть UEFI Secure Boot у налаштуваннях прошивки (режим UEFI / Standard, не CSM / Legacy)."
        }
        "Enable AMD fTPM / Intel PTT (TPM 2.0) under BIOS → Security → Trusted Computing." => {
            "Увімкніть AMD fTPM / Intel PTT (TPM 2.0) у BIOS → Security → Trusted Computing."
        }
        "Requires UEFI Secure Boot + TPM 2.0 enabled." => {
            "Потребує увімкнених UEFI Secure Boot і TPM 2.0."
        }
        "Automatically enabled when booting a signed kernel under UEFI Secure Boot." => {
            "Умикається автоматично при завантаженні підписаного ядра з UEFI Secure Boot."
        }
        "Boot an Ubuntu 26.04+ / NFUA OS kernel with BPF LSM enabled." => {
            "Завантажтеся з ядром Ubuntu 26.04+ / NFUA OS із підтримкою BPF LSM."
        }
        "Enable AMD-Vi / Intel VT-d (IOMMU) in BIOS and remove iommu=pt from kernel cmdline." => {
            "Увімкніть AMD-Vi / Intel VT-d (IOMMU) у BIOS і видаліть iommu=pt з командного рядка ядра."
        }
        "Add sysctl.kernel.kexec_load_disabled=1 to the kernel boot parameters, run sudo update-grub, and reboot." => {
            "Додайте sysctl.kernel.kexec_load_disabled=1 до параметрів завантаження ядра, виконайте sudo update-grub і перезавантажтесь."
        }
        "Copy the fix command, run it in a terminal, and reboot. It adds lockdown=integrity, sysctl.kernel.kexec_load_disabled=1, iommu.passthrough=0 and intel_iommu=on (AMD processors ignore the last one). Lockdown only loads signed kernel modules, so make sure your graphics driver is signed first." => {
            "Скопіюйте команду виправлення, виконайте її в терміналі та перезавантажтесь. Вона додає lockdown=integrity, sysctl.kernel.kexec_load_disabled=1, iommu.passthrough=0 та intel_iommu=on (процесори AMD ігнорують останній). У режимі Lockdown завантажуються лише підписані модулі ядра — переконайтесь, що драйвер графіки підписано."
        }

        // Esports titles & grades
        "Esports Ultra-Low Latency" => "Ультранизька кіберспортивна затримка",
        "Competitive Low Latency" => "Змагальна низька затримка",
        "Gaming Ready" => "Готово до ігор",
        "Standard Desktop" => "Звичайна стільниця",
        "High-Latency Stack" => "Висока затримка стека",
        "Uncomposited Direct Scanout" => "Пряме виведення без композитора",
        "Fastest Display Sync Pinning" => "Прив'язка синхронізації найшвидшого дисплея",
        "Idle RAM Footprint" => "Обсяг ОЗП у простої",
        "Zero Telemetry / Phone-Home" => "Відсутність телеметрії / збору даних",
        "CPU Governor & Timer Readiness" => "Регулятор ЦП і готовність таймерів",
        "High-Rate Mouse & Input Readiness" => "Готовність швидкої миші та введення",

        // Common static errors/messages & Units
        "System Check advisory" => "Попередження Перевірки системи",
        "GiB" => "ГіБ",
        "GB/s" => "ГБ/с",
        "MB" => "МБ",
        "Fix" => "Виправлення",
        "{0}m / {1}%" => "{0}хв / {1}%",
        "min" => "хв",
        "s" => "с",
        "max" => "макс.",

        // Hero, Filter & Safety Templates
        "{0} Passed" => "{0} пройдено",
        "{0} Warning" => "{0} попередження",
        "{0} Warnings" => "{0} попереджень",
        "{0} Error" => "{0} помилка",
        "{0} Errors" => "{0} помилок",
        "Esports Latency Grade: {0} ({1}/100)" => "Кіберспортивний клас: {0} ({1}/100)",
        "Running diagnostics ({0} active)…" => "Виконується діагностика ({0} активних)…",
        "Last scan: {0} · {1} checks verified" => "Останнє сканування: {0} · {1} пунктів перевірено",
        "{0} diagnostic checks ready" => "{0} перевірок діагностики готово",
        "Tab: {0}" => "Вкладка: {0}",
        "Started from an agent session ({0}): system fixes, restarts, timer toggles, and boot-test triggers are disabled." => {
            "Запущено із сеансу агента ({0}): системні виправлення, перезапуски, перемикач таймера та тест завантаження вимкнено."
        }
        "Read-only mode ($NFUA_SYSCHECK_READONLY): nothing is changed." => {
            "Режим лише читання ($NFUA_SYSCHECK_READONLY): зміни заборонено."
        }
        "Test harness mode: system mutations are disabled." => {
            "Тестовий режим: зміни в системі вимкнено."
        }
        "Could not verify process ancestor chain (/proc): refusing privileged action (fail closed)." => {
            "Не вдалося перевірити ланцюжок батьківських процесів (/proc): привілейовану дію відхилено."
        }
        "Ancestor process {0} runs inside an agent session: refusing privileged action." => {
            "Батьківський процес {0} працює в сеансі агента: привілейовану дію відхилено."
        }
        "Send a clean shutdown signal (SIGTERM) to {0} (PID {1})?" => {
            "Надіслати сигнал коректного завершення (SIGTERM) процесу {0} (PID {1})?"
        }
        "Restart failed user unit '{0}'?" => "Перезапустити проблемний юніт користувача «{0}»?",
        "Restart stopped shell service '{0}'?" => "Перезапустити зупинену службу оболонки «{0}»?",
        "Copied to clipboard. Close this message, paste the command into a terminal, then restart the PC:\n\n{0}" => {
            "Скопійовано до буфера обміну. Закрийте це вікно, вставте команду в термінал і перезавантажте ПК:\n\n{0}"
        }
        "The clipboard is not available. Run this in a terminal, then restart the PC:\n\n{0}" => {
            "Буфер обміну недоступний. Виконайте цю команду в терміналі й перезавантажте ПК:\n\n{0}"
        }
        "Saved Support Report to {0}" => "Звіт підтримки збережено до {0}",
        "Could not save Support Report: {0}" => "Не вдалося зберегти звіт підтримки: {0}",

        // Action Messages
        "Refused in agent/test session." => "Відхилено в сеансі агента або режимі лише читання.",
        "Refused in read-only session." => "Відхилено в сеансі агента або режимі лише читання.",
        "PID {0} failed safety gates (mapped window, tray, active CPU, protected, or ignored)." => {
            "PID {0} не пройшов перевірку безпеки (видиме вікно, трей, активне ЦП, захищений або ігнорований)."
        }
        "Failed to send SIGTERM: {0}" => "Не вдалося надіслати SIGTERM: {0}",
        "Sent clean SIGTERM to {0}" => "Надіслано коректний SIGTERM до {0}",
        "Audio stack restarted (pipewire, pipewire-pulse, wireplumber)." => {
            "Аудіостек перезапущено (pipewire, pipewire-pulse, wireplumber)."
        }
        "System DNS cache flushed." => "Системний кеш DNS очищено.",
        "systemctl not found." => "Не знайдено systemctl.",
        "resolvectl is not installed." => "resolvectl не встановлено.",
        "No service selected." => "Службу не вибрано.",
        "Restart failed." => "Не вдалося перезапустити.",
        "Restart failed: {0}" => "Не вдалося перезапустити: {0}",
        "Restarted user unit {0}" => "Перезапущено юніт користувача {0}",
        "Restarted {0}" => "Перезапущено {0}",
        "Failed to flush DNS." => "Не вдалося очистити DNS.",
        "Failed to flush DNS: {0}" => "Не вдалося очистити DNS: {0}",
        "Background System Check timer enabled." => "Фоновий таймер перевірки системи увімкнено.",
        "Background System Check timer disabled." => "Фоновий таймер перевірки системи вимкнено.",
        "Failed to update timer." => "Не вдалося оновити таймер.",
        "Failed to update timer: {0}" => "Не вдалося оновити таймер: {0}",
        "Direct pkexec elevation is disabled. Run in Terminal: {0}" => {
            "Пряме підвищення прав pkexec вимкнено. Виконайте в терміналі: {0}"
        }
        "No memtest86+ boot entry found in /boot/grub/grub.cfg (install package memtest86+)." => {
            "Пункт memtest86+ не знайдено у /boot/grub/grub.cfg (встановіть пакунок memtest86+)."
        }
        "Direct pkexec elevation is disabled. To boot '{0}' once, run in Terminal: {1}" => {
            "Пряме підвищення прав pkexec вимкнено. Щоб завантажити «{0}» один раз, виконайте в терміналі: {1}"
        }
        "{0} idle hidden GPU/game process(es) detected: {1}" => {
            "Виявлено {0} прихованих неактивних GPU/ігрових процесів у простої: {1}"
        }

        // Esports Metrics & Advice
        "{0}/100 · {1} · {2}-frame compositor queue" => {
            "{0}/100 · {1} · черга композитора: {2} кадрів"
        }
        "0-frame queue · {0}" => "Черга 0 кадрів · {0}",
        "Unverified (no X11)" => "Не перевірено (немає X11)",
        "Compositor ON · >=1-frame queue ({0})" => "Композитор УВІМК. · черга >=1 кадр ({0})",
        "{0} @ {1} pinned" => "{0} @ {1} закріплено",
        "Mixed-Hz unpinned" => "Змішана частота без прив'язки",
        "{0} native sync" => "{0} нативна синхр.",
        "{0} sync" => "{0} синхронізація",
        "Headless / unverified" => "Без дисплея / не перевірено",
        "low refresh" => "низька частота",
        "Meminfo unavailable" => "Meminfo недоступний",
        "shell RSS" => "RSS оболонки",
        "free" => "вільно",
        "used" => "зайнято",
        "Timers unverified" => "Таймери не перевірено",
        "0 telemetry" => "0 телеметрії",
        "background timers" => "фонових таймерів",
        "timers (heavy)" => "таймерів (навантаження)",
        "timers" => "таймерів",
        "{0} telemetry timer(s): {1}" => "{0} таймерів телеметрії: {1}",
        "clock: unknown" => "годинник: невідомо",
        "clock:" => "таймер:",
        "fixed / no cpufreq" => "фіксована / без cpufreq",
        "unavailable" => "недоступно",
        "WM unknown" => "WM невідомий",
        "nfua-scroll off" => "nfua-scroll вимк.",
        "nfua-scroll n/a" => "nfua-scroll н/д",
        "pointer unqueried" => "вказівник не опитано",
        "Flat 1:1" => "Прямий 1:1",
        "Flat (non-zero speed)" => "Прямий (ненульова швидк.)",
        "Adaptive accel ON" => "Адапт. прискорення УВІМК.",
        "Run inside your desktop session to confirm 0-frame uncomposited scanout." => {
            "Запустіть у стільничній сесії для підтвердження прямого виведення (0 кадрів)."
        }
        "Disable desktop compositing (F12) or switch to nfua-wm for 0-frame scanout." => {
            "Вимкніть композитор стільниці (F12) або перейдіть на nfua-wm для 0-кадрової затримки."
        }
        "Upgrade primary output to 120+ Hz for optimal frame intervals." => {
            "Виберіть дисплей із частотою 120+ Гц для мінімального інтервалу кадрів."
        }
        "120+ Hz display cuts scanout frame latency in half." => {
            "Дисплей 120+ Гц зменшує затримку виведення кадру вдвічі."
        }
        "Select the highest supported refresh mode in Display Settings." => {
            "Установіть найвищу підтримувану частоту оновлення в Параметрах дисплея."
        }
        "Check Display Settings in an active X11 session." => {
            "Перевірте Параметри дисплея в активному сеансі X11."
        }
        "Close background apps or heavy services before competitive play." => {
            "Закрийте фонові програми чи важкі служби перед змагальною грою."
        }
        "Free memory headroom to avoid page-reclaim stalls." => {
            "Звільніть запас пам'яті, щоб уникнути пауз підкачки сторінок."
        }
        "Close memory-heavy background apps immediately." => {
            "Негайно закрийте фонові програми, що споживають багато ОЗП."
        }
        "Verify /proc is mounted." => "Перевірте, чи змонтовано /proc.",
        "Disable non-essential periodic timers to minimize background wakeups." => {
            "Вимкніть зайві періодичні таймери, щоб зменшити фонові пробудження."
        }
        "Audit active systemd timers and disable unused scheduled tasks." => {
            "Перевірте активні таймери systemd та вимкніть непотрібні завдання."
        }
        "Run in a systemd session to audit active background timers." => {
            "Запустіть у сеансі systemd для аудиту активних фонових таймерів."
        }
        "Switch scaling_governor to performance for tournament consistency." => {
            "Перемкніть scaling_governor у режим performance для стабільного часу кадру."
        }
        "Set scaling_governor=performance or EPP=performance for lowest latency." => {
            "Установіть scaling_governor=performance або EPP=performance для мінімальної затримки."
        }
        "Switch /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor to performance." => {
            "Перемкніть /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor у режим performance."
        }
        "Verify cpufreq kernel driver or fixed BIOS frequency." => {
            "Перевірте драйвер cpufreq або фіксовану частоту ЦП у BIOS."
        }
        "Use performance governor for predictable frame times." => {
            "Використовуйте регулятор performance для стабільного часу кадрів."
        }
        "Disable background phone-home timers ({0})." => "Вимкніть фонові таймери телеметрії ({0}).",
        "Raise primary monitor refresh rate to {0} Hz in Display Settings." => {
            "Підніміть частоту оновлення головного монітора до {0} Гц у Параметрах дисплея."
        }
        "Enable Display Sync Pinning in Settings to generate ~/.config/environment.d/60-nfua-display-sync.conf." => {
            "Увімкніть фіксацію синхронізації дисплея в Параметрах, щоб створити ~/.config/environment.d/60-nfua-display-sync.conf."
        }
        "Run nfua-wm for 0-frame hardware cursor sprite latency." => {
            "Використовуйте nfua-wm для 0-кадрової затримки апаратного курсора."
        }
        "Start nfua-scroll-watch for deterministic wheel notches." => {
            "Запустіть nfua-scroll-watch для точних кроків коліщатка."
        }
        "Connect an X11 mouse to verify 1:1 flat acceleration." => {
            "Підключіть X11-мишу для перевірки лінійного профілю 1:1."
        }
        "Set mouse pointer speed to 0.00 for true 1:1 raw tracking." => {
            "Встановіть швидкість вказівника 0.00 для точного руху 1:1."
        }
        "Switch libinput pointer profile to Flat (0, 1) and speed 0.00." => {
            "Перемкніть профіль libinput у Flat (0, 1) і швидкість 0.00."
        }
        "Clocksource is {0} (prefer tsc for lowest syscall/timer overhead)." => {
            "Джерело часу: {0} (бажано tsc для найменших накладних витрат)."
        }

        // EAC Details & Warnings
        "{0}/{1} ready" => "{0}/{1} готово",
        "{0}/{1} — {2} item(s) need attention" => "{0}/{1} — {2} пунктів потребують уваги",
        "Secure Boot is enabled." => "Secure Boot увімкнено.",
        "Secure Boot is turned off." => "Secure Boot вимкнено.",
        "Secure Boot is turned off: the firmware is in Setup Mode (no platform key enrolled). Restore the factory keys in the firmware setup." => {
            "Secure Boot вимкнено: прошивка перебуває в Setup Mode (відсутній ключ платформи). Відновіть заводські ключі в налаштуваннях UEFI."
        }
        "The system was started in legacy BIOS mode, not UEFI." => {
            "Систему завантажено в застарілому режимі BIOS замість UEFI."
        }
        "Secure Boot is enabled (reported by mokutil)." => {
            "Secure Boot увімкнено (за даними mokutil)."
        }
        "Secure Boot is turned off (reported by mokutil)." => {
            "Secure Boot вимкнено (за даними mokutil)."
        }
        "The Secure Boot state could not be read." => "Не вдалося зчитати стан Secure Boot.",
        "No TPM device found." => "Пристрій TPM не знайдено.",
        "The SHA-256 PCR 0 value is empty." => "Значення SHA-256 PCR 0 порожнє.",
        "SHA-256 PCR 0 is all zeros: the firmware measured nothing." => {
            "SHA-256 PCR 0 містить лише нулі: прошивка не виконала вимірювань."
        }
        "SHA-256 PCR measurements are present." => "Вимірювання SHA-256 PCR присутні.",
        "Lockdown mode: integrity." => "Режим блокування ядра: integrity.",
        "Lockdown mode: confidentiality." => "Режим блокування ядра: confidentiality.",
        "Kernel lockdown is off." => "Блокування ядра (lockdown) вимкнено.",
        "The BPF LSM is active and kernel BTF type data is present." => {
            "BPF LSM активний, дані типів BTF ядра наявні."
        }
        "The BPF LSM is active, but /sys/kernel/btf/vmlinux is missing, so BPF security programs may not load." => {
            "BPF LSM активний, але /sys/kernel/btf/vmlinux відсутній — програми безпеки BPF можуть не завантажуватись."
        }
        "The BPF LSM is not in the active LSM list." => {
            "BPF LSM відсутній у списку активних модулів LSM."
        }
        "No active IOMMU found." => "Активний контролер IOMMU не знайдено.",
        "Loading another kernel with kexec is disabled." => {
            "Завантаження іншого ядра через kexec вимкнено."
        }
        "kexec is still enabled." => "kexec досі увімкнено.",
        "TPM 2.0 is active ({0})." => "TPM 2.0 активний ({0}).",
        "TPM version {0} found; version 2 is required." => {
            "Виявлено TPM версії {0}; потрібна версія 2."
        }
        "Boot parameter found: {0}." => "Виявлено параметр завантаження: {0}.",
        "{0} IOMMU unit(s) active, no passthrough parameter." => {
            "{0} модулів IOMMU активно, параметр passthrough відсутній."
        }
        "All {0} present: {1}" => "Усі {0} наявні: {1}",
        "{0} of {1} missing: {2}" => "Бракує {0} із {1}: {2}",
        "{0} is not available." => "{0} недоступний.",
        "{0} could not be read ({1}" => "{0} не вдалося прочитати ({1}",
        "The TPM version" => "Версія TPM",
        "The SHA-256 PCR bank" => "Банк SHA-256 PCR",
        "The kernel lockdown state" => "Стан блокування ядра",
        "The active LSM list" => "Список активних LSM",
        "The kernel command line" => "Командний рядок ядра",
        "The kexec_load_disabled setting" => "Параметр kexec_load_disabled",
        "To undo the fix: {0}" => "Щоб скасувати зміну: {0}",
        "{0} — then reboot." => "{0} — потім перезавантажтесь.",
        "WARNING: out-of-tree graphics driver loaded ({0}). lockdown=integrity only permits signed modules: unless the driver is signed with a key enrolled in Secure Boot (MOK), the next boot may drop to a black screen or basic video. {1}" => {
            "ПОПЕРЕДЖЕННЯ: завантажено сторонній драйвер графіки ({0}). lockdown=integrity дозволяє лише підписані модулі: якщо драйвер не підписано ключем, зареєстрованим у Secure Boot (MOK), наступне завантаження може завершитись чорним екраном або базовим відеорежимом. {1}"
        }
        "kernel taint flags 4096 / 8192" => "прапорці taint ядра 4096 / 8192",
        "WARNING: out-of-tree or unsigned kernel modules are loaded ({0}). lockdown=integrity rejects modules without an enrolled signature, so they may fail to load. {1}" => {
            "ПОПЕРЕДЖЕННЯ: завантажено сторонні або непідписані модулі ядра ({0}). lockdown=integrity відхиляє модулі без зареєстрованого підпису, тож вони можуть не завантажитись. {1}"
        }
        "To undo: {0}" => "Щоб скасувати: {0}",

        // Diagnostic Card Summary Templates
        "Detected: {0} stuck hidden GPU process(es) and {1} orphaned Wine/Proton helper(s)." => {
            "Виявлено: {0} завислих прихованих GPU-процесів і {1} осиротілих помічників Wine/Proton."
        }
        "No stuck GPU processes; {0} high-wakeup background process(es) noted." => {
            "Завислих GPU-процесів немає; помічено {0} фонових процесів із частими пробудженнями."
        }
        "0 stuck hidden GPU processes and 0 orphaned game helpers." => {
            "0 завислих прихованих GPU-процесів і 0 осиротілих ігрових модулів."
        }
        "{0} USB latency warning(s), {1} PCIe link warning(s) across {2} devices." => {
            "{0} попереджень затримки USB, {1} попереджень каналу PCIe серед {2} пристроїв."
        }
        "{0} USB device(s) · {1} PCIe device(s) checked (informational topology notes)." => {
            "Перевірено USB-пристроїв: {0} · PCIe-пристроїв: {1} (інформаційні нотатки топології)."
        }
        "{0} USB device(s) · {1} PCIe device(s) — all on direct healthy links." => {
            "USB-пристроїв: {0} · PCIe-пристроїв: {1} — усі на прямих справних лініях."
        }
        "No hardware GPU driver detected (software rendering risk)." => {
            "Апаратного драйвера ГП не виявлено (ризик програмного рендерингу)."
        }
        "Driver family: {0} · No Vulkan ICD JSON files found." => {
            "Сімейство драйверів: {0} · JSON-файлів Vulkan ICD не знайдено."
        }
        "Driver: {0} · Vulkan ICDs: {1} · VA-API: {2} · NVDEC: {3}" => {
            "Драйвер: {0} · Vulkan ICD: {1} · VA-API: {2} · NVDEC: {3}"
        }
        "{0} GPU adapter(s) checked · No Xid, RAS, or GPU hang errors detected." => {
            "Перевірено адаптерів ГП: {0} · помилок Xid, RAS чи зависань ГП не виявлено."
        }
        "{0} connected display(s) · HDMI CED or DisplayPort symbol errors detected." => {
            "Підключених виходів: {0} · Виявлено помилки HDMI CED або символьні помилки DisplayPort."
        }
        "{0} connected display(s) · DSC active · Cable health OK." => {
            "Підключених виходів: {0} · Стиснення DSC активне · Стан кабелю ОК."
        }
        "{0} connected display(s) · Clean uncompressed link, 0 errors." => {
            "Підключених виходів: {0} · Чистий канал без стиснення, 0 помилок."
        }
        "Default output is Dummy Output (auto_null): no real sound device is active." => {
            "Типовий пристрій виведення — фіктивний (auto_null): реальний звуковий пристрій не активний."
        }
        "Default sink: {0} · PipeWire and WirePlumber healthy." => {
            "Типовий вихід: {0} · PipeWire і WirePlumber справні."
        }
        "Bluetooth firmware download lockup (-19) detected — full power-off required." => {
            "Виявлено блокування завантаження прошивки Bluetooth (-19) — потрібне повне вимкнення живлення."
        }
        "No Bluetooth firmware or USB radio lockups detected." => {
            "Блокувань прошивки або USB-радіомодуля Bluetooth не виявлено."
        }
        "Link up · Gateway {0} · {1} DNS server(s) · {2}" => {
            "Канал активний · Шлюз {0} · DNS-серверів: {1} · {2}"
        }
        "{0} GB free ({1}% used)" => "{0} ГБ вільно ({1}% зайнято)",
        "root OK" => "корінь ОК",
        "Root: {0} · TRIM: {1} · Packages OK." => "Корінь: {0} · TRIM: {1} · Пакунки ОК.",
        "{0} MB total ({1} available) · EDAC UE=0 · OOM=0 · MCE=0." => {
            "{0} МБ усього ({1} вільно) · EDAC UE=0 · OOM=0 · MCE=0."
        }
        "{0} · Failed units: {1} user / {2} system · Recent crashes: {3}." => {
            "{0} · Проблемні юніти: {1} користувача / {2} системні · Недавніх збоїв: {3}."
        }

        // Watchdog, Processes, Hardware, Graphics, VRAM, Display, Audio, BT, Net, Storage, RAM, Shell UI
        "notify" => "сповіщення",
        "dry_run" => "пробний запуск",
        "close_cleanly" => "коректне закриття",
        "{0} stuck hidden GPU process(es)" => "{0} завислих прихованих GPU-процесів",
        "{0} orphaned Wine/Proton helper(s)" => "{0} осиротілих помічників Wine/Proton",
        "{0} high-wakeup process(es)" => "{0} процесів із частими пробудженнями",
        "ignored: {0}" => "ігноровано: {0}",
        "0 mapped windows" => "0 видимих вікон",
        "not in tray" => "немає в треї",
        "holds GPU/VRAM device handle" => "утримує дескриптор GPU/VRAM",
        "Orphaned Wine/Proton helper (no active game in prefix)" => {
            "Осиротілий модуль Wine/Proton (у префіксі немає активної гри)"
        }
        "idle {0} min (<=2% CPU)" => "простій {0} хв (<=2% ЦП)",
        "Clean" => "Чисто",
        "Healthy link" => "Справний канал",
        "none" => "немає",
        "ON" => "УВІМК.",
        "OFF" => "ВИМК.",
        "Unknown" => "Невідомо",
        "Yes" => "Так",
        "No" => "Ні",
        "Ready" => "Готово",
        "Present" => "Є",
        "Missing" => "Відсутні",
        "Cards: {0} | Driver family: {1} | Hybrid dual-GPU: {2}" => {
            "Адаптери: {0} | Сімейство драйверів: {1} | Гібридна пара ГП: {2}"
        }
        "VA-API: {0} | NVDEC: {1} | {2}" => "VA-API: {0} | NVDEC: {1} | {2}",
        "Vulkan ICDs: {0} | 32-bit multiarch libs: {1} | Controller udev rules: {2} | Compositor: {3} | Scale: {4}x" => {
            "Vulkan ICD: {0} | 32-бітні бібліотеки multiarch: {1} | Правила udev геймпадів: {2} | Композитор: {3} | Масштаб: {4}x"
        }
        "Issues: {0}" => "Проблеми: {0}",
        "AV1 hardware decode supported (VA-API)" => {
            "Апаратне декодування AV1 підтримується (VA-API)"
        }
        "VA-API active (no AV1 profile reported)" => {
            "VA-API активний (профіль AV1 не знайдено)"
        }
        "Check via vainfo/NVDEC" => "Перевірте через vainfo/NVDEC",
        "n/a" => "н/д",
        "{0}: VRAM {1} used / {2} total (RAS UE={3} CE={4})" => {
            "{0}: VRAM зайнято {1} / {2} усього (RAS UE={3} CE={4})"
        }
        "Kernel/VRAM Errors: {0}" => "Помилки ядра/VRAM: {0}",
        "Tier 1 kernel/DRM VRAM scan: No Xid, RAS, or GPU hang errors detected." => {
            "Рівень 1 (ядро/DRM VRAM): помилок Xid, RAS або зависань ГП не виявлено."
        }
        "PASSED ({0}): tested {1} MB VRAM buffer patterns with 0 errors." => {
            "ПРОЙДЕНО ({0}): перевірено {1} МБ шаблонів буфера VRAM, 0 помилок."
        }
        "FAILED ({0}): {1} mismatch(es) detected during VRAM pattern test!" => {
            "ЗБІЙ ({0}): виявлено розбіжностей під час тесту VRAM: {1}!"
        }
        "lanes" => "ліній",
        "Active link" => "Активний канал",
        "Legacy HDMI" => "Старий HDMI",
        "EDID max" => "макс. EDID",
        "none checked" => "не перевірялись",
        "Default sink: {0} | Dummy Output: {1}" => "Типовий вихід: {0} | Фіктивний вихід: {1}",
        "YES (Problem)" => "ТАК (Проблема)",
        "Services: {0}" => "Служби: {0}",
        "Bluetooth controller: OK (no firmware download lockup detected)" => {
            "Контролер Bluetooth: ОК (блокувань завантаження прошивки не виявлено)"
        }
        "Bluetooth controller: Firmware download lockup (-19) detected" => {
            "Контролер Bluetooth: виявлено блокування завантаження прошивки (-19)"
        }
        "Recovery tip: {0}" => "Порада відновлення: {0}",
        "1. Link: {0} ({1} interface(s))" => "1. Канал: {0} (інтерфейсів: {1})",
        "DOWN" => "ВИМК.",
        "2. Router/Gateway: {0} ({1})" => "2. Роутер/Шлюз: {0} ({1})",
        "3. DNS: {0} ({1} server(s)){2}" => "3. DNS: {0} (серверів: {1}){2}",
        "[Stuck VPN DNS detected!]" => "[Виявлено завислий DNS VPN!]",
        "4. Internet: {0}" => "4. Інтернет: {0}",
        "Root (/): {0} GB free ({1}% used)" => "Корінь (/): {0} ГБ вільно ({1}% зайнято)",
        "EFI (/boot/efi): {0} MB free ({1}% used)" => {
            "EFI (/boot/efi): {0} МБ вільно ({1}% зайнято)"
        }
        "SSD TRIM timer: {0} | NVMe devices: {1} | Read-only NTFS mounts: {2}" => {
            "Таймер SSD TRIM: {0} | NVMe-пристроїв: {1} | NTFS лише для читання: {2}"
        }
        "{0} ({1}, wear {2})" => "{0} ({1}, знос {2})",
        "SMART: {0}" => "SMART: {0}",
        "Packages (dpkg --audit / apt check): {0}" => "Пакунки (dpkg --audit / apt check): {0}",
        "Needs Repair" => "Потребують ремонту",
        "Notes: {0}" => "Примітки: {0}",
        "{0} MB" => "{0} МБ",
        "Single-channel" => "Одноканальний",
        "Dual/Multi-channel" => "Дво-/Багатоканальний",
        "Total RAM: {0} MB | Available: {1} | Channel mode: {2}" => {
            "Усього ОЗП: {0} МБ | Доступно: {1} | Режим каналів: {2}"
        }
        "Tier 1 Health: EDAC CE={0} UE={1} | OOM kills={2} | MCE logs={3} | Boot memtest86+: {4}" => {
            "Стан (рівень 1): EDAC CE={0} UE={1} | Події OOM={2} | Журнал MCE={3} | Завантажувальний memtest86+: {4}"
        }
        "Not installed" => "Не встановлено",
        "Warnings: {0}" => "Попередження: {0}",
        "Skipped: available RAM is unknown or 0 MB." => {
            "Пропущено: обсяг вільної ОЗП невідомий або дорівнює 0 МБ."
        }
        "Skipped: available RAM ({0} MB) is below safe headroom." => {
            "Пропущено: обсяг вільної ОЗП ({0} МБ) нижчий за безпечний резерв."
        }
        "Skipped: mmap allocation failed." => "Пропущено: не вдалося виділити буфер mmap.",
        "Quick RAM test cancelled." => "Швидкий тест ОЗП скасовано.",
        "Passed ({0} MB tested, 0 bit errors)." => {
            "Пройдено (перевірено {0} МБ, 0 бітових помилок)."
        }
        "FAILED: {0} bit mismatch(es) in {1} MB live test!" => {
            "ЗБІЙ: виявлено {0} бітових розбіжностей у {1} МБ живого тесту!"
        }
        "nfua-shell --doctor: {0}" => "nfua-shell --doctor: {0}",
        "Failed systemd units: user={0} | system={1}" => {
            "Проблемні юніти systemd: користувача={0} | системні={1}"
        }
        "Stopped shell residents: {0}" => "Зупинені служби оболонки: {0}",
        "Recent crash logs (~/.cache/nfua/*/crash.log): {0} app(s)" => {
            "Недавні журнали збоїв (~/.cache/nfua/*/crash.log): {0} програм(и)"
        }

        // Checkup & Stress Templates
        "About {0} s in total · CPU, RAM and GPU burns stop at their thermal limits" => {
            "Близько {0} с загалом · навантаження ЦП, ОЗП і ГП зупиняються за термолімітом"
        }
        "Step {0}/{1}: {2}..." => "Крок {0}/{1}: {2}...",
        "Reading drive health..." => "Читання стану накопичувачів...",
        "Checking network link and router jitter..." => {
            "Перевірка мережевого каналу та джитеру роутера..."
        }
        "Anti-Cheat readiness..." => "Перевірка готовності до античитів...",
        "Finished" => "Завершено",
        "Stopped by user" => "Зупинено користувачем",
        "pass(es)" => "проход.",
        "error(s)" => "помил.",
        "Elapsed {0}" => "Минуло {0}",
        "Safe sandbox: started from an agent session, test harness, or read-only mode — burns are capped at {0} s and the GPU stress step is skipped." => {
            "Безпечна пісочниця: запущено із сеансу агента, тестів або режиму лише читання — навантаження обмежено {0} с, крок ГП пропущено."
        }
        "{0} CRITICAL ISSUE(S) FOUND — FIX RECOMMENDED" => {
            "ВИЯВЛЕНО {0} КРИТИЧНИХ ПРОБЛЕМ — РЕКОМЕНДОВАНО ВИПРАВИТИ"
        }
        "{0} ITEM(S) NEED ATTENTION — SEE HINTS BELOW" => {
            "{0} ПУНКТІВ ПОТРЕБУЮТЬ УВАГИ — ДИВ. ПІДКАЗКИ НИЖЧЕ"
        }
        "CHECKUP STOPPED — {0}/{1} STEPS COMPLETED" => {
            "ПЕРЕВІРКУ ЗУПИНЕНО — ВИКОНАНО {0}/{1} КРОКІВ"
        }
        "ALL CLEAR — PC IS ESPORTS READY ({0}/{1} passed · {2} skipped)" => {
            "УСЕ ГАРАЗД — ПК ГОТОВИЙ ДО КІБЕРСПОРТУ ({0}/{1} пройдено · {2} пропущено)"
        }
        "ALL CLEAR — PC IS ESPORTS READY ({0}/{1} passed)" => {
            "УСЕ ГАРАЗД — ПК ГОТОВИЙ ДО КІБЕРСПОРТУ ({0}/{1} пройдено)"
        }
        "CHECKING — {0}/{1} STEPS DONE" => "ПЕРЕВІРКА — ВИКОНАНО {0}/{1} КРОКІВ",
        "{0} warning" => "{0} попередження",
        "{0} warnings" => "{0} попереджень",
        "{0} issue" => "{0} проблема",
        "{0} issues" => "{0} проблем",
        "quick mode" => "швидкий режим",
        "{0} passed · {1} · {2} · {3} skipped · finished in {4} s" => {
            "{0} пройдено · {1} · {2} · {3} пропущено · завершено за {4} с"
        }
        "Where to look: {0}" => "Куди дивитись: {0}",
        "Not run — checkup stopped" => "Не виконано — перевірку зупинено",
        "No hardware GPU driver · software rendering" => {
            "Немає апаратного драйвера ГП · програмний рендеринг"
        }
        "No connected display link found" => "Підключений дисплей не знайдено",
        "No USB mouse or receiver found" => "USB-мишу або приймач не знайдено",
        "No libinput pointer found" => "Вказівник libinput не знайдено",
        "No X display to query" => "Немає X11-дисплея для запиту",
        "xinput is not available" => "xinput недоступний",
        "Skipped in sandbox" => "Пропущено в пісочниці",
        "Uncompressed" => "Без стиснення",
        "DSC Active" => "DSC активне",
        "Hz unknown" => "Гц невідомо",
        "Hz" => "Гц",
        "Gbps" => "Гбіт/с",
        "Mbps" => "Мбіт/с",
        "Hz capable" => "Гц макс.",
        "Always Awake" => "Завжди активний",
        "Autosuspend On" => "Автопризупинення УВІМК.",
        "via hub" => "через концентратор",
        "CPU-Direct" => "Напряму до ЦП",
        "Chipset" => "Чипсет",
        "Integrated" => "Інтегр.",
        "Adaptive" => "Адаптивне",
        "Flat" => "Пряме",
        "speed" => "швидк.",
        "threads" => "поток.",
        "checksum error(s)" => "помил. контр. сум",
        "peak" => "пік",
        "pattern pass(es)" => "проход. шаблонів",
        "bit flip(s)" => "бітов. збоїв",
        "sandbox caps" => "ліміти пісочниці",
        "renderer unknown" => "рендерер невідомий",
        "drive(s) healthy" => "диск(и) справні",
        "drive(s) FAILING" => "диск(и) НЕСПРАВНІ",
        "Network down" => "Мережа вимкнена",
        "Link up" => "Канал є",
        "DNS ok" => "DNS ок",
        "Router" => "Роутер",
        "jitter" => "джитер",
        "Desktop and games render on the CPU: install / repair the GPU driver." => {
            "Стільниця та ігри рендеряться на ЦП: встановіть або оновіть драйвер ГП."
        }
        "No monitor reported over DRM / RandR." => "DRM / RandR не повідомляє про жоден монітор.",
        "Plug in a USB mouse / receiver to grade its port." => {
            "Підключіть USB-мишу або приймач, щоб перевірити порт."
        }
        "No relative pointer reported by the X server." => {
            "Сервер X11 не повідомляє про жоден відносний вказівник."
        }
        "Run the checkup inside the desktop session." => {
            "Запустіть перевірку всередині стільничного сеансу."
        }
        "Install the xinput tool to read pointer settings." => {
            "Встановіть утиліту xinput для читання параметрів миші."
        }
        "Wrong results under load: back off the CPU overclock / undervolt and retest" => {
            "Помилки обчислень під навантаженням: зменште розгін / андервольт ЦП і повторіть тест"
        }
        "Thermal cutoff hit: check the cooler mount, paste and fan curve" => {
            "Спрацював термоліміт: перевірте кріплення кулера, термопасту й криву обертів"
        }
        "Stopped before the end" => "Зупинено до завершення",
        "Bit flips found: relax memory timings / the memory overclock profile, then run a long RAM Test" => {
            "Знайдено бітові збої: послабте таймінги / профіль розгону ОЗП та запустіть тривалий тест ОЗП"
        }
        "Stopped at the CPU thermal cutoff: check cooling" => {
            "Зупинено за термолімітом ЦП: перевірте охолодження"
        }
        "GPU load is off in agent / test sessions" => {
            "Навантаження ГП вимкнене в сеансі агента чи тестах"
        }
        "Software renderer: games run on the CPU — install / repair the GPU driver" => {
            "Програмний рендерер: ігри працюють на ЦП — встановіть або оновіть драйвер ГП"
        }
        "GPU thermal cutoff hit: clean the fans / check the card's cooling" => {
            "Спрацював термоліміт ГП: очистіть вентилятори / перевірте охолодження карти"
        }
        "No active network link" => "Немає активного мережевого підключення",
        "Link up but no default router" => "Канал є, але відсутній типовий роутер",
        "No DNS servers configured" => "DNS-сервери не налаштовані",
        "{0} runs at {1} Hz but supports {2} Hz: raise the refresh rate" => {
            "{0} працює на {1} Гц, але підтримує {2} Гц: підвищте частоту оновлення"
        }
        "{0} logged {1} link errors: reseat or replace the cable" => {
            "{0} зафіксував {1} помилок каналу: перепідключіть або замініть кабель"
        }
        "{0} sits behind a hub: plug it straight into a rear root port" => {
            "{0} підключено через хаб: вставте напряму в задній порт плати"
        }
        "{0} is capped at {1} (1000 Hz max)" => "{0} обмежено швидкістю {1} (макс. 1000 Гц)",
        "{0} has USB autosuspend on: set it Always Awake" => {
            "{0} має увімкнене автопризупинення USB: увімкніть «Завжди активний»"
        }
        "{0} has no raw HID (hidraw) access for its config tools" => {
            "{0} не має доступу до hidraw для утиліт налаштування"
        }
        "{0} shares its controller with audio / webcam / hub traffic: move it to Bus {1}" => {
            "{0} ділить контролер із трафіком аудіо / камери / хабу: перемістіть на шину {1}"
        }
        "{0} uses adaptive acceleration: switch to Flat" => {
            "{0} використовує адаптивне прискорення: перемкніть на Пряме (Flat)"
        }
        "{0} speed is {1}: set it to 0.00 for true 1:1" => {
            "{0} має швидкість {1}: встановіть 0.00 для точного 1:1"
        }
        "CPU reached {0}: improve cooling" => "ЦП досяг {0}: покращте охолодження",
        "GPU reached {0}: improve case airflow" => "ГП досяг {0}: покращте вентиляцію корпусу",
        "GPU burn could not run: {0}" => "Навантаження ГП не запустилось: {0}",
        "SMART reports failing drive(s): {0} — back up now" => {
            "SMART повідомляє про несправні накопичувачі: {0} — негайно створіть резервну копію"
        }
        "Router jitter {0}: prefer a wired link or a less busy Wi-Fi channel" => {
            "Джитер роутера {0}: надайте перевагу дротовому з'єднанню або менш завантаженому каналу Wi-Fi"
        }
        "Anti-Cheat readiness {0}: open the checklist for the missing items" => {
            "Готовність до античитів {0}: відкрийте список для перегляду відсутніх пунктів"
        }
        "Could not start the checkup: {0}" => "Не вдалося запустити перевірку: {0}",
        "Could not open Settings ({0}" => "Не вдалося відкрити Параметри ({0}",

        // Stress Helpers
        "CPU cutoff {0} °C" => "Термоліміт ЦП {0} °C",
        "GPU cutoff {0} °C" => "Термоліміт ГП {0} °C",
        "CPU cutoff {0} °C · GPU cutoff {1} °C" => "Термоліміт ЦП {0} °C · ГП {1} °C",
        "Safe sandbox: started from an agent session, test harness, or read-only mode — runs are capped at {0} s, {1} CPU threads and {2} MiB RAM, and the GPU is not loaded." => {
            "Безпечна пісочниця: запущено із сеансу агента, тестів або режиму лише читання — запуски обмежено {0} с, {1} потоками ЦП та {2} МіБ ОЗП, без навантаження на ГП."
        }
        "cutoff {0} °C" => "ліміт {0} °C",
        "peak {0} · cutoff {1}" => "пік {0} · ліміт {1}",
        "{0} pinned to their core" => "{0} закріплено за ядром",
        "{0} threads" => "{0} потоків",
        "power cap" => "ліміт живлення",
        "hardware slowdown" => "апаратне зниження",
        "thermal (software)" => "термічний (прогр.)",
        "thermal (hardware)" => "термічний (апар.)",
        "power brake" => "гальмування живлення",
        "display clock" => "частота дисплея",
        "{0} ERROR DETECTED" => "ВИЯВЛЕНО {0} ПОМИЛКУ",
        "{0} ERRORS DETECTED" => "ВИЯВЛЕНО {0} ПОМИЛОК",
        "The kernel logged {0} new machine-check / ECC event(s) during the run." => {
            "Ядро зафіксувало нових подій machine-check / ECC під час тесту: {0}."
        }
        "{0} running — every result matches its reference so far." => {
            "{0} триває — поки що кожен результат збігається з еталоном."
        }
        "Stopped by user (Esc)" => "Зупинено користувачем (Esc)",
        "Stopped: window closed" => "Зупинено: вікно закрито",
        "Stopped: left the Stress & Stability tab" => "Зупинено: перехід з вкладки Стрес-тесту",
        "Stopped: all workers ended" => "Зупинено: усі потоки завершились",
        "Stopped: could not reserve the RAM slice" => {
            "Зупинено: не вдалося зарезервувати частку ОЗП"
        }
        "Stopped safely: CPU hit {0} °C thermal limit" => {
            "Безпечно зупинено: ЦП досяг термоліміту {0} °C"
        }
        "Stopped safely: GPU hit {0} °C thermal limit" => {
            "Безпечно зупинено: ГП досяг термоліміту {0} °C"
        }
        "Completed: {0} duration reached" => "Завершено: досягнуто тривалості {0}",
        "Core #{0}" => "Ядро #{0}",
        "checksum mismatch in batch" => "розбіжність контрольної суми в партії",
        "expected" => "очікувалось",
        "got" => "отримано",
        "RAM bit flip — {0}" => "Бітовий збій ОЗП — {0}",
        "GPU half of the power burn skipped in this session." => {
            "Частину навантаження ГП у цьому сеансі пропущено."
        }
        "RUNNING · {0}" => "ВИКОНУЄТЬСЯ · {0}",
        "FINISHED · {0}" => "ЗАВЕРШЕНО · {0}",
        "Remaining {0}" => "Залишилось {0}",
        "{0} threads, {1} pinned · every core matches its golden checksum" => {
            "{0} потоків, {1} закріплено · усі ядра збігаються з еталонною контрольною сумою"
        }
        "{0} threads, {1} pinned · {2} core(s) returned a wrong checksum" => {
            "{0} потоків, {1} закріплено · {2} ядер повернули хибну контрольну суму"
        }
        "Software renderer ({0}): no hardware GPU context is available, so this load runs on the CPU and says nothing about the graphics card." => {
            "Програмний рендерер ({0}): апаратний контекст ГП недоступний, тому це навантаження виконується на ЦП і не перевіряє відеокарту."
        }

        // Backend Findings Translation Dictionaries
        "enabled" => "увімкнено",
        "disabled" => "вимкнено",
        "static" => "статичний",
        "active" => "активна",
        "inactive" => "неактивна",
        "unknown" => "невідомо",
        "suspended" => "призупинено (енергозбереження)",
        "asleep (power saving)" => "призупинено (енергозбереження)",
        "powered down" => "вимкнено живлення",
        "awake" => "активний",
        "Requires admin tool (unprivileged sysfs)" => "потрібна утиліта адміна (обмежений sysfs)",
        "CPU-direct xHCI" => "Прямий до ЦП xHCI",
        "Chipset / add-in PCIe xHCI" => "Чипсет / плата розширення PCIe xHCI",
        "Chipset PCIe switch xHCI" => "Комутатор чипсета PCIe xHCI",
        "Chipset PCIe switch" => "Комутатор чипсета PCIe",
        "Unknown USB controller" => "Невідомий USB-контролер",
        "PCIe hops" => "переходів PCIe",
        "Through USB hub" => "Через USB-концентратор",
        "USB autosuspend is 'auto' (may add wake stutter)" => {
            "Автопризупинення USB у стані 'auto' (можливі мікрофризи)"
        }
        "On chipset PCIe switch" => "На комутаторі PCIe чипсета",
        "Shares xHCI controller with" => "Ділить контролер xHCI з:",
        "Plug directly into a rear motherboard USB port instead of a monitor or external hub." => {
            "Підключіть напряму в задній порт материнської плати замість монітора чи зовнішнього хабу."
        }
        "Move to a CPU-direct rear USB port (usually upper rear I/O) away from audio/webcam/USB storage." => {
            "Перенесіть у прямий до ЦП задній порт USB (зазвичай верхня панель), подалі від аудіо/камери/дисків."
        }
        "Move high-bandwidth audio/webcam/USB drive to a different USB controller bank." => {
            "Перепідключіть аудіо/вебкамеру/USB-накопичувач на інший контролер USB."
        }
        "Set USB power control to 'on' (disable autosuspend) if pointer wakes sluggishly." => {
            "Встановіть керування живленням USB у 'on' (вимкніть автопризупинення), якщо миша прокидається із затримкою."
        }
        "Direct clean path." => "Прямий чистий шлях.",
        "Integrated / no PCIe slot link" => "Інтегрований / без слоту PCIe",
        "Full link" => "Повний канал",
        "Link width downgraded: {0} active (device supports {1})" => {
            "Ширина каналу знижена: {0} активно (пристрій підтримує {1})"
        }
        "Idle power-saving speed ({0}, full {1} width; max {2})" => {
            "Енергоощадна швидкість у простої ({0}, повна ширина {1}; макс. {2})"
        }
        "Link speed {0} (device max {1})" => "Швидкість каналу {0} (макс. пристрою {1})",
        "Ensure the GPU is in the primary top x16 CPU slot and check BIOS/riser seating." => {
            "Переконайтесь, що ГП вставлено у верхній слот x16 ЦП, і перевірте контакт або райзер."
        }
        "Check M.2 slot lane sharing in motherboard manual (chipset/SATA sharing)." => {
            "Перевірте розподіл ліній M.2 у посібнику материнської плати."
        }
        "Verify M.2/PCIe slot generation (CPU-direct Gen4/Gen5 vs chipset Gen3 slot)." => {
            "Перевірте покоління слоту M.2/PCIe (прямий Gen4/Gen5 ЦП або чипсетний Gen3)."
        }
        "NVIDIA graphics" => "Графіка NVIDIA",
        "AMD Radeon graphics" => "Графіка AMD Radeon",
        "Intel graphics" => "Графіка Intel",
        "No hardware GPU driver detected (llvmpipe/software fallback risk)" => {
            "Не виявлено апаратного драйвера ГП (ризик програмного рендерингу llvmpipe)"
        }
        "No Vulkan ICD JSON files found in /usr/share/vulkan/icd.d" => {
            "Не знайдено JSON-файлів Vulkan ICD у /usr/share/vulkan/icd.d"
        }
        "Display link / HDMI CED or DP symbol errors detected (try a shorter certified cable)" => {
            "Виявлено помилки каналу дисплея HDMI CED або DP (спробуйте коротший сертифікований кабель)"
        }
        "uncorrectable RAS VRAM error(s)" => "невиправних помилок RAS VRAM",
        "uncorrectable remapped VRAM rows" => "невиправних переназначених рядків VRAM",
        "Skipped on offscreen platform (no hardware VRAM context)." => {
            "Пропущено на позаекранній платформі (немає апаратного контексту VRAM)."
        }
        "No active X11 display for OpenGL VRAM context." => {
            "Немає активного X11-дисплея для контексту OpenGL VRAM."
        }
        "Skipped (unverified: OpenGL/GLX libraries unavailable)." => {
            "Пропущено (не перевірено: бібліотеки OpenGL/GLX недоступні)."
        }
        "Skipped (unverified: GLX symbols unavailable in active runtime)." => {
            "Пропущено (не перевірено: символи GLX недоступні)."
        }
        "Skipped: could not open X11 display for GLX context." => {
            "Пропущено: не вдалося відкрити X11-дисплей для контексту GLX."
        }
        "Skipped: no GLX Pbuffer FBConfig available." => {
            "Пропущено: немає доступної конфігурації GLX Pbuffer FBConfig."
        }
        "Skipped: offscreen OpenGL pbuffer unavailable." => {
            "Пропущено: позаекранний буфер OpenGL pbuffer недоступний."
        }
        "Skipped: OpenGL context unavailable." => "Пропущено: контекст OpenGL недоступний.",
        "Skipped (unverified: OpenGL buffer readback API unavailable in active context)." => {
            "Пропущено (не перевірено: API зворотної перевірки буфера OpenGL недоступне)."
        }
        "Skipped (unverified: could not allocate test GPU buffer)." => {
            "Пропущено (не перевірено: не вдалося виділити тестовий буфер ГП)."
        }
        "Software renderer ({0}) active — physical VRAM check skipped." => {
            "Активний програмний рендерер ({0}) — фізичну перевірку VRAM пропущено."
        }
        "Warning: {0} link errors detected" => "Увага: виявлено {0} помилок каналу",
        "Default audio output is Dummy Output (auto_null) — no real sound device active." => {
            "Типовий аудіовихід — фіктивний (auto_null): реальний звуковий пристрій не активний."
        }
        "Audio service {0} is {1}." => "Аудіослужба {0}: стан — {1}.",
        "Bluetooth headset in low-quality HFP/HSP call profile ({0})." => {
            "Гарнітура Bluetooth у низькоякісному профілі дзвінків HFP/HSP ({0})."
        }
        "Bluetooth firmware download recovery failed (-19) on USB controller (btusb)." => {
            "Помилка відновлення завантаження прошивки Bluetooth (-19) на USB-контролері (btusb)."
        }
        "Intel AX200/AX201 Bluetooth controllers can enter a USB radio lockup after a warm reboot from another OS. Perform a full power-off for 10 seconds (cold boot) to reset the USB Bluetooth controller." => {
            "Контролери Bluetooth Intel AX200/AX201 можуть блокуватись після теплого перезавантаження з іншої ОС. Повністю вимкніть живлення на 10 секунд (холодний старт), щоб скинути USB-модуль Bluetooth."
        }
        "Reachable (DNS resolved)" => "Доступний (DNS працює)",
        "Skipped (offline/fast scan)" => "Пропущено (офлайн/швидке сканування)",
        "Unreachable (DNS lookup timed out after {0})" => {
            "Недоступний (тайм-аут запиту DNS після {0})"
        }
        "Unreachable ({0})" => "Недоступний ({0})",
        "No active network link (Ethernet unplugged or Wi-Fi disconnected)." => {
            "Немає активного мережевого каналу (кабель Ethernet витягнуто або Wi-Fi вимкнено)."
        }
        "Link is up, but no default router/gateway route was found." => {
            "Канал активний, але не знайдено маршрут типового шлюзу/роутера."
        }
        "No DNS nameservers configured in /etc/resolv.conf." => {
            "DNS-сервери не налаштовані у /etc/resolv.conf."
        }
        "Possible stuck VPN DNS routing (~.) with VPN interface down." => {
            "Ймовірно зависла маршрутизація VPN DNS (~.) за вимкненого VPN-інтерфейсу."
        }
        "dpkg --audit reported unconfigured/broken packages." => {
            "dpkg --audit виявив ненастроєні або пошкоджені пакунки."
        }
        "apt-get check reported broken dependencies." => {
            "apt-get check виявив порушені залежності."
        }
        "Root filesystem (/) is low on space ({0}% used, {1} MB free)." => {
            "На кореневому розділі (/) мало місця ({0}% зайнято, {1} МБ вільно)."
        }
        "/boot/efi is critically low on space ({0} MB free)." => {
            "На /boot/efi критично мало місця ({0} МБ вільно)."
        }
        "SSD TRIM timer (fstrim.timer) is {0}." => "Таймер SSD TRIM (fstrim.timer): {0}.",
        "Read-only NTFS drive(s) detected ({0}): dual-boot OS Fast Startup / hibernation leaves NTFS partitions locked read-only. Shut down the other OS fully (disable Fast Startup) to write safely." => {
            "Виявлено томи NTFS лише для читання ({0}): швидкий запуск або гібернація іншої ОС блокує розділи NTFS. Повністю вимкніть іншу ОС для безпечного запису."
        }
        "Machine Check Exception (MCE) memory hardware errors logged." => {
            "Зафіксовано апаратні помилки пам'яті Machine Check Exception (MCE)."
        }
        "RAM appears to be running in Single-channel mode (reduced memory bandwidth)." => {
            "Схоже, ОЗП працює в одноканальному режимі (знижена пропускна здатність)."
        }
        "EDAC reported {0} uncorrectable hardware memory error(s)!" => {
            "EDAC зафіксував невиправних апаратних помилок пам'яті: {0}!"
        }
        "EDAC reported {0} correctable memory ECC error(s)." => {
            "EDAC зафіксував виправних помилок ECC пам'яті: {0}."
        }
        "Kernel recorded {0} out-of-memory (OOM) process kill(s) this boot." => {
            "Ядро зафіксувало аварійних завершень процесів (OOM) за це завантаження: {0}."
        }
        "{0} running at {1} below rated {2} (check XMP/EXPO in BIOS)." => {
            "{0} працює на {1} замість номінальних {2} (перевірте XMP/EXPO в BIOS)."
        }
        "All shell checks OK" => "Усі перевірки оболонки ОК",
        "Skipped in test environment." => "Пропущено в тестовому середовищі.",
        "nfua-shell not found." => "nfua-shell не знайдено.",
        "nfua-shell --doctor failed." => "nfua-shell --doctor завершився з помилкою.",
        "{0} issue(s) reported" => "Виявлено {0} проблем",
        _ => return None,
    })
}

pub fn severity_badge(key: &'static str) -> &'static str {
    tr(key)
}

pub fn format_idle_cpu(idle_min: i64, cpu_pct: f64) -> String {
    fmt_tpl(
        tr("{0}m / {1}%"),
        &[&idle_min.to_string(), &format!("{cpu_pct:.1}")],
    )
}

pub fn hero_passed_pill(n: usize) -> String {
    tr("{0} Passed").replace("{0}", &n.to_string())
}

pub fn hero_warnings_pill(n: usize) -> String {
    if is_uk() {
        format!(
            "{n} {}",
            uk_plural(n as i64, "попередження", "попередження", "попереджень")
        )
    } else if n == 1 {
        tr("{0} Warning").replace("{0}", &n.to_string())
    } else {
        tr("{0} Warnings").replace("{0}", &n.to_string())
    }
}

pub fn hero_errors_pill(n: usize) -> String {
    if is_uk() {
        format!(
            "{n} {}",
            uk_plural(n as i64, "помилка", "помилки", "помилок")
        )
    } else if n == 1 {
        tr("{0} Error").replace("{0}", &n.to_string())
    } else {
        tr("{0} Errors").replace("{0}", &n.to_string())
    }
}

pub fn hero_scan_meta(
    scans_inflight: usize,
    last_scan_time: Option<&str>,
    total: usize,
    esports: Option<&EsportsGradeReport>,
) -> String {
    let esports_tail = esports
        .map(|eg| {
            format!(
                " · {}",
                fmt_tpl(
                    tr("Esports Latency Grade: {0} ({1}/100)"),
                    &[eg.grade.as_str(), &eg.score.to_string()],
                )
            )
        })
        .unwrap_or_default();
    if is_uk() {
        if scans_inflight > 0 {
            format!(
                "Виконується діагностика ({scans_inflight} {})…",
                uk_plural(scans_inflight as i64, "активна", "активні", "активних")
            )
        } else if let Some(ts) = last_scan_time {
            format!(
                "Останнє сканування: {ts} · {total} {} перевірено{esports_tail}",
                uk_plural(total as i64, "пункт", "пункти", "пунктів")
            )
        } else {
            format!(
                "{total} {} діагностики готово{esports_tail}",
                uk_plural(total as i64, "перевірка", "перевірки", "перевірок")
            )
        }
    } else if scans_inflight > 0 {
        tr("Running diagnostics ({0} active)…").replace("{0}", &scans_inflight.to_string())
    } else if let Some(ts) = last_scan_time {
        format!(
            "{}{esports_tail}",
            fmt_tpl(
                tr("Last scan: {0} · {1} checks verified"),
                &[ts, &total.to_string()],
            )
        )
    } else {
        format!(
            "{}{esports_tail}",
            tr("{0} diagnostic checks ready").replace("{0}", &total.to_string())
        )
    }
}

pub fn filter_chip_label(key: &'static str, count: usize) -> String {
    format!("{} ({count})", tr(key))
}

pub fn filter_tab_hint(tab_name: &'static str) -> String {
    tr("Tab: {0}").replace("{0}", tr(tab_name))
}

// ---------------------------------------------------------------------------
// Safety & Modal Translations
// ---------------------------------------------------------------------------

pub fn safety_tr(why: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(why);
    }
    let exact = tr_dyn_or(why);
    if exact.as_ref() != why {
        return exact;
    }
    if let Some(rest) = why.strip_prefix("Started from an agent session (") {
        if let Some(keys) = rest.strip_suffix(
            "): system fixes, restarts, timer toggles, and boot-test triggers are disabled.",
        ) {
            return Cow::Owned(
                tr("Started from an agent session ({0}): system fixes, restarts, timer toggles, and boot-test triggers are disabled.")
                    .replace("{0}", keys),
            );
        }
    }
    if let Some(rest) = why.strip_prefix("Ancestor process ") {
        if let Some(hit) = rest.strip_suffix(" runs inside an agent session: refusing privileged action.") {
            return Cow::Owned(
                tr("Ancestor process {0} runs inside an agent session: refusing privileged action.")
                    .replace("{0}", hit),
            );
        }
    }
    Cow::Borrowed(why)
}

pub fn confirm_close_proc(name: &str, pid: i32) -> String {
    fmt_tpl(
        tr("Send a clean shutdown signal (SIGTERM) to {0} (PID {1})?"),
        &[name, &pid.to_string()],
    )
}

pub fn confirm_restart_unit(unit: &str, is_systemd_unit: bool) -> String {
    if is_systemd_unit {
        tr("Restart failed user unit '{0}'?").replace("{0}", unit)
    } else {
        tr("Restart stopped shell service '{0}'?").replace("{0}", unit)
    }
}

pub fn clipboard_eac_msg(copied: bool, cmd: &str, footer_en: &str) -> String {
    let body = if copied {
        tr("Copied to clipboard. Close this message, paste the command into a terminal, then restart the PC:\n\n{0}")
            .replace("{0}", cmd)
    } else {
        tr("The clipboard is not available. Run this in a terminal, then restart the PC:\n\n{0}")
            .replace("{0}", cmd)
    };
    let footer = eac_copy_footer_tr(footer_en);
    format!("{body}{footer}")
}

pub fn saved_report_msg(ok: bool, detail: &str) -> String {
    if ok {
        tr("Saved Support Report to {0}").replace("{0}", detail)
    } else {
        tr("Could not save Support Report: {0}").replace("{0}", detail)
    }
}

pub fn action_msg_tr(msg: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(msg);
    }
    let exact = tr_dyn_or(msg);
    if exact.as_ref() != msg {
        return exact;
    }
    if let Some(rest) = msg.strip_prefix("PID ") {
        if rest.ends_with(" failed safety gates (mapped window, tray, active CPU, protected, or ignored).") {
            let pid = rest.split_whitespace().next().unwrap_or("");
            return Cow::Owned(
                tr("PID {0} failed safety gates (mapped window, tray, active CPU, protected, or ignored).")
                    .replace("{0}", pid),
            );
        }
    }
    if let Some(err) = msg.strip_prefix("Failed to send SIGTERM: ") {
        return Cow::Owned(tr("Failed to send SIGTERM: {0}").replace("{0}", err));
    }
    if let Some(rest) = msg.strip_prefix("Sent clean SIGTERM to ") {
        return Cow::Owned(tr("Sent clean SIGTERM to {0}").replace("{0}", rest));
    }
    if let Some(e) = msg.strip_prefix("Restart failed: ") {
        return Cow::Owned(tr("Restart failed: {0}").replace("{0}", e));
    }
    if let Some(t) = msg.strip_prefix("Restarted user unit ") {
        return Cow::Owned(tr("Restarted user unit {0}").replace("{0}", t));
    }
    if let Some(t) = msg.strip_prefix("Restarted ") {
        return Cow::Owned(tr("Restarted {0}").replace("{0}", t));
    }
    if let Some(e) = msg.strip_prefix("Failed to flush DNS: ") {
        return Cow::Owned(tr("Failed to flush DNS: {0}").replace("{0}", e));
    }
    if let Some(e) = msg.strip_prefix("Failed to update timer: ") {
        return Cow::Owned(tr("Failed to update timer: {0}").replace("{0}", e));
    }
    if let Some(cmd) = msg.strip_prefix("Direct pkexec elevation is disabled. Run in Terminal: ") {
        return Cow::Owned(
            tr("Direct pkexec elevation is disabled. Run in Terminal: {0}").replace("{0}", cmd),
        );
    }
    if let Some(rest) = msg.strip_prefix("Direct pkexec elevation is disabled. To boot '") {
        if let Some((entry, cmd)) = rest.split_once("' once, run in Terminal: ") {
            return Cow::Owned(fmt_tpl(
                tr("Direct pkexec elevation is disabled. To boot '{0}' once, run in Terminal: {1}"),
                &[entry, cmd],
            ));
        }
    }
    if let Some(why) = safety_tr_opt(msg) {
        return Cow::Owned(why);
    }
    Cow::Borrowed(msg)
}

fn safety_tr_opt(msg: &str) -> Option<String> {
    match safety_tr(msg) {
        Cow::Owned(s) => Some(s),
        Cow::Borrowed(b) if b != msg => Some(b.to_string()),
        _ => None,
    }
}

pub fn watchdog_advisory_tr(count: usize, names: &[&str]) -> String {
    if is_uk() {
        format!(
            "Виявлено {count} {} GPU/ігрових процесів у простої: {}",
            uk_plural(
                count as i64,
                "прихований неактивний",
                "приховані неактивні",
                "прихованих неактивних"
            ),
            names.join(", ")
        )
    } else {
        fmt_tpl(
            tr("{0} idle hidden GPU/game process(es) detected: {1}"),
            &[&count.to_string(), &names.join(", ")],
        )
    }
}

// ---------------------------------------------------------------------------
// Tab 0: Esports Latency Grade & EAC
// ---------------------------------------------------------------------------

pub fn esports_sub_tr(r: &EsportsGradeReport) -> String {
    if is_uk() {
        format!(
            "{}/100 · {} · черга композитора: {} {}",
            r.score,
            tr(r.grade.title()),
            r.compositor_queue_frames,
            uk_plural(r.compositor_queue_frames as i64, "кадр", "кадри", "кадрів")
        )
    } else {
        fmt_tpl(
            tr("{0}/100 · {1} · {2}-frame compositor queue"),
            &[
                &r.score.to_string(),
                tr(r.grade.title()),
                &r.compositor_queue_frames.to_string(),
            ],
        )
    }
}

pub fn esports_check_metric_tr(chk: &LatencyCheck) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(&chk.metric);
    }
    let m = chk.metric.as_str();
    match chk.id {
        "direct_scanout" => {
            if let Some(wm) = m.strip_prefix("0-frame queue · ") {
                return Cow::Owned(tr("0-frame queue · {0}").replace("{0}", wm));
            }
            if m == "Unverified (no X11)" {
                return Cow::Borrowed(tr("Unverified (no X11)"));
            }
            if let Some(rest) = m.strip_prefix("Compositor ON · >=1-frame queue (") {
                if let Some(wm) = rest.strip_suffix(')') {
                    return Cow::Owned(
                        tr("Compositor ON · >=1-frame queue ({0})").replace("{0}", wm),
                    );
                }
            }
        }
        "display_sync" => {
            if let Some(dev_hz) = m.strip_suffix(" pinned") {
                if let Some((dev, hz)) = dev_hz.split_once(" @ ") {
                    return Cow::Owned(fmt_tpl(tr("{0} @ {1} pinned"), &[dev, hz]));
                }
            }
            if m == "Mixed-Hz unpinned" {
                return Cow::Borrowed(tr("Mixed-Hz unpinned"));
            }
            if let Some(rest) = m.strip_suffix(" native sync") {
                return Cow::Owned(tr("{0} native sync").replace("{0}", rest));
            }
            if let Some(hz) = m.strip_suffix(" sync") {
                return Cow::Owned(tr("{0} sync").replace("{0}", hz));
            }
            if m == "Headless / unverified" {
                return Cow::Borrowed(tr("Headless / unverified"));
            }
            if m.contains("low refresh") {
                return Cow::Owned(m.replace("low refresh", tr("low refresh")));
            }
            if m.contains(" (max ") {
                return Cow::Owned(m.replace(" (max ", &format!(" ({} ", tr("max"))));
            }
        }
        "idle_ram" => {
            if m == "Meminfo unavailable" {
                return Cow::Borrowed(tr("Meminfo unavailable"));
            }
            let s = m
                .replace("shell RSS", tr("shell RSS"))
                .replace("free", tr("free"))
                .replace("used", tr("used"));
            return Cow::Owned(s);
        }
        "zero_telemetry" => {
            if m == "Timers unverified" {
                return Cow::Borrowed(tr("Timers unverified"));
            }
            if m.starts_with("0 telemetry · ") {
                return Cow::Owned(
                    m.replace("0 telemetry", tr("0 telemetry"))
                        .replace("background timers", tr("background timers"))
                        .replace("timers (heavy)", tr("timers (heavy)"))
                        .replace("timers", tr("timers")),
                );
            }
            if let Some((num, tail)) = m.split_once(" telemetry timer(s): ") {
                if let Ok(n) = num.parse::<i64>() {
                    if is_uk() {
                        return Cow::Owned(format!(
                            "{n} {} телеметрії: {tail}",
                            uk_plural(n, "таймер", "таймери", "таймерів")
                        ));
                    }
                    return Cow::Owned(fmt_tpl(tr("{0} telemetry timer(s): {1}"), &[num, tail]));
                }
            }
        }
        "cpu_governor" => {
            let s = m
                .replace("clock: unknown", tr("clock: unknown"))
                .replace("clock:", tr("clock:"))
                .replace("fixed / no cpufreq", tr("fixed / no cpufreq"))
                .replace("unavailable", tr("unavailable"));
            return Cow::Owned(s);
        }
        "input_readiness" => {
            let s = m
                .replace("WM unknown", tr("WM unknown"))
                .replace("nfua-scroll off", tr("nfua-scroll off"))
                .replace("nfua-scroll n/a", tr("nfua-scroll n/a"))
                .replace("pointer unqueried", tr("pointer unqueried"))
                .replace("Flat 1:1", tr("Flat 1:1"))
                .replace("Flat (non-zero speed)", tr("Flat (non-zero speed)"))
                .replace("Adaptive accel ON", tr("Adaptive accel ON"));
            return Cow::Owned(s);
        }
        _ => {}
    }
    Cow::Borrowed(m)
}

pub fn esports_check_advice_tr(chk: &LatencyCheck) -> Cow<'_, str> {
    if is_en() || chk.advice.is_empty() {
        return Cow::Borrowed(&chk.advice);
    }
    let a = chk.advice.as_str();
    let exact = tr_dyn_or(a);
    if exact.as_ref() != a {
        return exact;
    }
    if let Some(list) = a.strip_prefix("Disable background phone-home timers (") {
        if let Some(inner) = list.strip_suffix(").") {
            return Cow::Owned(
                tr("Disable background phone-home timers ({0}).").replace("{0}", inner),
            );
        }
    }
    if let Some(rest) = a.strip_prefix("Raise primary monitor refresh rate to ") {
        if let Some(hz) = rest.strip_suffix(" Hz in Display Settings.") {
            return Cow::Owned(
                tr("Raise primary monitor refresh rate to {0} Hz in Display Settings.")
                    .replace("{0}", hz),
            );
        }
    }
    if a.contains("60-nfua-display-sync.conf") {
        return Cow::Borrowed(tr(
            "Enable Display Sync Pinning in Settings to generate ~/.config/environment.d/60-nfua-display-sync.conf.",
        ));
    }
    if let Some(rest) = a.strip_prefix("Clocksource is ") {
        if let Some(src) = rest.strip_suffix(" (prefer tsc for lowest syscall/timer overhead).") {
            return Cow::Owned(
                tr("Clocksource is {0} (prefer tsc for lowest syscall/timer overhead).")
                    .replace("{0}", src),
            );
        }
    }
    let s = a
        .replace(
            "Run nfua-wm for 0-frame hardware cursor sprite latency.",
            tr("Run nfua-wm for 0-frame hardware cursor sprite latency."),
        )
        .replace(
            "Start nfua-scroll-watch for deterministic wheel notches.",
            tr("Start nfua-scroll-watch for deterministic wheel notches."),
        )
        .replace(
            "Connect an X11 mouse to verify 1:1 flat acceleration.",
            tr("Connect an X11 mouse to verify 1:1 flat acceleration."),
        )
        .replace(
            "Set mouse pointer speed to 0.00 for true 1:1 raw tracking.",
            tr("Set mouse pointer speed to 0.00 for true 1:1 raw tracking."),
        )
        .replace(
            "Switch libinput pointer profile to Flat (0, 1) and speed 0.00.",
            tr("Switch libinput pointer profile to Flat (0, 1) and speed 0.00."),
        );
    Cow::Owned(s)
}

pub fn eac_summary_tr(e: &EacScan) -> String {
    if is_en() {
        return e.summary.clone();
    }
    if e.ready {
        fmt_tpl(
            tr("{0}/{1} ready"),
            &[&e.passed.to_string(), &e.total.to_string()],
        )
    } else {
        let missing = e.total.saturating_sub(e.passed);
        if is_uk() {
            format!(
                "{}/{} — {missing} {}",
                e.passed,
                e.total,
                uk_plural(
                    missing as i64,
                    "пункт потребує уваги",
                    "пункти потребують уваги",
                    "пунктів потребують уваги"
                )
            )
        } else {
            fmt_tpl(
                tr("{0}/{1} — {2} item(s) need attention"),
                &[&e.passed.to_string(), &e.total.to_string(), &missing.to_string()],
            )
        }
    }
}

pub fn eac_gate_detail_tr(g: &EacGate) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(&g.detail);
    }
    let d = g.detail.as_str();
    let exact = tr_dyn_or(d);
    if exact.as_ref() != d {
        return exact;
    }
    if let Some(rest) = d.strip_prefix("TPM 2.0 is active (") {
        if let Some(node) = rest.strip_suffix(").") {
            return Cow::Owned(tr("TPM 2.0 is active ({0}).").replace("{0}", node));
        }
    }
    if let Some(rest) = d.strip_prefix("TPM version ") {
        if let Some((v, _)) = rest.split_once(" found; version 2 is required.") {
            return Cow::Owned(
                tr("TPM version {0} found; version 2 is required.").replace("{0}", v),
            );
        }
    }
    if let Some(rest) = d.strip_prefix("Boot parameter found: ") {
        if let Some(b) = rest.strip_suffix('.') {
            return Cow::Owned(tr("Boot parameter found: {0}.").replace("{0}", b));
        }
    }
    if let Some((n_s, _)) = d.split_once(" IOMMU unit(s) active, no passthrough parameter.") {
        if let Ok(n) = n_s.parse::<i64>() {
            if is_uk() {
                return Cow::Owned(format!(
                    "{n} {} IOMMU активно, параметр passthrough відсутній.",
                    uk_plural(n, "модуль", "модулі", "модулів")
                ));
            }
            return Cow::Owned(
                tr("{0} IOMMU unit(s) active, no passthrough parameter.").replace("{0}", n_s),
            );
        }
    }
    if let Some(rest) = d.strip_prefix("All ") {
        if let Some((n, list)) = rest.split_once(" present: ") {
            return Cow::Owned(fmt_tpl(tr("All {0} present: {1}"), &[n, list]));
        }
    }
    if let Some((m, rest)) = d.split_once(" of ") {
        if let Some((req, list)) = rest.split_once(" missing: ") {
            return Cow::Owned(fmt_tpl(tr("{0} of {1} missing: {2}"), &[m, req, list]));
        }
    }
    if let Some(what) = d.strip_suffix(" is not available.") {
        let what_tr = tr_dyn_or(what);
        return Cow::Owned(tr("{0} is not available.").replace("{0}", &what_tr));
    }
    if let Some((what, rest)) = d.split_once(" could not be read (") {
        let what_tr = tr_dyn_or(what);
        return Cow::Owned(fmt_tpl(tr("{0} could not be read ({1}"), &[&what_tr, rest]));
    }
    Cow::Borrowed(d)
}

pub fn eac_fix_prefix() -> String {
    format!("\n{}: ", tr("Fix"))
}

pub fn eac_warning_tr(warn: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(warn);
    }
    if let Some(rest) = warn.strip_prefix("WARNING: out-of-tree graphics driver loaded (") {
        if let Some((gpus, tail)) = rest.split_once("). ") {
            let undo = tail
                .split("To undo the fix: ")
                .nth(1)
                .map(|u| {
                    let u_tr = if let Some(prefix) = u.strip_suffix(" — then reboot.") {
                        tr("{0} — then reboot.").replace("{0}", prefix)
                    } else {
                        u.to_string()
                    };
                    tr("To undo the fix: {0}").replace("{0}", &u_tr)
                })
                .unwrap_or_default();
            return Cow::Owned(fmt_tpl(
                tr("WARNING: out-of-tree graphics driver loaded ({0}). lockdown=integrity only permits signed modules: unless the driver is signed with a key enrolled in Secure Boot (MOK), the next boot may drop to a black screen or basic video. {1}"),
                &[gpus, &undo],
            ));
        }
    }
    if let Some(rest) = warn.strip_prefix("WARNING: out-of-tree or unsigned kernel modules are loaded (") {
        if let Some((which, tail)) = rest.split_once("). ") {
            let which_tr = which.replace(
                "kernel taint flags 4096 / 8192",
                tr("kernel taint flags 4096 / 8192"),
            );
            let undo = tail
                .split("To undo the fix: ")
                .nth(1)
                .map(|u| {
                    let u_tr = if let Some(prefix) = u.strip_suffix(" — then reboot.") {
                        tr("{0} — then reboot.").replace("{0}", prefix)
                    } else {
                        u.to_string()
                    };
                    tr("To undo the fix: {0}").replace("{0}", &u_tr)
                })
                .unwrap_or_default();
            return Cow::Owned(fmt_tpl(
                tr("WARNING: out-of-tree or unsigned kernel modules are loaded ({0}). lockdown=integrity rejects modules without an enrolled signature, so they may fail to load. {1}"),
                &[&which_tr, &undo],
            ));
        }
    }
    Cow::Borrowed(warn)
}

pub fn eac_copy_footer_tr(footer: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(footer);
    }
    if let Some(cmd) = footer.strip_prefix("\n\nTo undo: ") {
        return Cow::Owned(format!("\n\n{}", tr("To undo: {0}").replace("{0}", cmd)));
    }
    if let Some(w) = footer.strip_prefix("\n\n") {
        return Cow::Owned(format!("\n\n{}", eac_warning_tr(w)));
    }
    Cow::Borrowed(footer)
}

// ---------------------------------------------------------------------------
// Unified Diagnostic Item Detail Formatting (UI Boundary)
// ---------------------------------------------------------------------------

pub fn diag_detail_tr(
    tab_idx: usize,
    category: &str,
    data: &crate::shell_report::FullReportData,
    canonical_detail: &str,
) -> Cow<'static, str> {
    if is_en() {
        return Cow::Owned(canonical_detail.to_string());
    }
    let s = match (tab_idx, category) {
        (0, "Processes") => match &data.processes {
            None => tr("Scanning running processes, hidden GPU handles, and Wine/Proton helpers…")
                .to_string(),
            Some(p) => {
                let n_stuck = p.stuck_gpu.len();
                let n_orph = p.orphans.len();
                let n_wake = if p.is_laptop { p.high_wakeup.len() } else { 0 };
                if n_stuck > 0 || n_orph > 0 {
                    if is_uk() {
                        format!(
                            "Виявлено: {n_stuck} {} прихованих GPU-процесів і {n_orph} {} Wine/Proton.",
                            uk_plural(n_stuck as i64, "завислий", "завислі", "завислих"),
                            uk_plural(
                                n_orph as i64,
                                "осиротілий помічник",
                                "осиротілі помічники",
                                "осиротілих помічників"
                            )
                        )
                    } else {
                        fmt_tpl(
                            tr("Detected: {0} stuck hidden GPU process(es) and {1} orphaned Wine/Proton helper(s)."),
                            &[&n_stuck.to_string(), &n_orph.to_string()],
                        )
                    }
                } else if n_wake > 0 {
                    if is_uk() {
                        format!(
                            "Завислих GPU-процесів немає; помічено {n_wake} фонових {} із частими пробудженнями.",
                            uk_plural(n_wake as i64, "процес", "процеси", "процесів")
                        )
                    } else {
                        tr("No stuck GPU processes; {0} high-wakeup background process(es) noted.")
                            .replace("{0}", &n_wake.to_string())
                    }
                } else {
                    tr("0 stuck hidden GPU processes and 0 orphaned game helpers.").to_string()
                }
            }
        },
        (0, "Hardware") => match &data.hw_audit {
            None => tr("Auditing USB controller topology and PCIe link widths…").to_string(),
            Some(hw) => {
                let usb_warn = hw.usb_peripherals.iter().filter(|u| u.severity == "warn").count();
                let pcie_warn = hw.pcie_devices.iter().filter(|p| p.status == "warn").count();
                let any_info = hw.usb_peripherals.iter().any(|u| u.severity == "info")
                    || hw.pcie_devices.iter().any(|p| p.status == "info");
                let total_dev = hw.usb_peripherals.len() + hw.pcie_devices.len();
                if hw.has_warnings {
                    fmt_tpl(
                        tr("{0} USB latency warning(s), {1} PCIe link warning(s) across {2} devices."),
                        &[
                            &usb_warn.to_string(),
                            &pcie_warn.to_string(),
                            &total_dev.to_string(),
                        ],
                    )
                } else if any_info {
                    fmt_tpl(
                        tr("{0} USB device(s) · {1} PCIe device(s) checked (informational topology notes)."),
                        &[
                            &hw.usb_peripherals.len().to_string(),
                            &hw.pcie_devices.len().to_string(),
                        ],
                    )
                } else {
                    fmt_tpl(
                        tr("{0} USB device(s) · {1} PCIe device(s) — all on direct healthy links."),
                        &[
                            &hw.usb_peripherals.len().to_string(),
                            &hw.pcie_devices.len().to_string(),
                        ],
                    )
                }
            }
        },
        (1, "Graphics") => match &data.gpu_display {
            None => tr("Inspecting DRM adapters, Vulkan ICDs, and hardware video decode…")
                .to_string(),
            Some(gd) => {
                let real_count = gd.cards.iter().filter(|c| c.real_gpu).count();
                if real_count == 0 {
                    tr("No hardware GPU driver detected (software rendering risk).").to_string()
                } else if gd.vulkan_icds.is_empty() {
                    tr("Driver family: {0} · No Vulkan ICD JSON files found.")
                        .replace("{0}", &gd.driver_family)
                } else {
                    fmt_tpl(
                        tr("Driver: {0} · Vulkan ICDs: {1} · VA-API: {2} · NVDEC: {3}"),
                        &[
                            &gd.driver_family,
                            &gd.vulkan_icds.len().to_string(),
                            if gd.vaapi_ready { tr("Ready") } else { tr("No") },
                            if gd.nvdec_ready { tr("Ready") } else { tr("No") },
                        ],
                    )
                }
            }
        },
        (1, "VRAM") => match &data.gpu_display {
            None => tr("Scanning kernel DRM logs and GPU VRAM RAS counters…").to_string(),
            Some(gd) => {
                if !gd.vram.ok {
                    gd.vram
                        .errors
                        .iter()
                        .take(2)
                        .map(|e| translate_vram_error(e))
                        .collect::<Vec<_>>()
                        .join(" · ")
                } else {
                    tr("{0} GPU adapter(s) checked · No Xid, RAS, or GPU hang errors detected.")
                        .replace("{0}", &gd.vram.cards.len().to_string())
                }
            }
        },
        (1, "Display") => match &data.gpu_display {
            None => tr("Reading EDID, SCDC, and DPCD display link telemetry…").to_string(),
            Some(gd) => {
                let n_conn = gd.display_links.connectors.len();
                if gd.display_links.any_cable_errors {
                    tr("{0} connected display(s) · HDMI CED or DisplayPort symbol errors detected.")
                        .replace("{0}", &n_conn.to_string())
                } else if gd.display_links.any_dsc {
                    tr("{0} connected display(s) · DSC active · Cable health OK.")
                        .replace("{0}", &n_conn.to_string())
                } else {
                    tr("{0} connected display(s) · Clean uncompressed link, 0 errors.")
                        .replace("{0}", &n_conn.to_string())
                }
            }
        },
        (2, "Audio") => match &data.audio_net {
            None => tr("Checking PipeWire, WirePlumber, and default audio sink…").to_string(),
            Some(an) => {
                if an.audio.dummy_output {
                    tr("Default output is Dummy Output (auto_null): no real sound device is active.")
                        .to_string()
                } else if !an.audio.ok {
                    translate_audio_issues(&an.audio.issues)
                } else {
                    tr("Default sink: {0} · PipeWire and WirePlumber healthy.")
                        .replace("{0}", &an.audio.default_sink)
                }
            }
        },
        (2, "Bluetooth") => match &data.audio_net {
            None => tr("Inspecting kernel journal for USB Bluetooth firmware lockups…").to_string(),
            Some(an) => {
                if an.bluetooth.lockup_detected {
                    tr("Bluetooth firmware download lockup (-19) detected — full power-off required.")
                        .to_string()
                } else if !an.bluetooth.ok {
                    translate_bt_issues(&an.bluetooth.issues)
                } else {
                    tr("No Bluetooth firmware or USB radio lockups detected.").to_string()
                }
            }
        },
        (2, "Network") => match &data.audio_net {
            None => tr("Checking network interfaces, gateway route, and DNS resolvers…").to_string(),
            Some(an) => {
                if !an.network.link_ok
                    || !an.network.router_ok
                    || !an.network.dns_ok
                    || an.network.stuck_vpn_dns
                    || !an.network.ok
                {
                    translate_net_issues(&an.network.issues)
                } else {
                    fmt_tpl(
                        tr("Link up · Gateway {0} · {1} DNS server(s) · {2}"),
                        &[
                            an.network.gateway_iface.as_deref().unwrap_or(tr("active")),
                            &an.network.nameservers.len().to_string(),
                            &translate_net_status(&an.network.internet_status),
                        ],
                    )
                }
            }
        },
        (3, "Storage") => match &data.storage_mem {
            None => tr("Checking filesystem capacity, TRIM timer, NTFS mounts, and dpkg/apt…")
                .to_string(),
            Some(sm) => {
                let mut notes = sm.storage.issues.clone();
                notes.extend(sm.packages.issues.clone());
                if !notes.is_empty() {
                    translate_storage_notes(&notes)
                } else {
                    let root_s = sm
                        .storage
                        .root
                        .as_ref()
                        .map(|r| {
                            fmt_tpl(
                                tr("{0} GB free ({1}% used)"),
                                &[&format!("{:.1}", r.free_gb), &format!("{:.1}", r.used_pct)],
                            )
                        })
                        .unwrap_or_else(|| tr("root OK").to_string());
                    fmt_tpl(
                        tr("Root: {0} · TRIM: {1} · Packages OK."),
                        &[&root_s, &translate_status_word(&sm.storage.trim_timer)],
                    )
                }
            }
        },
        (3, "Memory") => match &data.storage_mem {
            None => tr("Checking EDAC hardware ECC counters, MCE logs, OOM kills, and DMI…")
                .to_string(),
            Some(sm) => {
                if !sm.ram.ok || !sm.ram.issues.is_empty() {
                    translate_ram_issues(&sm.ram.issues)
                } else {
                    let avail = sm
                        .ram
                        .available_mb
                        .map(|v| tr("{0} MB").replace("{0}", &v.to_string()))
                        .unwrap_or_else(|| tr("Unknown").to_string());
                    fmt_tpl(
                        tr("{0} MB total ({1} available) · EDAC UE=0 · OOM=0 · MCE=0."),
                        &[&sm.ram.total_mb.to_string(), &avail],
                    )
                }
            }
        },
        (4, "Shell") => match &data.shell {
            None => tr("Running nfua-shell --doctor and checking failed systemd units…")
                .to_string(),
            Some(sh) => fmt_tpl(
                tr("{0} · Failed units: {1} user / {2} system · Recent crashes: {3}."),
                &[
                    &translate_doctor_summary(&sh.doctor.summary),
                    &sh.failed_units.user.len().to_string(),
                    &sh.failed_units.system.len().to_string(),
                    &sh.crashes.len().to_string(),
                ],
            ),
        },
        (0, "Anti-Cheat") => match &data.eac {
            None => tr("Checking Secure Boot, TPM, kernel lockdown, IOMMU, kexec, and boot parameters…")
                .to_string(),
            Some(e) if e.ready => eac_summary_tr(e),
            Some(e) => {
                let names: Vec<&str> = e
                    .gates
                    .iter()
                    .filter(|g| !g.ok())
                    .map(|g| tr(g.title))
                    .collect();
                format!("{}: {}.", eac_summary_tr(e), names.join(", "))
            }
        },
        _ => canonical_detail.to_string(),
    };
    Cow::Owned(s)
}

// ---------------------------------------------------------------------------
// AppState Display Card & Table Formatters
// ---------------------------------------------------------------------------

pub fn format_history_ui(hist: &[serde_json::Value]) -> String {
    if hist.is_empty() {
        return tr("Recent watchdog/cleanup history: none yet.").into();
    }
    let mut lines = vec![tr("Recent watchdog/cleanup history:").to_string()];
    for h in hist.iter().rev() {
        let tm = h.get("time").and_then(serde_json::Value::as_str).unwrap_or("?");
        let act_raw = h.get("action").and_then(serde_json::Value::as_str).unwrap_or("?");
        let act = match act_raw {
            "notify" => tr("notify"),
            "dry_run" => tr("dry_run"),
            "close_cleanly" => tr("close_cleanly"),
            other => other,
        };
        let detail = h
            .get("app")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| h.get("found").map(|v| v.to_string()))
            .unwrap_or_default();
        lines.push(format!("{tm} — {act} ({detail})"));
    }
    lines.join("\n")
}

pub fn format_proc_summary_ui(proc: &ProcessScan) -> String {
    if is_uk() {
        let mut parts = vec![
            format!(
                "{} {} прихованих GPU-процесів",
                proc.stuck_gpu.len(),
                uk_plural(proc.stuck_gpu.len() as i64, "завислий", "завислі", "завислих")
            ),
            format!(
                "{} {} Wine/Proton",
                proc.orphans.len(),
                uk_plural(
                    proc.orphans.len() as i64,
                    "осиротілий помічник",
                    "осиротілі помічники",
                    "осиротілих помічників"
                )
            ),
        ];
        if proc.is_laptop {
            parts.push(format!(
                "{} {} із частими пробудженнями",
                proc.high_wakeup.len(),
                uk_plural(proc.high_wakeup.len() as i64, "процес", "процеси", "процесів")
            ));
        }
        if !proc.ignore_list.is_empty() {
            parts.push(tr("ignored: {0}").replace("{0}", &proc.ignore_list.join(", ")));
        }
        return parts.join(" · ");
    }

    let mut parts = vec![
        tr("{0} stuck hidden GPU process(es)").replace("{0}", &proc.stuck_gpu.len().to_string()),
        tr("{0} orphaned Wine/Proton helper(s)").replace("{0}", &proc.orphans.len().to_string()),
    ];
    if proc.is_laptop {
        parts.push(
            tr("{0} high-wakeup process(es)").replace("{0}", &proc.high_wakeup.len().to_string()),
        );
    }
    if !proc.ignore_list.is_empty() {
        parts.push(tr("ignored: {0}").replace("{0}", &proc.ignore_list.join(", ")));
    }
    parts.join(" · ")
}

pub fn translate_proc_reason(r: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(r);
    }
    let exact = tr_dyn_or(r);
    if exact.as_ref() != r {
        return exact;
    }
    if let Some(rest) = r.strip_prefix("idle ") {
        if let Some((min, _)) = rest.split_once(" min (<=2% CPU)") {
            return Cow::Owned(tr("idle {0} min (<=2% CPU)").replace("{0}", min));
        }
    }
    Cow::Borrowed(r)
}

pub fn format_hw_rows_ui(hw_aud: &HwAuditScan) -> Vec<[String; 4]> {
    let mut rows = Vec::new();
    for u in &hw_aud.usb_peripherals {
        let status = if u.issues.is_empty() {
            tr("Clean").to_string()
        } else if is_en() {
            u.issues.join(", ")
        } else {
            u.issues
                .iter()
                .map(|i| translate_usb_issue(i))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let advice = if is_en() {
            u.advice.clone()
        } else {
            translate_usb_advice(&u.advice)
        };
        let ctrl = if is_en() {
            u.controller_label.clone()
        } else {
            translate_ctrl_label(&u.controller_label)
        };
        rows.push([u.name.clone(), ctrl, status, advice]);
    }
    for p in &hw_aud.pcie_devices {
        let note = if is_en() {
            p.note.clone()
        } else {
            translate_pcie_note(&p.note)
        };
        let adv = if p.advice.is_empty() {
            tr("Healthy link").to_string()
        } else if is_en() {
            p.advice.clone()
        } else {
            translate_pcie_advice(&p.advice)
        };
        rows.push([format!("{} ({})", p.dev_type, p.driver), p.bdf.clone(), note, adv]);
    }
    rows
}

pub fn format_gpu_info_ui(gd: &GpuDisplayScan) -> String {
    let card_names = if gd.cards.is_empty() {
        tr("None").to_string()
    } else {
        gd.cards
            .iter()
            .map(|c| {
                let cname = if is_en() {
                    Cow::Borrowed(c.name.as_str())
                } else {
                    tr_dyn_or(&c.name)
                };
                let drv = if c.driver.is_empty() {
                    tr("none")
                } else {
                    c.driver.as_str()
                };
                format!("{cname} ({drv})")
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let comp = match gd.compositor_on {
        Some(true) => tr("ON"),
        Some(false) => tr("OFF"),
        None => tr("Unknown"),
    };
    let av1 = if is_en() {
        gd.av1_status.clone()
    } else {
        gd.av1_status
            .replace(
                "AV1 hardware decode supported (VA-API)",
                tr("AV1 hardware decode supported (VA-API)"),
            )
            .replace(
                "VA-API active (no AV1 profile reported)",
                tr("VA-API active (no AV1 profile reported)"),
            )
            .replace("Check via vainfo/NVDEC", tr("Check via vainfo/NVDEC"))
    };
    let mut lines = vec![
        fmt_tpl(
            tr("Cards: {0} | Driver family: {1} | Hybrid dual-GPU: {2}"),
            &[
                &card_names,
                &gd.driver_family,
                if gd.hybrid_dual_gpu { tr("Yes") } else { tr("No") },
            ],
        ),
        fmt_tpl(
            tr("VA-API: {0} | NVDEC: {1} | {2}"),
            &[
                if gd.vaapi_ready { tr("Ready") } else { tr("No") },
                if gd.nvdec_ready { tr("Ready") } else { tr("No") },
                &av1,
            ],
        ),
        fmt_tpl(
            tr("Vulkan ICDs: {0} | 32-bit multiarch libs: {1} | Controller udev rules: {2} | Compositor: {3} | Scale: {4}x"),
            &[
                &gd.vulkan_icds.len().to_string(),
                if gd.has_32bit_libs { tr("Present") } else { tr("Missing") },
                if gd.controller_udev_rules { tr("Present") } else { tr("Missing") },
                comp,
                &format!("{:.1}", gd.shell_scale),
            ],
        ),
    ];
    if !gd.issues.is_empty() {
        let iss: Vec<String> = if is_en() {
            gd.issues.clone()
        } else {
            gd.issues.iter().map(|i| translate_gpu_issue(i)).collect()
        };
        lines.push(tr("Issues: {0}").replace("{0}", &iss.join("; ")));
    }
    lines.join("\n")
}

pub fn format_vram_ui(gd: &GpuDisplayScan) -> String {
    let mut vlines = Vec::new();
    for vc in &gd.vram.cards {
        if !vc.state.is_empty() && vc.state != "awake" {
            let st = if is_en() {
                vc.state.clone()
            } else {
                translate_status_word(&vc.state)
            };
            vlines.push(format!("{}: {st}", vc.name));
        } else {
            let tot = vc
                .vram_total_mb
                .map(|v| tr("{0} MB").replace("{0}", &v.to_string()))
                .unwrap_or_else(|| tr("Unknown").to_string());
            let usd = vc
                .vram_used_mb
                .map(|v| tr("{0} MB").replace("{0}", &v.to_string()))
                .unwrap_or_else(|| "?".into());
            let ue = vc
                .ras_ue
                .map(|v| v.to_string())
                .unwrap_or_else(|| tr("n/a").to_string());
            let ce = vc
                .ras_ce
                .map(|v| v.to_string())
                .unwrap_or_else(|| tr("n/a").to_string());
            vlines.push(fmt_tpl(
                tr("{0}: VRAM {1} used / {2} total (RAS UE={3} CE={4})"),
                &[&vc.name, &usd, &tot, &ue, &ce],
            ));
        }
    }
    if !gd.vram.errors.is_empty() {
        let errs: Vec<String> = if is_en() {
            gd.vram.errors.clone()
        } else {
            gd.vram.errors.iter().map(|e| translate_vram_error(e)).collect()
        };
        vlines.push(tr("Kernel/VRAM Errors: {0}").replace("{0}", &errs.join(" | ")));
    } else {
        vlines.push(
            tr("Tier 1 kernel/DRM VRAM scan: No Xid, RAS, or GPU hang errors detected.")
                .to_string(),
        );
    }
    vlines.join("\n")
}

pub fn format_vram_test_result_ui(res: &QuickVramTestResult) -> String {
    if !res.ran {
        if is_en() {
            return res.skipped_reason.clone();
        }
        return translate_vram_skip(&res.skipped_reason);
    }
    let ren = res.renderer.as_deref().unwrap_or(tr("GPU"));
    if res.ok {
        fmt_tpl(
            tr("PASSED ({0}): tested {1} MB VRAM buffer patterns with 0 errors."),
            &[ren, &res.tested_mb.unwrap_or(0).to_string()],
        )
    } else {
        fmt_tpl(
            tr("FAILED ({0}): {1} mismatch(es) detected during VRAM pattern test!"),
            &[ren, &res.mismatches.unwrap_or(0).to_string()],
        )
    }
}

pub fn format_disp_rows_ui(gd: &GpuDisplayScan) -> Vec<[String; 5]> {
    gd.display_links
        .connectors
        .iter()
        .map(|c| {
            let (mode, link, dsc, cable) = if is_en() {
                (
                    c.mode.clone(),
                    c.link.clone(),
                    c.dsc_state.clone(),
                    c.cable_health.clone(),
                )
            } else {
                (
                    translate_status_word(&c.mode),
                    c.link
                        .replace("lanes", tr("lanes"))
                        .replace("Active link", tr("Active link"))
                        .replace("Unknown", tr("Unknown"))
                        .replace("Legacy HDMI", tr("Legacy HDMI"))
                        .replace("EDID max", tr("EDID max")),
                    tr_dyn_or(&c.dsc_state).into_owned(),
                    translate_cable(&c.cable_health),
                )
            };
            [
                format!("{} ({})", c.connector, c.monitor),
                mode,
                link,
                dsc,
                cable,
            ]
        })
        .collect()
}

pub fn format_audio_ui(an: &AudioNetScan) -> String {
    let svcs = if an.audio.services.is_empty() {
        tr("none checked").to_string()
    } else {
        an.audio
            .services
            .iter()
            .map(|(k, v)| {
                let sv = if is_en() {
                    v.clone()
                } else {
                    translate_status_word(v)
                };
                format!("{k}={sv}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut alines = vec![
        fmt_tpl(
            tr("Default sink: {0} | Dummy Output: {1}"),
            &[
                &an.audio.default_sink,
                if an.audio.dummy_output {
                    tr("YES (Problem)")
                } else {
                    tr("No")
                },
            ],
        ),
        tr("Services: {0}").replace("{0}", &svcs),
    ];
    if !an.audio.issues.is_empty() {
        let iss = if is_en() {
            an.audio.issues.join(" ")
        } else {
            translate_audio_issues(&an.audio.issues)
        };
        alines.push(tr("Issues: {0}").replace("{0}", &iss));
    }
    alines.join("\n")
}

pub fn format_bt_ui(an: &AudioNetScan) -> String {
    let mut blines = if an.bluetooth.ok {
        vec![tr("Bluetooth controller: OK (no firmware download lockup detected)").to_string()]
    } else {
        vec![tr("Bluetooth controller: Firmware download lockup (-19) detected").to_string()]
    };
    if !an.bluetooth.issues.is_empty() {
        let iss = if is_en() {
            an.bluetooth.issues.join(" ")
        } else {
            translate_bt_issues(&an.bluetooth.issues)
        };
        blines.push(tr("Issues: {0}").replace("{0}", &iss));
    }
    if !an.bluetooth.tip.is_empty() {
        let tip = if is_en() {
            an.bluetooth.tip.clone()
        } else {
            translate_bt_tip(&an.bluetooth.tip)
        };
        blines.push(tr("Recovery tip: {0}").replace("{0}", &tip));
    }
    blines.join("\n")
}

pub fn format_net_ui(an: &AudioNetScan) -> String {
    let vpn_tag = if an.network.stuck_vpn_dns {
        format!(" {}", tr("[Stuck VPN DNS detected!]"))
    } else {
        String::new()
    };
    let net_status = if is_en() {
        an.network.internet_status.clone()
    } else {
        translate_net_status(&an.network.internet_status)
    };
    let mut nlines = vec![
        fmt_tpl(
            tr("1. Link: {0} ({1} interface(s))"),
            &[
                if an.network.link_ok { tr("OK") } else { tr("DOWN") },
                &an.network.interfaces.len().to_string(),
            ],
        ),
        fmt_tpl(
            tr("2. Router/Gateway: {0} ({1})"),
            &[
                if an.network.router_ok { tr("OK") } else { tr("Missing") },
                an.network.gateway_iface.as_deref().unwrap_or(tr("none")),
            ],
        ),
        fmt_tpl(
            tr("3. DNS: {0} ({1} server(s)){2}"),
            &[
                if an.network.dns_ok { tr("OK") } else { tr("Missing") },
                &an.network.nameservers.len().to_string(),
                &vpn_tag,
            ],
        ),
        tr("4. Internet: {0}").replace("{0}", &net_status),
    ];
    if !an.network.issues.is_empty() {
        let iss = if is_en() {
            an.network.issues.join(" ")
        } else {
            translate_net_issues(&an.network.issues)
        };
        nlines.push(tr("Issues: {0}").replace("{0}", &iss));
    }
    nlines.join("\n")
}

pub fn format_storage_ui(sm: &StorageMemScan) -> String {
    let mut slines = Vec::new();
    if let Some(ref rf) = sm.storage.root {
        slines.push(fmt_tpl(
            tr("Root (/): {0} GB free ({1}% used)"),
            &[&format!("{:.2}", rf.free_gb), &format!("{:.1}", rf.used_pct)],
        ));
    }
    if let Some(ref ef) = sm.storage.efi {
        slines.push(fmt_tpl(
            tr("EFI (/boot/efi): {0} MB free ({1}% used)"),
            &[&ef.free_mb.to_string(), &format!("{:.1}", ef.used_pct)],
        ));
    }
    let trim_st = if is_en() {
        sm.storage.trim_timer.clone()
    } else {
        translate_status_word(&sm.storage.trim_timer)
    };
    slines.push(fmt_tpl(
        tr("SSD TRIM timer: {0} | NVMe devices: {1} | Read-only NTFS mounts: {2}"),
        &[
            &trim_st,
            &sm.storage.nvme.len().to_string(),
            &sm.storage.ntfs_ro.len().to_string(),
        ],
    ));
    if !sm.storage.smart.is_empty() {
        let s = sm
            .storage
            .smart
            .iter()
            .map(|x| {
                let wear = if is_en() {
                    x.wear.clone()
                } else {
                    tr_dyn_or(&x.wear).into_owned()
                };
                fmt_tpl(
                    tr("{0} ({1}, wear {2})"),
                    &[
                        &x.device,
                        if x.healthy { tr("OK") } else { tr("WARN") },
                        &wear,
                    ],
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        slines.push(tr("SMART: {0}").replace("{0}", &s));
    }
    slines.push(
        tr("Packages (dpkg --audit / apt check): {0}").replace(
            "{0}",
            if sm.packages.ok {
                tr("OK")
            } else {
                tr("Needs Repair")
            },
        ),
    );
    let mut all_notes = sm.storage.issues.clone();
    all_notes.extend(sm.packages.issues.clone());
    if !all_notes.is_empty() {
        let notes = if is_en() {
            all_notes.join(" ")
        } else {
            translate_storage_notes(&all_notes)
        };
        slines.push(tr("Notes: {0}").replace("{0}", &notes));
    }
    slines.join("\n")
}

pub fn format_ram_ui(sm: &StorageMemScan) -> String {
    let avail = sm
        .ram
        .available_mb
        .map(|v| tr("{0} MB").replace("{0}", &v.to_string()))
        .unwrap_or_else(|| tr("Unknown").to_string());
    let ch = tr_dyn_or(&sm.ram.dmi.channel_mode);
    let mut rlines = vec![
        fmt_tpl(
            tr("Total RAM: {0} MB | Available: {1} | Channel mode: {2}"),
            &[&sm.ram.total_mb.to_string(), &avail, &ch],
        ),
        fmt_tpl(
            tr("Tier 1 Health: EDAC CE={0} UE={1} | OOM kills={2} | MCE logs={3} | Boot memtest86+: {4}"),
            &[
                &sm.ram.edac_ce.to_string(),
                &sm.ram.edac_ue.to_string(),
                &sm.ram.oom_kills.to_string(),
                &sm.ram.mce_errors.len().to_string(),
                sm.ram.memtest_entry.as_deref().unwrap_or(tr("Not installed")),
            ],
        ),
    ];
    if !sm.ram.issues.is_empty() {
        let iss = if is_en() {
            sm.ram.issues.join(" ")
        } else {
            translate_ram_issues(&sm.ram.issues)
        };
        rlines.push(tr("Warnings: {0}").replace("{0}", &iss));
    }
    rlines.join("\n")
}

pub fn format_ram_test_result_ui(res: &QuickRamTestResult) -> String {
    if is_en() {
        return res.message.clone();
    }
    let m = res.message.as_str();
    let exact = tr_dyn_or(m);
    if exact.as_ref() != m {
        return exact.into_owned();
    }
    if m.starts_with("Skipped: available RAM is unknown or 0 MB (") {
        return tr("Skipped: available RAM is unknown or 0 MB.").to_string();
    }
    if let Some(rest) = m.strip_prefix("Skipped: available RAM (") {
        if let Some((mb, _)) = rest.split_once(" MB) is below safe headroom.") {
            return tr("Skipped: available RAM ({0} MB) is below safe headroom.").replace("{0}", mb);
        }
    }
    if let Some(rest) = m.strip_prefix("Passed (") {
        if let Some((mb, _)) = rest.split_once(" MB tested, 0 bit errors).") {
            return tr("Passed ({0} MB tested, 0 bit errors).").replace("{0}", mb);
        }
    }
    if let Some(rest) = m.strip_prefix("FAILED: ") {
        if let Some((errs, tail)) = rest.split_once(" bit mismatch(es) in ") {
            if let Some(mb) = tail.strip_suffix(" MB live test!") {
                return fmt_tpl(
                    tr("FAILED: {0} bit mismatch(es) in {1} MB live test!"),
                    &[errs, mb],
                );
            }
        }
    }
    m.to_string()
}

pub fn format_shell_ui(sh: &ShellScan) -> String {
    let none = tr("none");
    let fmt_list = |v: &[String]| -> String {
        if v.is_empty() {
            none.to_string()
        } else {
            v.join(", ")
        }
    };
    let doc_summary = if is_en() {
        sh.doctor.summary.clone()
    } else {
        translate_doctor_summary(&sh.doctor.summary)
    };
    [
        tr("nfua-shell --doctor: {0}").replace("{0}", &doc_summary),
        fmt_tpl(
            tr("Failed systemd units: user={0} | system={1}"),
            &[
                &fmt_list(&sh.failed_units.user),
                &fmt_list(&sh.failed_units.system),
            ],
        ),
        tr("Stopped shell residents: {0}")
            .replace("{0}", &fmt_list(&sh.doctor.stopped_residents)),
        tr("Recent crash logs (~/.cache/nfua/*/crash.log): {0} app(s)")
            .replace("{0}", &sh.crashes.len().to_string()),
    ]
    .join("\n")
}

// ---------------------------------------------------------------------------
// Full PC Checkup (`checkup_ui.rs`) UI Boundary Formatting
// ---------------------------------------------------------------------------

pub fn checkup_about_total(secs: u64) -> String {
    tr("About {0} s in total · CPU, RAM and GPU burns stop at their thermal limits")
        .replace("{0}", &secs.to_string())
}

pub fn checkup_step_label_tr(index: usize) -> String {
    let title = checkup::STEPS.get(index).map_or("", |s| tr(s.title));
    fmt_tpl(
        tr("Step {0}/{1}: {2}..."),
        &[&(index + 1).to_string(), &STEP_COUNT.to_string(), title],
    )
}

pub fn checkup_live_tr(live: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(live);
    }
    let exact = tr_dyn_or(live);
    if exact.as_ref() != live {
        return exact;
    }
    let s = live
        .replace(" · CPU ", &format!(" · {} ", tr("CPU")))
        .replace(" · GPU ", &format!(" · {} ", tr("GPU")))
        .replace(" pass(es)", &format!(" {}", tr("pass(es)")))
        .replace(" error(s)", &format!(" {}", tr("error(s)")))
        .replace(" GiB", &format!(" {}", tr("GiB")));
    Cow::Owned(s)
}

pub fn checkup_elapsed_tr(mmss: &str) -> String {
    tr("Elapsed {0}").replace("{0}", mmss)
}

pub fn checkup_sandbox_note(secs: u64) -> String {
    tr("Safe sandbox: started from an agent session, test harness, or read-only mode — burns are capped at {0} s and the GPU stress step is skipped.")
        .replace("{0}", &secs.to_string())
}

pub fn checkup_chip_status_tr(s: Status) -> &'static str {
    tr(s.pill())
}

pub fn checkup_short_chip_tr(id: &str) -> &'static str {
    let key = match id {
        "display" => "Display",
        "usb" => "USB",
        "mouse" => "Mouse",
        "cpu" => "CPU",
        "ram" => "RAM",
        "gpu" => "GPU",
        _ => "Disk · Net",
    };
    tr(key)
}

pub fn checkup_verdict_tr(r: &Report) -> String {
    if is_en() {
        return r.headline.clone();
    }
    match r.overall {
        Overall::Critical => {
            if is_uk() {
                format!(
                    "ВИЯВЛЕНО {} {} — РЕКОМЕНДОВАНО ВИПРАВИТИ",
                    r.issues,
                    uk_plural(
                        r.issues as i64,
                        "КРИТИЧНУ ПРОБЛЕМУ",
                        "КРИТИЧНІ ПРОБЛЕМИ",
                        "КРИТИЧНИХ ПРОБЛЕМ"
                    )
                )
            } else {
                tr("{0} CRITICAL ISSUE(S) FOUND — FIX RECOMMENDED")
                    .replace("{0}", &r.issues.to_string())
            }
        }
        Overall::Attention => {
            if is_uk() {
                format!(
                    "{} {} УВАГИ — ДИВ. ПІДКАЗКИ НИЖЧЕ",
                    r.warnings,
                    uk_plural(
                        r.warnings as i64,
                        "ПУНКТ ПОТРЕБУЄ",
                        "ПУНКТИ ПОТРЕБУЮТЬ",
                        "ПУНКТІВ ПОТРЕБУЮТЬ"
                    )
                )
            } else {
                tr("{0} ITEM(S) NEED ATTENTION — SEE HINTS BELOW")
                    .replace("{0}", &r.warnings.to_string())
            }
        }
        Overall::Stopped => {
            let ran = r.results.len().saturating_sub(r.skipped);
            fmt_tpl(
                tr("CHECKUP STOPPED — {0}/{1} STEPS COMPLETED"),
                &[&ran.to_string(), &STEP_COUNT.to_string()],
            )
        }
        Overall::AllClear => {
            if r.skipped > 0 {
                fmt_tpl(
                    tr("ALL CLEAR — PC IS ESPORTS READY ({0}/{1} passed · {2} skipped)"),
                    &[
                        &r.passed.to_string(),
                        &STEP_COUNT.to_string(),
                        &r.skipped.to_string(),
                    ],
                )
            } else {
                fmt_tpl(
                    tr("ALL CLEAR — PC IS ESPORTS READY ({0}/{1} passed)"),
                    &[&r.passed.to_string(), &STEP_COUNT.to_string()],
                )
            }
        }
    }
}

pub fn checkup_checking_head(done: usize) -> String {
    fmt_tpl(
        tr("CHECKING — {0}/{1} STEPS DONE"),
        &[&done.to_string(), &STEP_COUNT.to_string()],
    )
}

pub fn checkup_summary_sub(r: &Report) -> String {
    let quick_tail = if r.quick {
        format!(" · {}", tr("quick mode"))
    } else {
        String::new()
    };
    if is_uk() {
        format!(
            "{} пройдено · {} {} · {} {} · {} пропущено · завершено за {:.1} с{quick_tail}",
            r.passed,
            r.warnings,
            uk_plural(r.warnings as i64, "попередження", "попередження", "попереджень"),
            r.issues,
            uk_plural(r.issues as i64, "проблема", "проблеми", "проблем"),
            r.skipped,
            r.elapsed_s
        )
    } else {
        let w_str = if r.warnings == 1 {
            tr("{0} warning").replace("{0}", &r.warnings.to_string())
        } else {
            tr("{0} warnings").replace("{0}", &r.warnings.to_string())
        };
        let i_str = if r.issues == 1 {
            tr("{0} issue").replace("{0}", &r.issues.to_string())
        } else {
            tr("{0} issues").replace("{0}", &r.issues.to_string())
        };
        format!(
            "{}{quick_tail}",
            fmt_tpl(
                tr("{0} passed · {1} · {2} · {3} skipped · finished in {4} s"),
                &[
                    &r.passed.to_string(),
                    &w_str,
                    &i_str,
                    &r.skipped.to_string(),
                    &format!("{:.1}", r.elapsed_s),
                ],
            )
        )
    }
}

pub fn checkup_where_to_look(advice: &str) -> String {
    if advice.is_empty() {
        return String::new();
    }
    tr("Where to look: {0}").replace("{0}", &checkup_advice_tr(advice))
}

pub fn checkup_metrics_tr(metrics: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(metrics);
    }
    let exact = tr_dyn_or(metrics);
    if exact.as_ref() != metrics {
        return exact;
    }
    let s = metrics
        .replace("Active link", tr("Active link"))
        .replace("Unknown", tr("Unknown"))
        .replace("Uncompressed", tr("Uncompressed"))
        .replace("DSC Active", tr("DSC Active"))
        .replace("Hz unknown", tr("Hz unknown"))
        .replace(" (max ", &format!(" ({} ", tr("max")))
        .replace(" Hz", &format!(" {}", tr("Hz")))
        .replace("Gbps", tr("Gbps"))
        .replace("Mbps", tr("Mbps"))
        .replace("Hz capable", tr("Hz capable"))
        .replace("Always Awake", tr("Always Awake"))
        .replace("Autosuspend On", tr("Autosuspend On"))
        .replace("via hub", tr("via hub"))
        .replace("CPU-Direct", tr("CPU-Direct"))
        .replace("Chipset", tr("Chipset"))
        .replace("Integrated", tr("Integrated"))
        .replace("Adaptive", tr("Adaptive"))
        .replace("Flat", tr("Flat"))
        .replace(" · speed ", &format!(" · {} ", tr("speed")))
        .replace(" threads", &format!(" {}", tr("threads")))
        .replace(" checksum error(s)", &format!(" {}", tr("checksum error(s)")))
        .replace(" MCE · peak ", &format!(" MCE · {} ", tr("peak")))
        .replace(" pattern pass(es)", &format!(" {}", tr("pattern pass(es)")))
        .replace(" GB/s", &format!(" {}", tr("GB/s")))
        .replace(" GiB", &format!(" {}", tr("GiB")))
        .replace(" bit flip(s)", &format!(" {}", tr("bit flip(s)")))
        .replace("sandbox caps", tr("sandbox caps"))
        .replace("renderer unknown", tr("renderer unknown"))
        .replace(" peak ", &format!(" {} ", tr("peak")))
        .replace("drive(s) healthy", tr("drive(s) healthy"))
        .replace("drive(s) FAILING", tr("drive(s) FAILING"))
        .replace("Network down", tr("Network down"))
        .replace("Link up", tr("Link up"))
        .replace(" · DNS ok", &format!(" · {}", tr("DNS ok")))
        .replace("Router ", &format!("{} ", tr("Router")))
        .replace(" · jitter ", &format!(" · {} ", tr("jitter")))
        .replace(" · Anti-Cheat ", &format!(" · {} ", tr("Anti-Cheat")));
    Cow::Owned(s)
}

pub fn checkup_advice_tr(advice: &str) -> Cow<'_, str> {
    if is_en() || advice.is_empty() {
        return Cow::Borrowed(advice);
    }
    if advice.contains("; ") {
        let translated = advice
            .split("; ")
            .map(translate_checkup_advice_clause)
            .collect::<Vec<_>>()
            .join("; ");
        return Cow::Owned(translated);
    }
    Cow::Owned(translate_checkup_advice_clause(advice))
}

fn translate_checkup_advice_clause(clause: &str) -> String {
    let exact = tr_dyn_or(clause);
    if exact.as_ref() != clause {
        return exact.into_owned();
    }
    if let Some(e) = clause.strip_prefix("GPU burn could not run: ") {
        return tr("GPU burn could not run: {0}").replace("{0}", e);
    }
    if let Some((dev, rest)) = clause.split_once(" runs at ") {
        if let Some((cur, rest2)) = rest.split_once(" Hz but supports ") {
            if let Some(max_hz) = rest2.strip_suffix(" Hz: raise the refresh rate") {
                return fmt_tpl(
                    tr("{0} runs at {1} Hz but supports {2} Hz: raise the refresh rate"),
                    &[dev, cur, max_hz],
                );
            }
        }
    }
    if let Some((dev, rest)) = clause.split_once(" logged ") {
        if let Some(n) = rest.strip_suffix(" link errors: reseat or replace the cable") {
            return fmt_tpl(
                tr("{0} logged {1} link errors: reseat or replace the cable"),
                &[dev, n],
            );
        }
    }
    if let Some(dev) = clause.strip_suffix(" sits behind a hub: plug it straight into a rear root port") {
        return tr("{0} sits behind a hub: plug it straight into a rear root port")
            .replace("{0}", dev);
    }
    if let Some((dev, rest)) = clause.split_once(" is capped at ") {
        if let Some(spd) = rest.strip_suffix(" (1000 Hz max)") {
            return fmt_tpl(tr("{0} is capped at {1} (1000 Hz max)"), &[dev, spd]);
        }
    }
    if let Some(dev) = clause.strip_suffix(" has USB autosuspend on: set it Always Awake") {
        return tr("{0} has USB autosuspend on: set it Always Awake").replace("{0}", dev);
    }
    if let Some(dev) = clause.strip_suffix(" has no raw HID (hidraw) access for its config tools") {
        return tr("{0} has no raw HID (hidraw) access for its config tools").replace("{0}", dev);
    }
    if let Some((dev, bus)) =
        clause.split_once(" shares its controller with audio / webcam / hub traffic: move it to Bus ")
    {
        return fmt_tpl(
            tr("{0} shares its controller with audio / webcam / hub traffic: move it to Bus {1}"),
            &[dev, bus],
        );
    }
    if let Some(dev) = clause.strip_suffix(" uses adaptive acceleration: switch to Flat") {
        return tr("{0} uses adaptive acceleration: switch to Flat").replace("{0}", dev);
    }
    if let Some((dev, rest)) = clause.split_once(" speed is ") {
        if let Some(spd) = rest.strip_suffix(": set it to 0.00 for true 1:1") {
            return fmt_tpl(tr("{0} speed is {1}: set it to 0.00 for true 1:1"), &[dev, spd]);
        }
    }
    if let Some(rest) = clause.strip_prefix("CPU reached ") {
        if let Some(val) = rest.strip_suffix(": improve cooling") {
            return tr("CPU reached {0}: improve cooling").replace("{0}", val);
        }
    }
    if let Some(rest) = clause.strip_prefix("GPU reached ") {
        if let Some(val) = rest.strip_suffix(": improve case airflow") {
            return tr("GPU reached {0}: improve case airflow").replace("{0}", val);
        }
    }
    if let Some(rest) = clause.strip_prefix("SMART reports failing drive(s): ") {
        if let Some(devs) = rest.strip_suffix(" — back up now") {
            return tr("SMART reports failing drive(s): {0} — back up now").replace("{0}", devs);
        }
    }
    if let Some(rest) = clause.strip_prefix("Router jitter ") {
        if let Some(val) = rest.strip_suffix(": prefer a wired link or a less busy Wi-Fi channel") {
            return tr("Router jitter {0}: prefer a wired link or a less busy Wi-Fi channel")
                .replace("{0}", val);
        }
    }
    if let Some(rest) = clause.strip_prefix("Anti-Cheat readiness ") {
        if let Some(val) = rest.strip_suffix(": open the checklist for the missing items") {
            return tr("Anti-Cheat readiness {0}: open the checklist for the missing items")
                .replace("{0}", val);
        }
    }
    clause.to_string()
}

pub fn checkup_start_err_tr(err: &str) -> String {
    if is_en() {
        return err.to_string();
    }
    if let Some(e) = err.strip_prefix("Could not start the checkup: ") {
        tr("Could not start the checkup: {0}").replace("{0}", e)
    } else if let Some(e) = err.strip_prefix("Could not open Settings (") {
        tr("Could not open Settings ({0}").replace("{0}", e)
    } else {
        err.to_string()
    }
}

// ---------------------------------------------------------------------------
// Stress & Stability (`stress_ui.rs`) UI Boundary Formatting
// ---------------------------------------------------------------------------

pub fn stress_mode_subtitle(idx: usize) -> &'static str {
    let key = match idx {
        0 => "Per-core checksum burn",
        1 => "4-pattern bit-flip verify",
        2 => "Offscreen shader burn",
        _ => "CPU + GPU together",
    };
    tr(key)
}

pub fn stress_cutoff_hint(kind: StressKind, cpu_c: f32, gpu_c: f32) -> String {
    match kind {
        StressKind::Cpu | StressKind::Ram => {
            tr("CPU cutoff {0} °C").replace("{0}", &format!("{cpu_c:.0}"))
        }
        StressKind::Gpu => tr("GPU cutoff {0} °C").replace("{0}", &format!("{gpu_c:.0}")),
        StressKind::Power => fmt_tpl(
            tr("CPU cutoff {0} °C · GPU cutoff {1} °C"),
            &[&format!("{cpu_c:.0}"), &format!("{gpu_c:.0}")],
        ),
    }
}

pub fn stress_sandbox_note(secs: u64, threads: usize, ram_mib: u64) -> String {
    fmt_tpl(
        tr("Safe sandbox: started from an agent session, test harness, or read-only mode — runs are capped at {0} s, {1} CPU threads and {2} MiB RAM, and the GPU is not loaded."),
        &[&secs.to_string(), &threads.to_string(), &ram_mib.to_string()],
    )
}

pub fn stress_tile_cutoff(cutoff: f32) -> String {
    tr("cutoff {0} °C").replace("{0}", &format!("{cutoff:.0}"))
}

pub fn stress_tile_peak_cutoff(peak: &str, cutoff: f32) -> String {
    fmt_tpl(
        tr("peak {0} · cutoff {1}"),
        &[peak, &format!("{cutoff:.0}")],
    )
}

pub fn stress_tile_pinned(pinned: usize) -> String {
    tr("{0} pinned to their core").replace("{0}", &pinned.to_string())
}

pub fn stress_tile_threads(threads: usize) -> String {
    if is_uk() {
        format!(
            "{threads} {}",
            uk_plural(threads as i64, "потік", "потоки", "потоків")
        )
    } else {
        tr("{0} threads").replace("{0}", &threads.to_string())
    }
}

pub fn stress_renderer_kind_tr(software: bool) -> &'static str {
    if software {
        tr("Software")
    } else if is_uk() {
        "Апаратний"
    } else {
        tr("Hardware")
    }
}

pub fn stress_throttle_val_tr(r: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(r);
    }
    let s = r
        .replace("power cap", tr("power cap"))
        .replace("hardware slowdown", tr("hardware slowdown"))
        .replace("thermal (software)", tr("thermal (software)"))
        .replace("thermal (hardware)", tr("thermal (hardware)"))
        .replace("power brake", tr("power brake"))
        .replace("display clock", tr("display clock"));
    Cow::Owned(s)
}

pub fn stress_error_banner_head(n: u64) -> String {
    if is_uk() {
        format!(
            "ВИЯВЛЕНО {n} {}",
            uk_plural(n as i64, "ПОМИЛКУ", "ПОМИЛКИ", "ПОМИЛОК")
        )
    } else if n == 1 {
        tr("{0} ERROR DETECTED").replace("{0}", &n.to_string())
    } else {
        tr("{0} ERRORS DETECTED").replace("{0}", &n.to_string())
    }
}

pub fn stress_mce_detail(n: u64) -> String {
    tr("The kernel logged {0} new machine-check / ECC event(s) during the run.")
        .replace("{0}", &n.to_string())
}

pub fn stress_running_detail(kind: StressKind) -> String {
    tr("{0} running — every result matches its reference so far.").replace("{0}", tr(kind.label()))
}

pub fn stress_reason_tr(reason: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(reason);
    }
    let exact = tr_dyn_or(reason);
    if exact.as_ref() != reason {
        return exact;
    }
    if let Some(rest) = reason.strip_prefix("Stopped safely: CPU hit ") {
        if let Some(t) = rest.strip_suffix(" °C thermal limit") {
            return Cow::Owned(
                tr("Stopped safely: CPU hit {0} °C thermal limit").replace("{0}", t),
            );
        }
    }
    if let Some(rest) = reason.strip_prefix("Stopped safely: GPU hit ") {
        if let Some(t) = rest.strip_suffix(" °C thermal limit") {
            return Cow::Owned(
                tr("Stopped safely: GPU hit {0} °C thermal limit").replace("{0}", t),
            );
        }
    }
    if let Some(dur) = reason.strip_prefix("Completed: ") {
        if let Some(d) = dur.strip_suffix(" duration reached") {
            let d_tr = d
                .replace(" min", &format!(" {}", tr("min")))
                .replace(" s", &format!(" {}", tr("s")));
            return Cow::Owned(tr("Completed: {0} duration reached").replace("{0}", &d_tr));
        }
    }
    if let Some(e) = reason.strip_prefix("GPU burn could not run: ") {
        return Cow::Owned(tr("GPU burn could not run: {0}").replace("{0}", e));
    }
    if let Some(rest) = reason.strip_prefix("Core #") {
        return Cow::Owned(
            tr("Core #{0}")
                .replace("{0}", rest)
                .replace("checksum mismatch in batch", tr("checksum mismatch in batch"))
                .replace("expected", tr("expected"))
                .replace("got", tr("got")),
        );
    }
    if let Some(rest) = reason.strip_prefix("RAM bit flip — ") {
        return Cow::Owned(tr("RAM bit flip — {0}").replace("{0}", rest));
    }
    Cow::Borrowed(reason)
}

pub fn stress_note_tr(note: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(note);
    }
    if note == "GPU half of the power burn skipped in this session." {
        return Cow::Borrowed(tr("GPU half of the power burn skipped in this session."));
    }
    if note.starts_with("Sandbox caps: ") {
        return Cow::Owned(stress_sandbox_note(
            stress::SANDBOX_MAX_SECS,
            stress::SANDBOX_MAX_THREADS,
            stress::SANDBOX_MAX_RAM_BYTES / (1024 * 1024),
        ));
    }
    Cow::Borrowed(note)
}

pub fn stress_banner_state_tr(running: bool, mmss: &str) -> String {
    if running {
        tr("RUNNING · {0}").replace("{0}", mmss)
    } else {
        tr("FINISHED · {0}").replace("{0}", mmss)
    }
}

pub fn stress_remaining_tr(mmss: &str) -> String {
    tr("Remaining {0}").replace("{0}", mmss)
}

pub fn stress_cores_sub_tr(total: usize, pinned: usize, bad: usize) -> String {
    if is_uk() {
        let tail = if bad == 0 {
            tr("every core matches its golden checksum").to_string()
        } else {
            format!(
                "{bad} {} повернули хибну контрольну суму",
                uk_plural(bad as i64, "ядро", "ядра", "ядер")
            )
        };
        format!(
            "{total} {}, {pinned} закріплено · {tail}",
            uk_plural(total as i64, "потік", "потоки", "потоків")
        )
    } else if bad == 0 {
        fmt_tpl(
            tr("{0} threads, {1} pinned · every core matches its golden checksum"),
            &[&total.to_string(), &pinned.to_string()],
        )
    } else {
        fmt_tpl(
            tr("{0} threads, {1} pinned · {2} core(s) returned a wrong checksum"),
            &[&total.to_string(), &pinned.to_string(), &bad.to_string()],
        )
    }
}

pub fn stress_sw_renderer_warn(renderer: &str) -> String {
    tr("Software renderer ({0}): no hardware GPU context is available, so this load runs on the CPU and says nothing about the graphics card.")
        .replace("{0}", renderer)
}

pub fn stress_sparkline_cutoff(cutoff: f32) -> String {
    tr("cutoff {0} °C").replace("{0}", &format!("{cutoff:.0}"))
}

// ---------------------------------------------------------------------------
// Internal Multi-Locale Pattern Translators for Dynamic Backend Findings
// ---------------------------------------------------------------------------

fn translate_status_word(s: &str) -> String {
    tr_dyn_or(s).into_owned()
}

fn translate_ctrl_label(s: &str) -> String {
    s.replace("CPU-direct xHCI", tr("CPU-direct xHCI"))
        .replace(
            "Chipset / add-in PCIe xHCI",
            tr("Chipset / add-in PCIe xHCI"),
        )
        .replace("Chipset PCIe switch xHCI", tr("Chipset PCIe switch xHCI"))
        .replace("Chipset PCIe switch", tr("Chipset PCIe switch"))
        .replace("Unknown USB controller", tr("Unknown USB controller"))
        .replace("PCIe hops", tr("PCIe hops"))
}

fn translate_usb_issue(s: &str) -> String {
    s.replace("Through USB hub", tr("Through USB hub"))
        .replace(
            "USB autosuspend is 'auto' (may add wake stutter)",
            tr("USB autosuspend is 'auto' (may add wake stutter)"),
        )
        .replace("On chipset PCIe switch", tr("On chipset PCIe switch"))
        .replace("Shares xHCI controller with", tr("Shares xHCI controller with"))
}

fn translate_usb_advice(s: &str) -> String {
    tr_dyn_or(s).into_owned()
}

fn translate_pcie_note(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("Link width downgraded: ") {
        if let Some((cur, rest2)) = rest.split_once(" active (device supports ") {
            if let Some(max_w) = rest2.strip_suffix(')') {
                return fmt_tpl(
                    tr("Link width downgraded: {0} active (device supports {1})"),
                    &[cur, max_w],
                );
            }
        }
    }
    if let Some(rest) = s.strip_prefix("Idle power-saving speed (") {
        if let Some((spd, rest2)) = rest.split_once(", full ") {
            if let Some((width, rest3)) = rest2.split_once(" width; max ") {
                if let Some(max_spd) = rest3.strip_suffix(')') {
                    return fmt_tpl(
                        tr("Idle power-saving speed ({0}, full {1} width; max {2})"),
                        &[spd, width, max_spd],
                    );
                }
            }
        }
    }
    if let Some(rest) = s.strip_prefix("Link speed ") {
        if let Some((cur, rest2)) = rest.split_once(" (device max ") {
            if let Some(max_v) = rest2.strip_suffix(')') {
                return fmt_tpl(tr("Link speed {0} (device max {1})"), &[cur, max_v]);
            }
        }
    }
    s.replace(
        "Integrated / no PCIe slot link",
        tr("Integrated / no PCIe slot link"),
    )
    .replace("Full link", tr("Full link"))
}

fn translate_pcie_advice(s: &str) -> String {
    tr_dyn_or(s).into_owned()
}

fn translate_gpu_issue(s: &str) -> String {
    tr_dyn_or(s).into_owned()
}

fn translate_vram_error(s: &str) -> String {
    s.replace(
        "uncorrectable RAS VRAM error(s)",
        tr("uncorrectable RAS VRAM error(s)"),
    )
    .replace(
        "uncorrectable remapped VRAM rows",
        tr("uncorrectable remapped VRAM rows"),
    )
}

fn translate_vram_skip(s: &str) -> String {
    let exact = tr_dyn_or(s);
    if exact.as_ref() != s {
        return exact.into_owned();
    }
    if let Some(rest) = s.strip_prefix("Software renderer (") {
        if let Some((ren, _)) = rest.split_once(") active") {
            return tr("Software renderer ({0}) active — physical VRAM check skipped.")
                .replace("{0}", ren);
        }
    }
    s.to_string()
}

fn translate_cable(s: &str) -> String {
    if s == "OK" {
        return tr("OK").to_string();
    }
    if let Some(rest) = s.strip_prefix("Warning: ") {
        if let Some((n, _)) = rest.split_once(" link errors detected") {
            return tr("Warning: {0} link errors detected").replace("{0}", n);
        }
    }
    s.to_string()
}

fn translate_audio_issues(issues: &[String]) -> String {
    issues
        .iter()
        .map(|s| {
            let exact = tr_dyn_or(s);
            if exact.as_ref() != s {
                return exact.into_owned();
            }
            if let Some(rest) = s.strip_prefix("Audio service ") {
                if let Some((svc, state)) = rest.split_once(" is ") {
                    let st = translate_status_word(state.trim_end_matches('.'));
                    return fmt_tpl(tr("Audio service {0} is {1}."), &[svc, &st]);
                }
            }
            if let Some(rest) = s.strip_prefix("Bluetooth headset in low-quality HFP/HSP call profile (") {
                let name = rest.strip_suffix(").").unwrap_or(rest);
                return tr("Bluetooth headset in low-quality HFP/HSP call profile ({0}).")
                    .replace("{0}", name);
            }
            s.clone()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn translate_bt_issues(issues: &[String]) -> String {
    issues
        .iter()
        .map(|s| tr_dyn_or(s).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn translate_bt_tip(tip: &str) -> String {
    let exact = tr_dyn_or(tip);
    if exact.as_ref() != tip {
        return exact.into_owned();
    }
    if tip.starts_with("Intel AX200/AX201 Bluetooth controllers") {
        return tr("Intel AX200/AX201 Bluetooth controllers can enter a USB radio lockup after a warm reboot from another OS. Perform a full power-off for 10 seconds (cold boot) to reset the USB Bluetooth controller.").to_string();
    }
    tip.to_string()
}

fn translate_net_status(s: &str) -> String {
    let exact = tr_dyn_or(s);
    if exact.as_ref() != s {
        return exact.into_owned();
    }
    if let Some(rest) = s.strip_prefix("Unreachable (DNS lookup timed out after ") {
        let secs = rest.strip_suffix(')').unwrap_or(rest);
        return tr("Unreachable (DNS lookup timed out after {0})").replace("{0}", secs);
    }
    if let Some(e) = s.strip_prefix("Unreachable (") {
        let inner = e.strip_suffix(')').unwrap_or(e);
        return tr("Unreachable ({0})").replace("{0}", inner);
    }
    s.to_string()
}

fn translate_net_issues(issues: &[String]) -> String {
    issues
        .iter()
        .map(|s| tr_dyn_or(s).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn translate_storage_notes(notes: &[String]) -> String {
    notes
        .iter()
        .map(|s| {
            let exact = tr_dyn_or(s);
            if exact.as_ref() != s {
                return exact.into_owned();
            }
            if let Some(rest) = s.strip_prefix("Root filesystem (/) is low on space (") {
                if let Some((pct, mb_rest)) = rest.split_once("% used, ") {
                    if let Some(mb) = mb_rest.strip_suffix(" MB free).") {
                        return fmt_tpl(
                            tr("Root filesystem (/) is low on space ({0}% used, {1} MB free)."),
                            &[pct, mb],
                        );
                    }
                }
            }
            if let Some(rest) = s.strip_prefix("/boot/efi is critically low on space (") {
                if let Some(mb) = rest.strip_suffix(" MB free).") {
                    return tr("/boot/efi is critically low on space ({0} MB free).")
                        .replace("{0}", mb);
                }
            }
            if let Some(st) = s.strip_prefix("SSD TRIM timer (fstrim.timer) is ") {
                let st = st.trim_end_matches('.');
                return tr("SSD TRIM timer (fstrim.timer) is {0}.")
                    .replace("{0}", &translate_status_word(st));
            }
            if let Some(rest) = s.strip_prefix("Read-only NTFS drive(s) detected (") {
                let devs = rest.split("):").next().unwrap_or("");
                return tr("Read-only NTFS drive(s) detected ({0}): dual-boot OS Fast Startup / hibernation leaves NTFS partitions locked read-only. Shut down the other OS fully (disable Fast Startup) to write safely.")
                    .replace("{0}", devs);
            }
            s.clone()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn translate_ram_issues(issues: &[String]) -> String {
    issues
        .iter()
        .map(|s| {
            let exact = tr_dyn_or(s);
            if exact.as_ref() != s {
                return exact.into_owned();
            }
            if let Some(rest) = s.strip_prefix("EDAC reported ") {
                if let Some((n, _)) = rest.split_once(" uncorrectable hardware memory error(s)!") {
                    return tr("EDAC reported {0} uncorrectable hardware memory error(s)!")
                        .replace("{0}", n);
                }
                if let Some((n, _)) = rest.split_once(" correctable memory ECC error(s).") {
                    return tr("EDAC reported {0} correctable memory ECC error(s).")
                        .replace("{0}", n);
                }
            }
            if let Some(rest) = s.strip_prefix("Kernel recorded ") {
                if let Some((n, _)) =
                    rest.split_once(" out-of-memory (OOM) process kill(s) this boot.")
                {
                    return tr("Kernel recorded {0} out-of-memory (OOM) process kill(s) this boot.")
                        .replace("{0}", n);
                }
            }
            if let Some((loc, rest)) = s.split_once(" running at ") {
                if let Some((conf, rest2)) = rest.split_once(" below rated ") {
                    if let Some(rated) = rest2.strip_suffix(" (check XMP/EXPO in BIOS).") {
                        return fmt_tpl(
                            tr("{0} running at {1} below rated {2} (check XMP/EXPO in BIOS)."),
                            &[loc, conf, rated],
                        );
                    }
                }
            }
            s.clone()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn translate_doctor_summary(s: &str) -> String {
    let exact = tr_dyn_or(s);
    if exact.as_ref() != s {
        return exact.into_owned();
    }
    if let Some((n, _)) = s.split_once(" issue(s) reported") {
        let trimmed = n.trim();
        if let Ok(cnt) = trimmed.parse::<i64>() {
            if is_uk() {
                return format!(
                    "Виявлено {} {}",
                    cnt,
                    uk_plural(cnt, "проблему", "проблеми", "проблем")
                );
            }
            return tr("{0} issue(s) reported").replace("{0}", trimmed);
        }
    }
    s.to_string()
}
