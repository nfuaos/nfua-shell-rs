//! Localization helpers (all NFUA OS languages via `nfua_common_rs::i18n` catalog + local `uk` fallback)
//! for `nfua-tasksched-rs`.
//!
//! Only rendered UI display strings are localized here; backend unit/cron configs, D-Bus/IPC
//! actions, `--json` schemas, and CLI `--list` / `--keys` data stay canonical.

use crate::model::{self, DangerWarning, Task, Tools};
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

fn uk_plural(n: i64, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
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
        // Window & Header
        "Task Scheduler" => "Планувальник завдань",
        "New Task" => "Нове завдання",
        "Refresh" => "Оновити",
        "Search tasks, commands, timers..." => "Пошук завдань, команд, таймерів...",
        "All" => "Усі",
        "My Tasks" => "Мої завдання",
        "System Timers" => "Системні таймери",
        "Cron" => "Cron",
        "At Login" => "Під час входу",
        "Active" => "Активні",
        "Active only" => "Лише активні",
        "Disabled only" => "Лише вимкнені",
        "Failed only" => "Лише з помилкою",
        "Filter: {0}" => "Фільтр: {0}",

        // Table & Empty states
        "Task" => "Завдання",
        "Status" => "Стан",
        "Triggers" => "Тригери",
        "Next Run" => "Наступний запуск",
        "Last Run" => "Останній запуск",
        "Actions" => "Дії",
        "No scheduled tasks match your current search or filter." => {
            "Жодне заплановане завдання не відповідає поточному пошуку чи фільтру."
        }
        "No tasks in this category yet." => "У цій категорії ще немає завдань.",
        "Show All Tasks" => "Показати всі завдання",
        "No trigger configured" => "Тригер не налаштовано",
        "Failed" => "Помилка",
        "Paused" => "Призупинено",
        "OK" => "ОК",
        "Never" => "Ніколи",
        "Run" => "Запуск",
        "Stop" => "Стоп",

        // Source / Status / Editability badges
        "My Task" => "Моє завдання",
        "User Timer" => "Таймер користувача",
        "Systemd" => "Systemd",
        "Login" => "Вхід",
        "Ready" => "Готово",
        "Running" => "Виконується",
        "Disabled" => "Вимкнено",
        "Editable · My Task" => "Можна змінювати · Моє завдання",
        "System Timer · Drop-in (Polkit)" => "Системний таймер · Drop-in (Polkit)",
        "Read-only System Timer" => "Системний таймер (лише читання)",
        "User Timer · Drop-in Editable" => "Таймер користувача · Drop-in можна змінювати",
        "System Cron · Editable (Polkit)" => "Системний Cron · Можна змінювати (Polkit)",
        "User Cron · Editable" => "Cron користувача · Можна змінювати",
        "Read-only Cron" => "Cron (лише читання)",
        "At Login · Managed by NFUA Startup" => "Під час входу · Керується через Автозапуск NFUA",

        // Trigger types
        "Cron schedule" => "Розклад Cron",
        "XDG Autostart (Login)" => "Автозапуск XDG (під час входу)",
        "Calendar timer (OnCalendar)" => "Календарний таймер (OnCalendar)",
        "Boot monotonic timer (OnBootSec)" => "Таймер завантаження (OnBootSec)",
        "Login monotonic timer (OnStartupSec)" => "Таймер входу (OnStartupSec)",
        "Calendar + Monotonic timer" => "Календарний + монотонний таймер",
        "Systemd timer" => "Таймер Systemd",

        // Inspector & Recent Activity
        "Recent Activity (24h)" => "Остання активність (24 год)",
        "Select a task above to inspect its schedule, command, and run history." => {
            "Виберіть завдання вище, щоб переглянути його розклад, команду та історію запусків."
        }
        "running" => "виконується",
        "Details" => "Деталі",
        "History" => "Історія",
        "Stop Task" => "Зупинити завдання",
        "Run Now" => "Запустити зараз",
        "Disable" => "Вимкнути",
        "Enable" => "Увімкнути",
        "Edit" => "Змінити",
        "Properties" => "Властивості",
        "Export" => "Експортувати",
        "Revert Schedule" => "Скинути розклад",
        "Open NFUA Startup" => "Відкрити Автозапуск NFUA",
        "Delete" => "Видалити",
        "COMMAND" => "КОМАНДА",
        "(no command recorded)" => "(команду не записано)",
        "SCHEDULE" => "РОЗКЛАД",
        "No triggers" => "Немає тригерів",
        "NEXT RUN" => "НАСТУПНИЙ ЗАПУСК",
        "LAST RUN" => "ОСТАННІЙ ЗАПУСК",
        "None" => "Немає",
        "Completed" => "Завершено",
        "Trigger" => "Тригер",
        "Scope" => "Область",
        "Author" => "Автор",
        "Result" => "Результат",
        "Unit" => "Юніт",
        "Source" => "Джерело",
        "File" => "Файл",
        "Notes" => "Нотатки",
        "Journal history is only available for systemd timers." => {
            "Історія журналу доступна лише для таймерів systemd."
        }

        // Menus
        "New Task..." => "Нове завдання...",
        "Guided Basic Task Wizard..." => "Майстер створення простого завдання...",
        "Show Details Card" => "Показувати панель деталей",
        "Theme" => "Тема",
        "Follow Shell" => "Як у системі",
        "Dark" => "Темна",
        "Light" => "Світла",
        "Style" => "Стиль",
        "Classic (Sharp)" => "Класичний (прямі кути)",
        "Modern (Rounded)" => "Сучасний (закруглений)",
        "About Task Scheduler" => "Про Планувальник завдань",
        "Exit" => "Вихід",
        "Edit Schedule / Command..." => "Змінити розклад / команду...",
        "Use unit file's default schedule" => "Використати типовий розклад з файлу юніта",
        "Export..." => "Експортувати...",

        // About & Delete / Errors
        "Modern schedule & automation manager for systemd user timers, system timers, cron jobs, and login tasks." => {
            "Сучасний менеджер розкладу та автоматизації для користувацьких і системних таймерів systemd, завдань cron і програм автозапуску."
        }
        "Filter tasks by category, live status, or instant full-text search" => {
            "Фільтрація завдань за категорією, станом наживо або миттєвим повнотекстовим пошуком"
        }
        "Toggle tasks on/off or trigger Run Now directly from each task card" => {
            "Увімкнення/вимкнення завдань або миттєвий запуск безпосередньо з рядка завдання"
        }
        "Inspect commands, raw directives, timestamps, and journal history" => {
            "Перегляд команд, сирих директив, часових міток та історії журналу"
        }
        "System timers and cron jobs require confirmation and polkit authentication" => {
            "Системні таймери та завдання cron вимагають підтвердження й автентифікації polkit"
        }
        "Ctrl+F / /" => "Ctrl+F / /",
        "Focus live search" => "Перейти до живого пошуку",
        "Ctrl+N" => "Ctrl+N",
        "Create a new task" => "Створити нове завдання",
        "F5" => "F5",
        "Refresh task list" => "Оновити список завдань",
        "Enter" => "Enter",
        "Open selected task properties" => "Відкрити властивості вибраного завдання",
        "Del / Delete" => "Delete",
        "Delete selected task" => "Видалити вибране завдання",
        "Delete Task" => "Видалити завдання",
        "Are you sure you want to delete this task?" => "Ви справді хочете видалити це завдання?",
        "Yes" => "Так",
        "No" => "Ні",
        "NFUA Startup is not installed." => "Автозапуск NFUA не встановлено.",
        "This task is read-only here." => "Тут це завдання відкрито лише для читання.",
        "Use Edit in the Inspector to change this schedule via a drop-in." => {
            "Використовуйте «Змінити» в інспекторі, щоб перевизначити цей розклад через drop-in."
        }

        // Dialogs common & spans
        "5 minutes" => "5 хвилин",
        "10 minutes" => "10 хвилин",
        "15 minutes" => "15 хвилин",
        "30 minutes" => "30 хвилин",
        "1 hour" => "1 година",
        "2 hours" => "2 години",
        "4 hours" => "4 години",
        "8 hours" => "8 годин",
        "12 hours" => "12 годин",
        "1 day" => "1 день",
        "3 days" => "3 дні",
        "30 seconds" => "30 секунд",
        "1 minute" => "1 хвилина",
        "Immediate" => "Негайно",
        "30s delay" => "Затримка 30 с",
        "1m delay" => "Затримка 1 хв",
        "5m delay" => "Затримка 5 хв",
        "One time" => "Одноразово",
        "Daily" => "Щодня",
        "Weekly" => "Щотижня",
        "Monthly" => "Щомісяця",
        "At startup" => "Під час запуску",
        "At login" => "Під час входу",
        "Custom" => "Власний",
        "Every hour" => "Щогодини",
        "At Startup" => "Під час запуску",

        // Create New Task & Properties dialogs
        "Create New Task" => "Створити нове завдання",
        "Creates a systemd user timer (nfua-task-*) you can toggle or edit anytime" => {
            "Створює таймер користувача systemd (nfua-task-*), який можна будь-коли увімкнути чи змінити"
        }
        "Task Name" => "Назва завдання",
        "e.g. Nightly Backup, Cleanup Cache..." => "напр., Нічне резервне копіювання, Очищення кешу...",
        "Command / Script" => "Команда / Скрипт",
        "Arguments (optional)" => "Аргументи (необов’язково)",
        "/usr/bin/my-script.sh" => "/usr/bin/my-script.sh",
        "--quiet" => "--quiet",
        "Schedule Trigger" => "Тригер розкладу",
        "Start at:" => "Почати о:",
        "Repeats every 1 hour indefinitely after the scheduled start time." => {
            "Повторюється щогодини безстроково після запланованого часу початку."
        }
        "Run daily at:" => "Запускати щодня о:",
        "Triggers once every day at the chosen 24-hour local time (HH:MM)." => {
            "Спрацьовує раз на день у вибраний 24-годинний місцевий час (ГГ:ХХ)."
        }
        "Run at:" => "Запускати о:",
        "Startup delay after login:" => "Затримка запуску після входу:",
        "Date:" => "Дата:",
        "YYYY-MM-DD" => "РРРР-ММ-ДД",
        "Time:" => "Час:",
        "Day(s):" => "Дні:",
        "1,15 or last" => "1,15 або last",
        "Triggers on your first login after the system boots (OnBootSec=0)." => {
            "Спрацьовує під час першого входу після завантаження системи (OnBootSec=0)."
        }
        "Run missed starts" => "Пропущені запуски",
        "AC power only" => "Лише від мережі",
        "Enable immediately" => "Увімкнути одразу",
        "Advanced..." => "Додатково...",
        "Cancel" => "Скасувати",
        "Create Task" => "Створити завдання",
        "General" => "Загальні",
        "Conditions" => "Умови",
        "Settings" => "Параметри",
        "Name" => "Назва",
        "Location" => "Розташування",
        "Description" => "Опис",
        "Account: SYSTEM (system manager service)" => "Обліковий запис: SYSTEM (служба системного менеджера)",
        "Security" => "Безпека",
        "Enabled" => "Увімкнено",
        "Schedule" => "Розклад",
        "New..." => "Створити...",
        "Edit..." => "Змінити...",
        "Action" => "Дія",
        "Command" => "Команда",
        "Start program" => "Запуск програми",
        "Conditions determine whether the task is allowed to start when its trigger fires." => {
            "Умови визначають, чи дозволено запускати завдання після спрацювання тригера."
        }
        "Start the task only if the computer is on AC power" => {
            "Запускати завдання, лише якщо комп’ютер підключено до мережі живлення"
        }
        "Idle, network, and wake-to-run conditions are not supported by systemd user timers." => {
            "Умови простою, мережі та пробудження не підтримуються користувацькими таймерами systemd."
        }
        "Run task as soon as possible after a scheduled start is missed" => {
            "Запускати завдання якомога швидше після пропущеного планового запуску"
        }
        "Random delay up to:" => "Випадкова затримка до:",
        "Stop if running longer than:" => "Зупинити, якщо виконується довше:",
        "Level" => "Рівень",
        "Date & Time" => "Дата і час",
        "Category" => "Категорія",
        "Message" => "Повідомлення",
        "Simple view" => "Простий вигляд",
        "Open unit file" => "Відкрити файл юніта",
        "Save" => "Зберегти",
        "Close" => "Закрити",

        // Trigger Dialog
        "Edit Trigger" => "Змінити тригер",
        "New Trigger" => "Новий тригер",
        "Begin the task:" => "Починати завдання:",
        "On a schedule" => "За розкладом",
        "Start:" => "Початок:",
        "Repeats every day." => "Повторюється щодня.",
        "Months (none = every month):" => "Місяці (жодного = щомісяця):",
        "Days:" => "Дні:",
        "Last" => "Ост.",
        "Runs when your user systemd manager starts at login." => {
            "Виконується, коли менеджер systemd користувача запускається під час входу."
        }
        "Runs at your first login after system boot." => {
            "Виконується під час вашого першого входу після завантаження системи."
        }
        "Advanced" => "Додатково",
        "Delay task for:" => "Відкласти завдання на:",
        "Repeat every:" => "Повторювати кожні:",

        // Action Dialog & Pickers
        "Edit Action" => "Змінити дію",
        "New Action" => "Нова дія",
        "Program / script" => "Програма / скрипт",
        "Browse..." => "Огляд...",
        "Working directory (optional)" => "Робочий каталог (необов’язково)",
        "Export task to folder" => "Експортувати завдання до теки",
        "Destination folder path" => "Шлях до цільової теки",
        "Choose program or script" => "Вибрати програму або скрипт",
        "Program or script path" => "Шлях до програми або скрипту",
        "Enter an existing folder path." => "Введіть шлях до наявної теки.",
        "Enter a path." => "Введіть шлях.",

        // Basic Wizard
        "Create Basic Task Wizard" => "Майстер створення простого завдання",
        "Create a Basic Task" => "Створення простого завдання",
        "Task Trigger" => "Тригер завдання",
        "Start a Program" => "Запуск програми",
        "Summary" => "Підсумок",
        "Program" => "Програма",
        "Finish" => "Готово",
        "When do you want the task to start?" => "Коли потрібно запускати завдання?",
        "When the computer starts" => "Під час запуску комп’ютера",
        "When I log on" => "Під час входу в систему",
        "Start every day at:" => "Запускати щодня о:",
        "Start at this time on the selected days:" => "Запускати в цей час у вибрані дні:",
        "Start on day 1 of every month at:" => "Запускати 1-го числа щомісяця о:",
        "Start once at:" => "Запустити одноразово о:",
        "Action to perform:" => "Дія для виконання:",
        "Start a program" => "Запустити програму",
        "Name:" => "Назва:",
        "Trigger:" => "Тригер:",
        "Action:" => "Дія:",
        "Open Properties after creation" => "Відкрити властивості після створення",
        "Back" => "Назад",
        "Next" => "Далі",
        "Enter a name for the task." => "Введіть назву завдання.",
        "The action needs a program." => "Для дії потрібно вказати програму.",

        // Timer & Cron Edit Dialogs
        "No trigger." => "Немає тригера.",
        "Timer directives (OnCalendar=, OnBootSec=, OnStartupSec=...)" => {
            "Директиви таймера (OnCalendar=, OnBootSec=, OnStartupSec=...)"
        }
        "Command / ExecStart" => "Команда / ExecStart",
        "Run missed starts as soon as possible (Persistent=true)" => {
            "Виконувати пропущені запуски якомога швидше (Persistent=true)"
        }
        "Random delay:" => "Випадкова затримка:",
        "seconds" => "секунд",
        "Schedule (min hour dom mon dow, or @daily / @reboot)" => {
            "Розклад (хв год дм міс дт або @daily / @reboot)"
        }
        "Run as user:" => "Користувач:",

        // Validation errors & misc
        "A task needs at least one trigger." => "Завдання має містити хоча б один тригер.",
        "A task needs at least one action." => "Завдання має містити хоча б одну дію.",
        "Enter the time of day as HH:MM." => "Введіть час доби у форматі ГГ:ХХ.",
        "Enter the date of the one-time trigger." => "Введіть дату одноразового тригера.",
        "Enter a valid date for the one-time trigger." => "Введіть коректну дату одноразового тригера.",
        "Start in folder cannot contain newlines or NUL bytes." => {
            "Робочий каталог не може містити переноси рядків або NUL-байти."
        }
        "Start in folder cannot end with a backslash." => {
            "Робочий каталог не може закінчуватися зворотною косою рискою."
        }
        "choose at least one day of the week" => "виберіть принаймні один день тижня",
        "choose at least one day of the month" => "виберіть принаймні один день місяця",
        "A task needs at least one trigger (a schedule line)." => {
            "Завдання має містити принаймні один тригер (рядок розкладу)."
        }
        "The command must be one line." => "Команда має бути в один рядок.",
        "The command must be one line and not empty." => {
            "Команда має бути непорожньою і в один рядок."
        }
        "A cron schedule has five fields: minute hour day month weekday." => {
            "Розклад cron має п’ять полів: хвилина година день місяць день_тижня."
        }
        "not a cron task" => "це не завдання cron",
        "All files|*" => "Усі файли|*",

        // Days, Months, Units & Folders
        "Monday" => "Понеділок",
        "Tuesday" => "Вівторок",
        "Wednesday" => "Середа",
        "Thursday" => "Четвер",
        "Friday" => "П’ятниця",
        "Saturday" => "Субота",
        "Sunday" => "Неділя",
        "Mon" => "Пн",
        "Tue" => "Вт",
        "Wed" => "Ср",
        "Thu" => "Чт",
        "Fri" => "Пт",
        "Sat" => "Сб",
        "Sun" => "Нд",
        "January" => "Січень",
        "February" => "Лютий",
        "March" => "Березень",
        "April" => "Квітень",
        "May" => "Травень",
        "June" => "Червень",
        "July" => "Липень",
        "August" => "Серпень",
        "September" => "Вересень",
        "October" => "Жовтень",
        "November" => "Листопад",
        "December" => "Грудень",
        "every month" => "кожного місяця",
        "day" => "день",
        "days" => "днів",
        "hour" => "година",
        "hours" => "годин",
        "minute" => "хвилина",
        "minutes" => "хвилин",
        "second" => "секунда",
        "Task Scheduler Library" => "Бібліотека планувальника завдань",
        "Task Scheduler (Local)" => "Планувальник завдань (локальний)",
        "NFUA shell" => "Оболонка NFUA",
        "User timers" => "Таймери користувача",
        "System timers" => "Системні таймери",
        "At log on" => "Під час входу",
        "user" => "користувач",
        "system" => "система",
        "other" => "невідомо",

        // History Levels, Categories & Ops
        "Error" => "Помилка",
        "Warning" => "Попередження",
        "Information" => "Інформація",
        "Task Started" => "Завдання запущено",
        "Task completed" => "Завдання завершено",
        "Task failed" => "Помилка завдання",
        "Action start failed" => "Не вдалося запустити дію",
        "Action completed" => "Дію завершено",
        "Action completed with an error" => "Дію завершено з помилкою",
        "Action failed to start" => "Дія не запустилася",
        "Output" => "Вивід",
        "Info" => "Інфо",
        "The journal could not be read: {0}" => "Не вдалося прочитати журнал: {0}",

        // Summary & Status Templates
        "{0} Active" => "{0} активних",
        "{0} Disabled" => "{0} вимкнених",
        "{0} Failed" => "{0} з помилкою",
        "{0} of {1} tasks" => "{0} з {1} завдань",
        "{0} read warning(s)" => "{0} попереджень читання",
        "Last 24h: {0} runs ({1} ok · {2} running · {3} stopped · {4} failed)  ·  Refreshed {5}" => {
            "За 24 год: {0} запусків ({1} успішно · {2} виконується · {3} зупинено · {4} помилок)  ·  Оновлено {5}"
        }
        "in <1m" => "<1 хв",
        "in {0}d {1}h" => "за {0}д {1}г",
        "in {0}d" => "за {0}д",
        "in {0}h {1}m" => "за {0}г {1}хв",
        "in {0}h" => "за {0}г",
        "in {0}m" => "за {0} хв",
        "{0} events" => "{0} подій",
        "{0} events recorded" => "{0} записаних подій",
        "Exit {0}" => "Код {0}",

        // Result Templates
        "The operation completed successfully. (0x0)" => "Операцію успішно завершено. (0x0)",
        "The task is currently running. (0x41301)" => "Завдання зараз виконується. (0x41301)",
        "The task has not yet run. (0x41303)" => "Завдання ще не запускалося. (0x41303)",
        "No end recorded" => "Завершення не зафіксовано",
        "The task was terminated: it ran longer than allowed. (0x41306)" => {
            "Завдання перервано: воно виконувалося довше дозволеного часу. (0x41306)"
        }
        "The task was started too often. (0x800710E0)" => {
            "Завдання запускалося надто часто. (0x800710E0)"
        }
        "The task was ended by a signal{0}. (0x41306)" => {
            "Завдання завершено сигналом{0}. (0x41306)"
        }
        "The task's conditions were not met ({0}). (0x8004131F)" => {
            "Умови запуску завдання не виконано ({0}). (0x8004131F)"
        }
        "Exit code {0}" => "Код виходу {0}",
        "Failed ({0}). (0x1)" => "Помилка ({0}). (0x1)",

        // Schedule Clause Templates
        "Multiple triggers defined" => "Задано кілька тригерів",
        "After the task first runs: {0}" => "Після першого запуску завдання: {0}",
        "After triggered, repeat indefinitely." => "Після спрацювання повторювати безстроково.",
        "After triggered, repeat every {0} indefinitely." => {
            "Після спрацювання повторювати кожні {0} безстроково."
        }
        "after triggered, repeat every {0} indefinitely." => "повторювати кожні {0} безстроково.",
        "After triggered, repeat every {0} for a duration of {1}." => {
            "Після спрацювання повторювати кожні {0} протягом {1}."
        }
        "After each run, repeat {0} after it ended, indefinitely." => {
            "Після кожного запуску повторювати через {0} після завершення, безстроково."
        }
        "after each run, repeat {0} after it ended, indefinitely." => {
            "повторювати через {0} після завершення, безстроково."
        }
        "At system startup" => "Під час запуску системи",
        "At system startup (delay {0})" => "Під час запуску системи (затримка {0})",
        "At log on (delay {0})" => "Під час входу (затримка {0})",
        "At log on of {0} (delay {1})" => "Під час входу користувача {0} (затримка {1})",
        "At log on of {0}" => "Під час входу користувача {0}",
        "At task creation/modification" => "Під час створення або зміни завдання",
        "At task creation/modification (delay {0})" => {
            "Під час створення або зміни завдання (затримка {0})"
        }
        "On a schedule: {0}" => "За розкладом: {0}",
        "Every minute" => "Щохвилини",
        "Every {0} minutes" => "Кожні {0} хв",
        "Every {0} hours" => "Кожні {0} год",
        "Every hour at {0} minutes past{1}" => "Щогодини на {0}-й хвилині{1}",
        "At {0} every day{1}" => "О {0} щодня{1}",
        "At {0} every {1} of every week{2}" => "О {0} щотижня ({1}){2}",
        "At {0} every day of {1}{2}" => "О {0} щодня {1}{2}",
        "At {0} on the last day of {1}{2}" => "О {0} в останній день {1}{2}",
        "At {0} on day {1} of {2}{3}" => "О {0} {1}-го числа ({2}){3}",
        "At {0} on {1}" => "О {0}, {1}",

        // Dialogs, Titles, Warnings & Errors
        "Exported task files:\n{0}" => "Експортовані файли завдання:\n{0}",
        "{0}\n\nNothing else was changed." => "{0}\n\nБільше нічого не змінено.",
        "The unit file of {0} was not found." => "Файл юніта для «{0}» не знайдено.",
        "The unit file could not be opened: {0}" => "Не вдалося відкрити файл юніта: {0}",
        "NFUA Startup could not be started: {0}" => "Не вдалося запустити Автозапуск NFUA: {0}",
        "Tasks created here are user timers named {0}*; changes are logged to {1}." => {
            "Створені тут завдання є користувацькими таймерами з назвою {0}*; зміни записуються до {1}."
        }
        "This task was not created in Task Scheduler: these pages are read-only." => {
            "Це завдання створено не в Планувальнику завдань: ці вкладки доступні лише для читання."
        }
        "Use NFUA Startup to change login programs." => {
            "Щоб змінювати програми входу, скористайтеся Автозапуском NFUA."
        }
        "Use Edit in the Inspector to modify this cron line." => {
            "Натисніть «Змінити» в інспекторі, щоб відредагувати цей рядок cron."
        }
        "Use Edit in the Inspector to override triggers or command via a drop-in." => {
            "Натисніть «Змінити» в інспекторі, щоб перевизначити тригери або команду через drop-in."
        }
        "This cron file is read-only." => "Цей файл cron доступний лише для читання.",
        "System tasks require confirmation and polkit authentication." => {
            "Системні завдання вимагають підтвердження й автентифікації polkit."
        }
        "Are you sure you want to delete this task?\n\nLine {0} of your crontab is removed; a copy of the crontab is kept first." => {
            "Ви справді хочете видалити це завдання?\n\nРядок {0} вашого crontab буде видалено; перед цим буде збережено копію crontab."
        }
        "Are you sure you want to delete this task?\n\n{0} is moved to {1} (its service file stays)." => {
            "Ви справді хочете видалити це завдання?\n\n{0} буде переміщено до {1} (його файл служби залишиться)."
        }
        "Are you sure you want to delete this task?\n\n{0} comes from a package: it is masked (systemd refuses to start it) until you unmask it." => {
            "Ви справді хочете видалити це завдання?\n\n{0} походить із пакета: юніт буде замасковано (systemd відмовлятиметься його запускати), доки ви його не розмаскуєте."
        }
        "Run {0}?" => "Запустити «{0}»?",
        "Stop {0}?" => "Зупинити «{0}»?",
        "Enable {0}?" => "Увімкнути «{0}»?",
        "Disable {0}?" => "Вимкнути «{0}»?",
        "Delete {0}?" => "Видалити «{0}»?",
        "Edit {0}?" => "Змінити «{0}»?",
        "Revert {0} to the unit file's default schedule?" => {
            "Повернути початковий розклад файлу юніта для «{0}»?"
        }
        "Warning: this changes a system file." => "Попередження: це змінює системний файл.",
        "{0}\n\nThis is a line in system file {1}: cron runs it as {2}." => {
            "{0}\n\nЦе рядок системного файлу {1}: cron запускає його від імені {2}."
        }
        "The file belongs to package {0}: on the next update dpkg will ask whether to keep the modified file or take the package version." => {
            "Файл належить пакету {0}: під час наступного оновлення dpkg запитає, чи зберегти змінений файл, чи взяти версію з пакета."
        }
        "The entire file is copied to {0} first. systemd will ask for your password (polkit)." => {
            "Весь файл спершу копіюється в {0}. systemd попросить ваш пароль (polkit)."
        }
        "Warning: this changes a system task." => "Попередження: це змінює системне завдання.",
        "starts the task now as the system runs it (usually as root)." => {
            "запускає завдання зараз так, як його виконує система (зазвичай від root)."
        }
        "stops the running task." => "зупиняє запущене завдання.",
        "allows the task to run on its schedule again." => {
            "знову дозволяє запуск завдання за розкладом."
        }
        "stops it from running on schedule (until re-enabled)." => {
            "зупиняє запуск за розкладом (до повторного увімкнення)."
        }
        "deletes {0} (a copy is kept in {1}; restoring requires root)." => {
            "видаляє {0} (копія зберігається в {1}; відновлення потребує прав root)."
        }
        "masks the timer: the package file stays, and systemd refuses to start it until unmasked (undo: Enable after `systemctl unmask {0}`)." => {
            "маскує таймер: файл пакета залишається, а systemd відмовляється його запускати до розмаскування (скасувати: Увімкнути після `systemctl unmask {0}`)."
        }
        "writes a drop-in in /etc/systemd/system/{0}.d/{1}: the original unit file is untouched, removing the drop-in reverts everything." => {
            "записує drop-in у /etc/systemd/system/{0}.d/{1}: початковий файл юніта не змінюється, видалення drop-in поверне все назад."
        }
        "removes the drop-in configuration created by this app." => {
            "видаляє drop-in конфігурації, створені цією програмою."
        }
        "{0}\n\nThis is a system task: this action {1} systemd will ask for your password (polkit)." => {
            "{0}\n\nЦе системне завдання: ця дія {1} systemd попросить ваш пароль (polkit)."
        }
        "{0}\n\nThis is a system task from package {1}: this action {2} systemd will ask for your password (polkit)." => {
            "{0}\n\nЦе системне завдання з пакета {1}: ця дія {2} systemd попросить ваш пароль (polkit)."
        }
        "Warning: this task belongs to the NFUA shell." => {
            "Попередження: це завдання належить оболонці NFUA."
        }
        "{0}\n\nIt runs one of the shell's own programs ({1}); without it the shell may not work properly." => {
            "{0}\n\nВоно запускає одну з власних програм оболонки ({1}); без нього оболонка може працювати неналежно."
        }
        "{0} — Properties" => "{0} — Властивості",
        "Edit {0}" => "Редагування: {0}",
        "User account: {0} (runs when logged on)" => {
            "Користувач: {0} (виконується після входу в систему)"
        }
        "Schedule: {0}" => "Розклад: {0}",
        "[cwd: {0}]" => "[тека: {0}]",
        "Writes a drop-in to {0} (original unit {1} is untouched)." => {
            "Записує drop-in до {0} (початковий юніт {1} залишається без змін)."
        }
        "System timers require polkit authentication." => {
            "Системні таймери вимагають автентифікації polkit."
        }
        "your crontab" => "вашого crontab",
        "Updates line {0} of {1} (backed up first)." => {
            "Оновлює рядок {0} з {1} (перед цим створюється копія)."
        }
        "System cron edits require polkit authentication." => {
            "Редагування системного cron вимагає автентифікації polkit."
        }
        "The arguments cannot be read: {0}" => "Не вдалося розібрати аргументи: {0}",
        "Unknown trigger {0}" => "Невідомий тригер {0}",
        "Not a schedule line: {0}" => "Некоректний рядок розкладу: {0}",
        "Not a time span: {0}" => "Некоректний інтервал часу: {0}",
        "Unknown schedule {0}" => "Невідомий розклад {0}",
        "Not a cron schedule: {0}" => "Некоректний розклад cron: {0}",
        "Not a user name: {0}" => "Некоректне ім’я користувача: {0}",
        "This service runs {0} commands: change them in its unit file." => {
            "Ця служба запускає {0} команд: змініть їх у її файлі юніта."
        }
        _ => return None,
    })
}

pub fn day_name(idx: usize) -> &'static str {
    let en = crate::sched::DAYS.get(idx).copied().unwrap_or("");
    tr(en)
}

pub fn day_abbr(idx: usize) -> &'static str {
    let en = crate::sched::DAY_ABBR.get(idx).copied().unwrap_or("");
    tr(en)
}

pub fn month_name(idx: usize) -> &'static str {
    let en = crate::sched::MONTHS.get(idx).copied().unwrap_or("");
    tr(en)
}

pub fn folder_label(folder: &str) -> String {
    let f = match folder {
        "" | "Task Scheduler Library" => "Task Scheduler Library",
        other => other,
    };
    tr_dyn_or(f).into_owned()
}

pub fn location_label(loc: &str) -> String {
    if loc == "\\" {
        return "\\".to_string();
    }
    if let Some(rest) = loc.strip_prefix('\\') {
        format!("\\{}", folder_label(rest))
    } else {
        folder_label(loc)
    }
}

pub fn scope_label(scope: &str) -> &'static str {
    match scope {
        "user" => tr("user"),
        "system" => tr("system"),
        _ => tr("other"),
    }
}

pub fn format_summary_pill(kind: &str, count: usize) -> String {
    if is_uk() {
        let lbl = match kind {
            "active" => uk_plural(count as i64, "активне", "активні", "активних"),
            "disabled" => uk_plural(count as i64, "вимкнене", "вимкнені", "вимкнених"),
            _ => uk_plural(count as i64, "помилка", "помилки", "помилок"),
        };
        format!("{count} {lbl}")
    } else {
        let tpl = match kind {
            "active" => tr("{0} Active"),
            "disabled" => tr("{0} Disabled"),
            _ => tr("{0} Failed"),
        };
        tpl.replace("{0}", &count.to_string())
    }
}

pub fn format_tasks_count(vis: usize, total: usize) -> String {
    let vs = crate::sched::format_num(vis as i64);
    let ts = crate::sched::format_num(total as i64);
    if is_uk() {
        let noun = uk_plural(total as i64, "завдання", "завдання", "завдань");
        format!("{vs} з {ts} {noun}")
    } else {
        fmt_tpl(tr("{0} of {1} tasks"), &[&vs, &ts])
    }
}

pub fn format_read_warnings(n: usize) -> String {
    if is_uk() {
        let noun = uk_plural(
            n as i64,
            "попередження читання",
            "попередження читання",
            "попереджень читання",
        );
        format!("{n} {noun}")
    } else {
        tr("{0} read warning(s)").replace("{0}", &n.to_string())
    }
}

pub fn format_overview_status(
    total: usize,
    ok: usize,
    running: usize,
    stopped: usize,
    failed: usize,
    time_str: &str,
) -> String {
    let t = crate::sched::format_num(total as i64);
    let o = crate::sched::format_num(ok as i64);
    let r = crate::sched::format_num(running as i64);
    let s = crate::sched::format_num(stopped as i64);
    let f = crate::sched::format_num(failed as i64);
    if is_uk() {
        let runs_noun = uk_plural(total as i64, "запуск", "запуски", "запусків");
        let fail_noun = uk_plural(failed as i64, "помилка", "помилки", "помилок");
        format!(
            "За 24 год: {t} {runs_noun} ({o} успішно · {r} виконується · {s} зупинено · {f} {fail_noun})  ·  Оновлено {time_str}"
        )
    } else {
        fmt_tpl(
            tr("Last 24h: {0} runs ({1} ok · {2} running · {3} stopped · {4} failed)  ·  Refreshed {5}"),
            &[&t, &o, &r, &s, &f, time_str],
        )
    }
}

pub fn format_relative_next(next_run: Option<f64>) -> Option<String> {
    let ts = next_run?;
    if ts <= 0.0 {
        return None;
    }
    let diff = ts - crate::sched::now_epoch();
    if diff <= -60.0 {
        return Some(crate::sched::format_datetime(Some(ts)));
    }
    if diff < 60.0 {
        return Some(tr("in <1m").to_string());
    }
    let total_mins = (diff / 60.0).floor() as i64;
    let days = total_mins / (60 * 24);
    let hours = (total_mins / 60) % 24;
    let mins = total_mins % 60;
    if days > 30 {
        return Some(crate::sched::format_date(ts));
    }
    if days > 0 {
        if hours > 0 {
            Some(fmt_tpl(
                tr("in {0}d {1}h"),
                &[&days.to_string(), &hours.to_string()],
            ))
        } else {
            Some(tr("in {0}d").replace("{0}", &days.to_string()))
        }
    } else if hours > 0 {
        if mins > 0 {
            Some(fmt_tpl(
                tr("in {0}h {1}m"),
                &[&hours.to_string(), &mins.to_string()],
            ))
        } else {
            Some(tr("in {0}h").replace("{0}", &hours.to_string()))
        }
    } else {
        Some(tr("in {0}m").replace("{0}", &mins.to_string()))
    }
}

pub fn format_events_count(n: usize) -> String {
    let ns = crate::sched::format_num(n as i64);
    if is_uk() {
        let noun = uk_plural(n as i64, "подія", "події", "подій");
        format!("{ns} {noun}")
    } else {
        tr("{0} events").replace("{0}", &ns)
    }
}

pub fn format_events_recorded(n: usize) -> String {
    let ns = crate::sched::format_num(n as i64);
    if is_uk() {
        let noun = uk_plural(n as i64, "записана подія", "записані події", "записаних подій");
        format!("{ns} {noun}")
    } else {
        tr("{0} events recorded").replace("{0}", &ns)
    }
}

pub fn history_level_tr(level: &str) -> Cow<'_, str> {
    tr_dyn_or(level)
}

pub fn history_category_tr(cat: &str) -> Cow<'_, str> {
    tr_dyn_or(cat)
}

pub fn history_op_tr(op: &str) -> Cow<'_, str> {
    tr_dyn_or(op)
}

pub fn history_message_tr(msg: &str) -> String {
    if is_en() {
        return msg.to_string();
    }
    if let Some(rest) = msg.strip_prefix("The journal could not be read: ") {
        return tr("The journal could not be read: {0}").replace("{0}", rest);
    }
    msg.to_string()
}

pub fn format_exit_short(code: i32) -> String {
    tr("Exit {0}").replace("{0}", &code.to_string())
}

pub fn translate_result(res: &str) -> String {
    if is_en() || res.is_empty() {
        return res.to_string();
    }
    let exact = tr_dyn_or(res);
    if exact.as_ref() != res {
        return exact.into_owned();
    }
    if let Some(rest) = res.strip_prefix("The task was ended by a signal") {
        let trimmed = rest.trim_end_matches(". (0x41306)");
        return tr("The task was ended by a signal{0}. (0x41306)").replace("{0}", trimmed);
    }
    if let Some(inner) = res
        .strip_prefix("The task's conditions were not met (")
        .and_then(|s| s.strip_suffix("). (0x8004131F)"))
    {
        return tr("The task's conditions were not met ({0}). (0x8004131F)").replace("{0}", inner);
    }
    if let Some(rest) = res.strip_prefix("Exit code ") {
        return tr("Exit code {0}").replace("{0}", rest);
    }
    if let Some(inner) = res
        .strip_prefix("Failed (")
        .and_then(|s| s.strip_suffix("). (0x1)"))
    {
        return tr("Failed ({0}). (0x1)").replace("{0}", inner);
    }
    res.to_string()
}

pub fn translate_sched_text(s: &str) -> String {
    if is_en() || s.is_empty() {
        return s.to_string();
    }
    if s == "Multiple triggers defined" {
        return tr("Multiple triggers defined").to_string();
    }
    // Split chained triggers if joined with " · "
    if s.contains(" · ") {
        return s
            .split(" · ")
            .map(translate_sched_text)
            .collect::<Vec<_>>()
            .join(" · ");
    }
    if let Some((a, b)) = s.split_once(" - ") {
        return format!("{} — {}", translate_sched_clause(a), translate_sched_clause(b));
    }
    translate_sched_clause(s)
}

fn translate_span_words(text: &str, accusative_uk: bool) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if i + 1 < tokens.len() {
            if let Ok(n) = tokens[i].parse::<i64>() {
                let unit = if is_uk() {
                    if accusative_uk {
                        match tokens[i + 1] {
                            "day" | "days" => Some(uk_plural(n, "день", "дні", "днів")),
                            "hour" | "hours" => Some(uk_plural(n, "годину", "години", "годин")),
                            "minute" | "minutes" => Some(uk_plural(n, "хвилину", "хвилини", "хвилин")),
                            "second" | "seconds" => Some(uk_plural(n, "секунду", "секунди", "секунд")),
                            _ => None,
                        }
                    } else {
                        match tokens[i + 1] {
                            "day" | "days" => Some(uk_plural(n, "день", "дні", "днів")),
                            "hour" | "hours" => Some(uk_plural(n, "година", "години", "годин")),
                            "minute" | "minutes" => Some(uk_plural(n, "хвилина", "хвилини", "хвилин")),
                            "second" | "seconds" => Some(uk_plural(n, "секунда", "секунди", "секунд")),
                            _ => None,
                        }
                    }
                } else {
                    match tokens[i + 1] {
                        "day" => Some(tr("day")),
                        "days" => Some(tr("days")),
                        "hour" => Some(tr("hour")),
                        "hours" => Some(tr("hours")),
                        "minute" => Some(tr("minute")),
                        "minutes" => Some(tr("minutes")),
                        "second" => Some(tr("second")),
                        "seconds" => Some(tr("seconds")),
                        _ => None,
                    }
                };
                if let Some(u) = unit {
                    out.push(format!("{n} {u}"));
                    i += 2;
                    continue;
                }
            }
        }
        out.push(tokens[i].to_string());
        i += 1;
    }
    out.join(" ")
}

fn translate_days_str(days: &str) -> String {
    if is_uk() {
        return days
            .split(", ")
            .map(|d| match d.trim() {
                "Monday" => "понеділок",
                "Tuesday" => "вівторок",
                "Wednesday" => "середу",
                "Thursday" => "четвер",
                "Friday" => "п’ятницю",
                "Saturday" => "суботу",
                "Sunday" => "неділю",
                other => other,
            })
            .collect::<Vec<_>>()
            .join(", ");
    }
    days.split(", ")
        .map(|d| tr_dyn_or(d.trim()).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

fn translate_months_str(months: &str) -> String {
    if months == "every month" {
        return tr("every month").to_string();
    }
    if is_uk() {
        return months
            .split(", ")
            .map(|m| match m.trim() {
                "January" => "січня",
                "February" => "лютого",
                "March" => "березня",
                "April" => "квітня",
                "May" => "травня",
                "June" => "червня",
                "July" => "липня",
                "August" => "серпня",
                "September" => "вересня",
                "October" => "жовтня",
                "November" => "листопада",
                "December" => "грудня",
                other => other,
            })
            .collect::<Vec<_>>()
            .join(", ");
    }
    months
        .split(", ")
        .map(|m| tr_dyn_or(m.trim()).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

fn translate_sched_clause(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("After the task first runs: ") {
        let inner = translate_sched_clause(rest);
        return tr("After the task first runs: {0}").replace("{0}", &inner);
    }
    if s == "After triggered, repeat every " {
        return tr("After triggered, repeat indefinitely.").to_string();
    }
    if let Some(inner) = s
        .strip_prefix("After triggered, repeat every ")
        .and_then(|r| r.strip_suffix(" indefinitely."))
    {
        return tr("After triggered, repeat every {0} indefinitely.")
            .replace("{0}", &translate_span_words(inner, true));
    }
    if let Some(inner) = s
        .strip_prefix("after triggered, repeat every ")
        .and_then(|r| r.strip_suffix(" indefinitely."))
    {
        return tr("after triggered, repeat every {0} indefinitely.")
            .replace("{0}", &translate_span_words(inner, true));
    }
    if let Some(inner) = s
        .strip_prefix("After triggered, repeat every ")
        .and_then(|r| r.strip_suffix('.'))
    {
        if let Some((step, dur)) = inner.split_once(" for a duration of ") {
            return fmt_tpl(
                tr("After triggered, repeat every {0} for a duration of {1}."),
                &[
                    &translate_span_words(step, true),
                    &translate_span_words(dur, true),
                ],
            );
        }
    }
    if let Some(inner) = s
        .strip_prefix("After each run, repeat ")
        .and_then(|r| r.strip_suffix(" after it ended, indefinitely."))
    {
        return tr("After each run, repeat {0} after it ended, indefinitely.")
            .replace("{0}", &translate_span_words(inner, true));
    }
    if let Some(inner) = s
        .strip_prefix("after each run, repeat ")
        .and_then(|r| r.strip_suffix(" after it ended, indefinitely."))
    {
        return tr("after each run, repeat {0} after it ended, indefinitely.")
            .replace("{0}", &translate_span_words(inner, true));
    }
    if s == "At system startup" {
        return tr("At system startup").to_string();
    }
    if let Some(rest) = s.strip_prefix("At system startup (delay ") {
        if let Some(d) = rest.strip_suffix(')') {
            return tr("At system startup (delay {0})")
                .replace("{0}", &translate_span_words(d, false));
        }
    }
    if s == "At log on" {
        return tr("At log on").to_string();
    }
    if let Some(rest) = s.strip_prefix("At log on (delay ") {
        if let Some(d) = rest.strip_suffix(')') {
            return tr("At log on (delay {0})").replace("{0}", &translate_span_words(d, false));
        }
    }
    if let Some(rest) = s.strip_prefix("At log on of ") {
        if let Some((user, d)) = rest.split_once(" (delay ") {
            let d = d.trim_end_matches(')');
            return fmt_tpl(
                tr("At log on of {0} (delay {1})"),
                &[user, &translate_span_words(d, false)],
            );
        }
        return tr("At log on of {0}").replace("{0}", rest);
    }
    if s == "At task creation/modification" {
        return tr("At task creation/modification").to_string();
    }
    if let Some(rest) = s.strip_prefix("At task creation/modification (delay ") {
        if let Some(d) = rest.strip_suffix(')') {
            return tr("At task creation/modification (delay {0})")
                .replace("{0}", &translate_span_words(d, false));
        }
    }
    if let Some(raw) = s.strip_prefix("On a schedule: ") {
        return tr("On a schedule: {0}").replace("{0}", raw);
    }
    if s == "Every minute" {
        return tr("Every minute").to_string();
    }
    if s == "Every hour" {
        return tr("Every hour").to_string();
    }
    if let Some(rest) = s.strip_prefix("Every ") {
        if let Some(mins) = rest.strip_suffix(" minutes") {
            return tr("Every {0} minutes").replace("{0}", mins);
        }
        if let Some(hrs) = rest.strip_suffix(" hours") {
            return tr("Every {0} hours").replace("{0}", hrs);
        }
        if let Some((mv, tail)) = rest
            .strip_prefix("hour at ")
            .and_then(|r| r.split_once(" minutes past"))
        {
            return fmt_tpl(tr("Every hour at {0} minutes past{1}"), &[mv, tail]);
        }
    }
    if let Some(rest) = s.strip_prefix("At ") {
        if let Some((clock, tail_part)) = rest.split_once(" every day") {
            return fmt_tpl(tr("At {0} every day{1}"), &[clock, tail_part]);
        }
        if let Some((clock, right)) = rest.split_once(" every ") {
            if let Some((days, tail)) = right.split_once(" of every week") {
                return fmt_tpl(
                    tr("At {0} every {1} of every week{2}"),
                    &[clock, &translate_days_str(days), tail],
                );
            }
            if let Some((_days, months)) = right.split_once(" of ") {
                let (m_str, tz) = split_tz_tail(months);
                return fmt_tpl(
                    tr("At {0} every day of {1}{2}"),
                    &[
                        clock,
                        &translate_months_str(m_str.strip_prefix("day ").unwrap_or(m_str)),
                        tz,
                    ],
                );
            }
        }
        if let Some((clock, right)) = rest.split_once(" on the last day of ") {
            let (m_str, tz) = split_tz_tail(right);
            return fmt_tpl(
                tr("At {0} on the last day of {1}{2}"),
                &[clock, &translate_months_str(m_str), tz],
            );
        }
        if let Some((clock, right)) = rest.split_once(" on day ") {
            if let Some((days, months)) = right.split_once(" of ") {
                let (m_str, tz) = split_tz_tail(months);
                return fmt_tpl(
                    tr("At {0} on day {1} of {2}{3}"),
                    &[clock, days, &translate_months_str(m_str), tz],
                );
            }
        }
        if let Some((clock, date)) = rest.split_once(" on ") {
            return fmt_tpl(tr("At {0} on {1}"), &[clock, date]);
        }
    }
    s.to_string()
}

fn split_tz_tail(s: &str) -> (&str, &str) {
    if let Some(idx) = s.rfind(" (") {
        if s.ends_with(')') {
            return (&s[..idx], &s[idx..]);
        }
    }
    (s, "")
}

pub fn format_exported_files(names: &[String]) -> String {
    tr("Exported task files:\n{0}").replace("{0}", &names.join("\n"))
}

pub fn format_nothing_else_changed(err: &str) -> String {
    let e_tr = translate_error(err);
    tr("{0}\n\nNothing else was changed.").replace("{0}", &e_tr)
}

pub fn format_unit_not_found(name: &str) -> String {
    tr("The unit file of {0} was not found.").replace("{0}", name)
}

pub fn format_unit_open_err(e: &std::io::Error) -> String {
    tr("The unit file could not be opened: {0}").replace("{0}", &e.to_string())
}

pub fn format_autoruns_start_err(e: &std::io::Error) -> String {
    tr("NFUA Startup could not be started: {0}").replace("{0}", &e.to_string())
}

pub fn format_about_footer(prefix: &str, log_path: &std::path::Path) -> String {
    fmt_tpl(
        tr("Tasks created here are user timers named {0}*; changes are logged to {1}."),
        &[prefix, &log_path.display().to_string()],
    )
}

pub fn readonly_props_reason(task: &Task) -> String {
    let mut parts = vec![tr(
        "This task was not created in Task Scheduler: these pages are read-only.",
    )];
    if task.kind == "logon" {
        parts.push(tr("Use NFUA Startup to change login programs."));
    } else if task.has_op("change") && task.kind == "cron" {
        parts.push(tr("Use Edit in the Inspector to modify this cron line."));
    } else if task.has_op("change") {
        parts.push(tr(
            "Use Edit in the Inspector to override triggers or command via a drop-in.",
        ));
    } else {
        parts.push(tr("This cron file is read-only."));
    }
    if task.admin {
        parts.push(tr(
            "System tasks require confirmation and polkit authentication.",
        ));
    }
    parts.join(" ")
}

pub fn delete_question(t: &Task) -> String {
    if t.kind == "cron" {
        let line = t.cron.as_ref().map(|c| c.line).unwrap_or(0);
        return tr(
            "Are you sure you want to delete this task?\n\nLine {0} of your crontab is removed; a copy of the crontab is kept first.",
        )
        .replace("{0}", &line.to_string());
    }
    if t.owned {
        return tr("Are you sure you want to delete this task?").to_string();
    }
    let ud = model::unit_dir();
    if std::path::Path::new(&t.fragment).parent() == Some(ud.as_path()) {
        return fmt_tpl(
            tr("Are you sure you want to delete this task?\n\n{0} is moved to {1} (its service file stays)."),
            &[&t.unit, &model::app_data().join("deleted").display().to_string()],
        );
    }
    tr("Are you sure you want to delete this task?\n\n{0} comes from a package: it is masked (systemd refuses to start it) until you unmask it.")
        .replace("{0}", &t.unit)
}

pub fn warning_tr(task: &Task, op: &str, tools: &Tools) -> Option<DangerWarning> {
    let orig = model::warning(task, op, tools)?;
    if is_en() {
        return Some(orig);
    }
    let q = match op {
        "run" => tr("Run {0}?").replace("{0}", &task.name),
        "end" => tr("Stop {0}?").replace("{0}", &task.name),
        "enable" => tr("Enable {0}?").replace("{0}", &task.name),
        "disable" => tr("Disable {0}?").replace("{0}", &task.name),
        "delete" => tr("Delete {0}?").replace("{0}", &task.name),
        "change" => tr("Edit {0}?").replace("{0}", &task.name),
        "revert" => tr("Revert {0} to the unit file's default schedule?").replace("{0}", &task.name),
        _ => return Some(orig),
    };
    if task.kind == "cron" && task.admin {
        let etc = task.cron.as_ref().map(|c| c.etc.as_str()).unwrap_or("");
        let user = task
            .cron
            .as_ref()
            .and_then(|c| c.user.as_deref())
            .unwrap_or("root");
        let pkg = model::package_of(tools, etc);
        let mut text = fmt_tpl(
            tr("{0}\n\nThis is a line in system file {1}: cron runs it as {2}."),
            &[&q, etc, user],
        );
        if !pkg.is_empty() {
            text.push(' ');
            text.push_str(
                &tr("The file belongs to package {0}: on the next update dpkg will ask whether to keep the modified file or take the package version.")
                    .replace("{0}", &pkg),
            );
        }
        text.push_str("\n\n");
        text.push_str(
            &tr("The entire file is copied to {0} first. systemd will ask for your password (polkit).")
                .replace("{0}", &model::app_data().join("backups").display().to_string()),
        );
        return Some(DangerWarning {
            head: tr("Warning: this changes a system file.").to_string(),
            text,
        });
    }
    if task.kind == "timer" && task.admin {
        let what = match op {
            "run" => tr("starts the task now as the system runs it (usually as root).").to_string(),
            "end" => tr("stops the running task.").to_string(),
            "enable" => tr("allows the task to run on its schedule again.").to_string(),
            "disable" => tr("stops it from running on schedule (until re-enabled).").to_string(),
            "delete" => {
                let real = model::etc_path(&task.fragment);
                if real.starts_with("/etc/systemd/system/") {
                    fmt_tpl(
                        tr("deletes {0} (a copy is kept in {1}; restoring requires root)."),
                        &[&real, &model::app_data().join("deleted").display().to_string()],
                    )
                } else {
                    tr("masks the timer: the package file stays, and systemd refuses to start it until unmasked (undo: Enable after `systemctl unmask {0}`).")
                        .replace("{0}", &task.unit)
                }
            }
            "change" => fmt_tpl(
                tr("writes a drop-in in /etc/systemd/system/{0}.d/{1}: the original unit file is untouched, removing the drop-in reverts everything."),
                &[&task.unit, model::DROPIN],
            ),
            "revert" => tr("removes the drop-in configuration created by this app.").to_string(),
            _ => String::new(),
        };
        let pkg = if task.fragment.starts_with("/usr/") || task.fragment.starts_with("/lib/") {
            model::package_of(tools, &task.fragment)
        } else {
            String::new()
        };
        let text = if pkg.is_empty() {
            fmt_tpl(
                tr("{0}\n\nThis is a system task: this action {1} systemd will ask for your password (polkit)."),
                &[&q, &what],
            )
        } else {
            fmt_tpl(
                tr("{0}\n\nThis is a system task from package {1}: this action {2} systemd will ask for your password (polkit)."),
                &[&q, &pkg, &what],
            )
        };
        return Some(DangerWarning {
            head: tr("Warning: this changes a system task.").to_string(),
            text,
        });
    }
    if task.folder == "NFUA shell" && matches!(op, "end" | "disable" | "delete" | "change") {
        let prog = task
            .actions
            .first()
            .map(crate::units::action_text)
            .unwrap_or_else(|| task.unit.clone());
        return Some(DangerWarning {
            head: tr("Warning: this task belongs to the NFUA shell.").to_string(),
            text: fmt_tpl(
                tr("{0}\n\nIt runs one of the shell's own programs ({1}); without it the shell may not work properly."),
                &[&q, &prog],
            ),
        });
    }
    Some(orig)
}

pub fn format_props_title(name: &str) -> String {
    tr("{0} — Properties").replace("{0}", name)
}

pub fn format_edit_title(name: &str) -> String {
    tr("Edit {0}").replace("{0}", name)
}

pub fn format_user_account(user: &str) -> String {
    tr("User account: {0} (runs when logged on)").replace("{0}", user)
}

pub fn format_schedule_preview(text: &str) -> String {
    tr("Schedule: {0}").replace("{0}", text)
}

pub fn format_cwd_tag(start_in: &str) -> String {
    format!("  {}", tr("[cwd: {0}]").replace("{0}", start_in))
}

pub fn format_timer_dropin_note(where_path: &str, orig_unit: &str, is_system: bool) -> String {
    let mut note = fmt_tpl(
        tr("Writes a drop-in to {0} (original unit {1} is untouched)."),
        &[where_path, orig_unit],
    );
    if is_system {
        note.push(' ');
        note.push_str(tr("System timers require polkit authentication."));
    }
    note
}

pub fn format_cron_edit_note(line: usize, system: bool, etc: &str) -> String {
    let where_str = if system { etc } else { tr("your crontab") };
    let mut note = fmt_tpl(
        tr("Updates line {0} of {1} (backed up first)."),
        &[&line.to_string(), where_str],
    );
    if system {
        note.push(' ');
        note.push_str(tr("System cron edits require polkit authentication."));
    }
    note
}

pub fn translate_error(err: &str) -> String {
    if is_en() {
        return err.to_string();
    }
    let exact = tr_dyn_or(err);
    if exact.as_ref() != err {
        return exact.into_owned();
    }
    if err == "the action needs a program" {
        return tr("The action needs a program.").to_string();
    }
    if let Some(rest) = err.strip_prefix("the arguments cannot be read: ") {
        return tr("The arguments cannot be read: {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("Unknown trigger ") {
        return tr("Unknown trigger {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("Not a schedule line: ") {
        return tr("Not a schedule line: {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("Not a time span: ") {
        return tr("Not a time span: {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("Unknown schedule ") {
        return tr("Unknown schedule {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("Not a cron schedule: ") {
        return tr("Not a cron schedule: {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("Not a user name: ") {
        return tr("Not a user name: {0}").replace("{0}", rest);
    }
    if let Some(rest) = err.strip_prefix("This service runs ") {
        if let Some(count) = rest.strip_suffix(" commands: change them in its unit file.") {
            return tr("This service runs {0} commands: change them in its unit file.")
                .replace("{0}", count);
        }
    }
    err.to_string()
}
