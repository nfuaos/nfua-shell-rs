//! i18n helpers for `nfua-sysprop-rs`: delegates first to `nfua_common_rs::i18n`
//! (13,245 catalog phrases across Ukrainian + 11 global languages) and supplies
//! complete Ukrainian (`"uk"`) fallbacks and plural forms for every visible label,
//! dialog, warning, and status line without mutating backend schemas or IDs.

use std::borrow::Cow;

pub fn reload() {
    let _ = nfua_common_rs::i18n::reload_active_locale();
}

pub fn is_en() -> bool {
    nfua_common_rs::i18n::current_locale() == "en"
}

pub fn is_uk() -> bool {
    matches!(nfua_common_rs::i18n::current_locale(), "uk" | "uk_UA" | "uk-UA")
}

pub fn uk_plural(n: usize, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let mod100 = n % 100;
    if (11..=14).contains(&mod100) {
        many
    } else {
        match n % 10 {
            1 => one,
            2..=4 => few,
            _ => many,
        }
    }
}

pub fn tr(key: &'static str) -> &'static str {
    let cat = nfua_common_rs::i18n::tr(key);
    if cat != key {
        return cat;
    }
    if !is_uk() {
        return key;
    }
    match key {
        // ---- Common buttons & statuses ----
        "OK" => "ОК",
        "Cancel" => "Скасувати",
        "Apply" => "Застосувати",
        "Close" => "Закрити",
        "Yes" => "Так",
        "No" => "Ні",
        "Change" => "Змінити",
        "Change it" => "Змінити",
        "Change..." => "Змінити...",
        "Settings..." => "Параметри...",
        "Configure..." => "Налаштувати...",
        "Create..." => "Створити...",
        "Rename" => "Перейменувати",
        "More..." => "Додатково...",
        "Run now" => "Запустити зараз",
        "Restart Now" => "Перезавантажити зараз",
        "Restart Later" => "Перезавантажити пізніше",
        "New" => "Створити",
        "New..." => "Створити...",
        "Edit" => "Змінити",
        "Edit..." => "Змінити...",
        "Delete" => "Видалити",
        "Move Up" => "Вгору",
        "Move Down" => "Вниз",
        "Edit text..." => "Редагувати текст...",
        "Copy To" => "Копіювати в",
        "Change Type" => "Змінити тип",
        "Services..." => "Служби...",
        "Running" => "Виконується",
        "Listening (socket)" => "Очікує (сокет)",
        "Stopped" => "Зупинено",
        "Not installed" => "Не встановлено",
        "On" => "Увімк.",
        "Off" => "Вимк.",
        "Unknown" => "Невідомо",
        "Local" => "Локальний",
        "NFUA OS" => "NFUA OS",

        // ---- Widgets text input context menu ----
        "Cut" => "Вирізати",
        "Copy" => "Копіювати",
        "Paste" => "Вставити",
        "Select All" => "Виділити все",

        // ---- Main window & tabs ----
        "System Properties" => "Властивості системи",
        "Computer Name" => "Ім'я комп'ютера",
        "Hardware" => "Обладнання",
        "Advanced" => "Додатково",
        "System Protection" => "Захист системи",
        "Remote" => "Віддалений доступ",

        // ---- Tab 0: Computer Name ----
        "Computer Identity" => "Ідентифікація комп'ютера",
        "NFUA OS uses this information to identify your computer on the network" => {
            "NFUA OS використовує ці дані для ідентифікації вашого комп'ютера в мережі"
        }
        "Description:" => "Опис:",
        "For example: \"Kitchen Computer\" or \"Studio Workstation\"." => {
            "Наприклад: «Домашній ПК» або «Робоча станція»."
        }
        "Full computer name:" => "Повне ім'я комп'ютера:",
        "Workgroup:" => "Робоча група:",
        "WORKGROUP (Samba is not set up)" => "WORKGROUP (Samba не налаштовано)",
        "Name & Workgroup Settings" => "Параметри імені та робочої групи",
        "To rename this computer or change its domain or workgroup, click Change." => {
            "Щоб перейменувати комп'ютер або змінити домен чи робочу групу, натисніть «Змінити»."
        }
        "To use a wizard to join a domain or workgroup, click Network ID." => {
            "Щоб скористатися майстром приєднання до домену або робочої групи, натисніть «Мережевий ІД»."
        }
        "Network ID..." => "Мережевий ІД...",

        // ---- Tab 1: Hardware ----
        "Device Manager" => "Диспетчер пристроїв",
        "Inspect installed hardware devices, drivers, and power states" => {
            "Перегляд встановлених пристроїв, драйверів і станів живлення"
        }
        "The Device Manager lists all the hardware devices installed on your computer. Use it to inspect properties or enable and disable devices." => {
            "Диспетчер пристроїв містить список усього обладнання комп'ютера. Використовуйте його для перегляду властивостей, увімкнення або вимкнення пристроїв."
        }

        // ---- Tab 2: Advanced ----
        "Administrator privileges are required for system-wide settings below." => {
            "Для наведених нижче загальносистемних параметрів потрібні права адміністратора."
        }
        "Performance" => "Швидкодія",
        "Visual effects, processor scheduling, memory usage, and virtual memory" => {
            "Візуальні ефекти, планування процесора, пам'ять і віртуальна пам'ять"
        }
        "User Profiles" => "Профілі користувачів",
        "Desktop settings related to your sign-in" => {
            "Параметри робочого столу, пов'язані зі входом у систему"
        }
        "Startup and Recovery" => "Завантаження та відновлення",
        "System startup, boot timer, and dual-boot clock settings" => {
            "Завантаження системи, таймер меню і годинник подвійного завантаження"
        }
        "Environment Variables..." => "Змінні середовища...",

        // ---- Tab 3: System Protection ----
        "System Restore" => "Відновлення системи",
        "Undo unwanted system changes using restore points" => {
            "Скасування небажаних змін системи за допомогою точок відновлення"
        }
        "Revert your computer to an earlier system state without affecting personal files." => {
            "Поверніть систему до попереднього стану без впливу на особисті файли."
        }
        "System Restore..." => "Відновлення системи...",
        "Protection Settings" => "Параметри захисту",
        "Available Drives and Backups" => "Доступні диски та резервні копії",
        "Protection" => "Захист",
        "System disk (system)" => "Системний диск (system)",
        "The Restore points helper is not installed yet: run its installer from the Desktop (it asks for your password once)." => {
            "Помічник точок відновлення ще не встановлено: запустіть його інсталятор з Робочого столу (пароль знадобиться один раз)."
        }
        "Change restore settings, manage disk space, and delete restore points." => {
            "Змініть параметри відновлення, керуйте місцем на диску та видаляйте точки відновлення."
        }
        "Create a restore point right now for the system disk." => {
            "Створіть точку відновлення для системного диска просто зараз."
        }
        "See what the selected backup keeps, where, and how to restore from it." => {
            "Перегляньте, що зберігає вибрана резервна копія, де вона лежить і як з неї відновитися."
        }
        "Run the selected backup right now." => "Запустити вибрану резервну копію просто зараз.",

        // ---- Tab 4: Remote ----
        "NFUA Remote — Streaming Host" => "NFUA Remote — Сервер трансляції",
        "Stream your desktop and games over LAN with hardware encoding, 6-digit PIN pairing, and mobile QR connect." => {
            "Транслюйте стільницю та ігри в локальній мережі з апаратним кодуванням, 6-значним PIN і QR-кодом."
        }
        "Status: Running (user service)" => "Стан: виконується (служба користувача)",
        "Status: Running" => "Стан: виконується",
        "Status: Stopped" => "Стан: зупинено",
        "Status: Not installed" => "Стан: не встановлено",
        "NFUA Remote is not installed. No streaming ports are open by default." => {
            "NFUA Remote не встановлено. Порти трансляції за замовчуванням закриті."
        }
        "Start at login" => "Запускати при вході",
        "Stop Host" => "Зупинити хост",
        "Start Host" => "Запустити хост",
        "Open NFUA Remote..." => "Відкрити NFUA Remote...",
        "Private Firewall..." => "Брандмауер...",
        "NFUA Remote — Connect to Another PC" => "NFUA Remote — Підключення до іншого ПК",
        "Connect to another PC running NFUA Remote with low-latency hardware streaming.\nStatus: Built-in" => {
            "Підключайтеся до іншого ПК з NFUA Remote із низькою затримкою та апаратним потоком.\nСтан: вбудовано"
        }
        "Connect to another PC running NFUA Remote with low-latency hardware streaming.\nStatus: Not installed" => {
            "Підключайтеся до іншого ПК з NFUA Remote із низькою затримкою та апаратним потоком.\nСтан: не встановлено"
        }
        "Open NFUA Remote" => "Відкрити NFUA Remote",
        "Remote Desktop & SSH" => "Віддалений робочий стіл і SSH",
        "Enable SSH access (port 22)" => "Увімкнути доступ SSH (порт 22)",
        "OpenSSH server: {0}  ·  xrdp: {1}" => "Сервер OpenSSH: {0}  ·  xrdp: {1}",
        "Connect:" => "Підключення:",
        "Copied" => "Скопійовано",
        "No network address found." => "Мережеву адресу не знайдено.",
        "Opening port 22/tcp in the firewall..." => "Відкриття порту 22/tcp у брандмауері...",
        "Stopping the SSH server..." => "Зупинення сервера SSH...",
        "Removing the firewall rule for port 22/tcp..." => "Видалення правила брандмауера для порту 22/tcp...",
        "If the firewall is on, port 22/tcp is opened on Private networks, for local addresses only. Your own firewall rules are not changed." => {
            "Якщо брандмауер увімкнено, порт 22/tcp відкривається лише в приватних мережах і лише для локальних адрес. Ваші власні правила брандмауера не змінюються."
        }
        "Turn off SSH access?" => "Вимкнути доступ SSH?",
        "This stops and disables the SSH server (ssh.service and ssh.socket) and removes the port 22/tcp rule that System Properties added. Other firewall rules are not changed." => {
            "Сервер SSH (ssh.service і ssh.socket) буде зупинено й вимкнено, а правило для порту 22/tcp, яке додали «Властивості системи», видалено. Інші правила брандмауера не змінюються."
        }
        "SSH is on. This network is Public, so the firewall still blocks SSH here; set it to Private in the firewall to allow it." => {
            "SSH увімкнено. Ця мережа загальнодоступна, тому брандмауер і далі блокує тут SSH; щоб дозволити, позначте її в брандмауері як приватну."
        }
        "New SSH connections to this computer will be refused; you will be asked for your administrator password." => {
            "Нові підключення SSH до цього комп'ютера буде відхилено; система запитає пароль адміністратора."
        }
        "Turn off" => "Вимкнути",
        "Could not turn on SSH access.\n\n{0}" => "Не вдалося увімкнути доступ SSH.\n\n{0}",
        "Could not turn off SSH access.\n\n{0}" => "Не вдалося вимкнути доступ SSH.\n\n{0}",
        "SSH access is on, but the firewall rule for port 22/tcp could not be added.\n\n{0}" => {
            "Доступ SSH увімкнено, але не вдалося додати правило брандмауера для порту 22/tcp.\n\n{0}"
        }
        "SSH access is off, but the firewall rule for port 22/tcp could not be removed.\n\n{0}" => {
            "Доступ SSH вимкнено, але не вдалося видалити правило брандмауера для порту 22/tcp.\n\n{0}"
        }
        "SSH is on; port 22/tcp was not opened in the firewall (password window closed)." => {
            "SSH увімкнено; порт 22/tcp у брандмауері не відкрито (вікно пароля закрито)."
        }
        "SSH is off; the firewall rule for port 22/tcp was kept (password window closed)." => {
            "SSH вимкнено; правило брандмауера для порту 22/tcp залишено (вікно пароля закрито)."
        }
        "SSH is off; other firewall rules still allow port 22/tcp." => {
            "SSH вимкнено; інші правила брандмауера досі дозволяють порт 22/tcp."
        }
        "SSH access is still being changed." => "Доступ SSH ще змінюється.",
        "If you close System Properties now, a package installation in progress finishes, but the remaining steps (starting the server, the firewall rule) are not done." => {
            "Якщо закрити «Властивості системи» зараз, встановлення пакунка завершиться, але решту кроків (запуск сервера, правило брандмауера) не буде виконано."
        }
        "Port 22/tcp: Allowed (firewall on)" => "Порт 22/tcp: Дозволено (брандмауер увімк.)",
        "Port 22/tcp: Blocked (firewall on)" => "Порт 22/tcp: Заблоковано (брандмауер увімк.)",
        "Port 22/tcp: Not filtered (firewall off)" => "Порт 22/tcp: Не фільтрується (брандмауер вимк.)",
        "Port 22/tcp: Firewall status unknown" => "Порт 22/tcp: Стан брандмауера невідомий",
        "No command found to start NFUA Remote." => "Не знайдено команди для запуску NFUA Remote.",
        "Could not stop NFUA Remote host." => "Не вдалося зупинити хост NFUA Remote.",

        // ---- Main context menu / About / Shortcuts / Exit restart ----
        "Copy computer name" => "Копіювати ім'я комп'ютера",
        "Keyboard Shortcuts" => "Клавіатурні скорочення",
        "About System Properties" => "Про «Властивості системи»",
        "Navigation" => "Навігація",
        "Next tab" => "Наступна вкладка",
        "Previous tab" => "Попередня вкладка",
        "Switch tab" => "Перемкнути вкладку",
        "Switch tabs" => "Перемкнути вкладки",
        "OK / Apply" => "ОК / Застосувати",
        "Cancel / Close" => "Скасувати / Закрити",
        "Computer Name, Hardware, Advanced, System Protection, and Remote settings." => {
            "Ім'я комп'ютера, обладнання, додаткові параметри, захист системи та віддалений доступ."
        }
        "Environment Variables (~/.config/environment.d + /etc/environment via polkit)" => {
            "Змінні середовища (~/.config/environment.d + /etc/environment через polkit)"
        }
        "Environment Variables (~/.config/environment.d + /etc/environment)" => {
            "Змінні середовища (~/.config/environment.d + /etc/environment)"
        }
        "Startup & Recovery (GRUB menu, os-prober, dual-boot clock sync)" => {
            "Завантаження та відновлення (меню GRUB, os-prober, годинник подвійного завантаження)"
        }
        "Startup & Recovery (GRUB, os-prober, dual-boot clock)" => {
            "Завантаження та відновлення (GRUB, os-prober, годинник)"
        }
        "Performance Options, Virtual Memory & CPU Security Mitigations" => {
            "Параметри швидкодії, віртуальна пам'ять і захист ЦП"
        }
        "Performance Options, Virtual Memory & CPU Mitigations" => {
            "Швидкодія, віртуальна пам'ять і захист ЦП"
        }
        "You must restart your computer to apply these changes" => {
            "Щоб застосувати ці зміни, потрібно перезавантажити комп'ютер"
        }
        "You must restart your computer to apply these changes." => {
            "Щоб застосувати ці зміни, потрібно перезавантажити комп'ютер."
        }
        "Before restarting, save any open files and close all programs." => {
            "Перед перезавантаженням збережіть усі відкриті файли та закрийте програми."
        }
        "The computer description was not changed.\n\nThe password window was closed, so nothing was changed." => {
            "Опис комп'ютера не змінено.\n\nВікно введення пароля було закрито, тому нічого не змінено."
        }

        // ---- Shared dialog helpers ----
        "(no change)" => "(без змін)",
        "To undo it from a text console (Ctrl+Alt+F3):" => {
            "Щоб скасувати в текстовій консолі (Ctrl+Alt+F3):"
        }
        "Nothing was changed: the password window was closed." => {
            "Нічого не змінено: вікно пароля було закрито."
        }
        "Dismissed" => "Скасовано",

        // ---- Environment Variables & Sub-dialogs ----
        "Environment Variables" => "Змінні середовища",
        "New values apply to programs started after you sign out and back in." => {
            "Нові значення діятимуть для програм, запущених після повторного входу."
        }
        "System variables" => "Системні змінні",
        "Variable" => "Змінна",
        "Value" => "Значення",
        "Where does each variable come from?" => "Звідки походить кожна змінна?",
        "Variables of this session" => "Змінні цього сеансу",
        "Every variable programs started from the desktop get now, and the files or programs that set it. Greyed in the lists = set by the sign-in or another app." => {
            "Усі змінні, які зараз отримують програми з робочого столу, та файли чи програми, що їх задають. Сірим у списках — задані входом або іншою програмою."
        }
        "Active Session Variables" => "Активні змінні сеансу",
        "Comes from" => "Джерело",
        "Variable name:" => "Ім'я змінної:",
        "Variable value:" => "Значення змінної:",
        "A variable name has letters, digits and _ only, and does not start with a digit." => {
            "Ім'я змінної може містити лише латинські літери, цифри та _ і не може починатися з цифри."
        }
        "Use ${NAME} (or %NAME%) for another variable's value; $$ for a dollar sign." => {
            "Використовуйте ${NAME} (або %NAME%) для підстановки іншої змінної; $$ для знака долара."
        }
        "A system variable is read by the sign-in as it is: no $, quotes or backslashes." => {
            "Системна змінна зчитується при вході безпосередньо: без $, лапок і зворотних похилих рисок."
        }
        "Edit environment variable" => "Зміна змінної середовища",
        "Folders below the greyed row are searched after the system's." => {
            "Пошук у теках нижче сірого рядка виконується після системних."
        }
        "your user variables (only systemd services get it: programs started from the desktop keep the session's own value)" => {
            "ваші змінні користувача (отримають лише служби systemd; програми робочого столу збережуть власне значення сеансу)"
        }
        "your user variables (every program you start)" => {
            "ваші змінні користувача (кожна запущена вами програма)"
        }
        "/etc/environment: every account, sudo and ssh sign-ins" => {
            "/etc/environment: усі облікові записи, входи через sudo і ssh"
        }
        "It takes effect at the next sign-in." => "Набуде чинності після наступного входу.",
        "Change the system environment variables?" => "Змінити системні змінні середовища?",
        "System variables are in /etc/environment: every account on this PC gets them at sign-in, and so do sudo and ssh sign-ins (system services keep their own)." => {
            "Системні змінні містяться в /etc/environment: кожен обліковий запис на цьому ПК отримує їх під час входу, як і сеанси sudo та ssh (системні служби мають власні)."
        }
        "A copy of the file is kept first (/var/lib/nfua-sysprop/backups)." => {
            "Перед зміною зберігається резервна копія файлу (/var/lib/nfua-sysprop/backups)."
        }
        "You are asked for your password next." => "Далі система запитає ваш пароль.",

        // ---- Startup & Recovery dialog ----
        "The installed System Properties helper is older than this window." => {
            "Встановлений помічник властивостей системи старіший за це вікно."
        }
        "os-prober is not installed (package os-prober)." => {
            "os-prober не встановлено (пакет os-prober)."
        }
        "os-prober found no other system the last time the boot menu was made." => {
            "os-prober не знайшов інших систем під час останньої побудови меню завантаження."
        }
        "Off: other systems are not added to the boot menu." => {
            "Вимкнено: інші системи не додаються до меню завантаження."
        }
        "What os-prober put into the boot menu shows once the helper can read it." => {
            "Записи os-prober у меню завантаження з'являться, щойно помічник зможе їх прочитати."
        }
        "The list then shows only while you hold Esc as the PC starts." => {
            "Тоді список показується лише за утримання клавіші Esc під час запуску ПК."
        }
        "Default operating system:" => "Операційна система за замовчуванням:",
        "System startup" => "Завантаження системи",
        "Time to display list of OSes:" => "Час показу списку ОС:",
        "Time for recovery options:" => "Час показу параметрів відновлення:",
        "seconds" => "сек.",
        "Show other operating systems at startup" => "Показувати інші ОС під час запуску",
        "Look for them now..." => "Знайти їх зараз...",
        "Dual-boot systems may keep the hardware clock in local time while Linux uses UTC; when they differ, the clock is hours off after switching. For UTC, import the saved file and restart." => {
            "У подвійному завантаженні інша ОС може зберігати апаратний годинник у місцевому часі, а Linux — у UTC; через це час відрізняється на кілька годин. Для UTC імпортуйте збережений файл і перезавантажтеся."
        }
        "Hardware clock in UTC (requires RealTimeIsUniversal on the other OS)" => {
            "Апаратний годинник у UTC (потрібно RealTimeIsUniversal в іншій ОС)"
        }
        "Dual boot: keep the clock in step" => "Подвійне завантаження: синхронізація годинника",
        "Hardware clock in local time" => "Апаратний годинник у місцевому часі",
        "Save registry file..." => "Зберегти файл реєстру...",
        "System failure" => "Збій системи",
        "Write an event to the system log" => "Записати подію до системного журналу",
        "Automatically restart" => "Виконати автоматичне перезавантаження",
        "Write debugging information" => "Запис налагоджувальної інформації",
        "Automatic memory dump" => "Автоматичний дамп пам'яті",
        "Dump file:" => "Файл дампа:",
        "Overwrite any existing file" => "Перезаписувати наявний файл",
        "Disable automatic deletion when disk space is low" => {
            "Не видаляти автоматично за нестачі місця на диску"
        }
        "kdump is not installed, so Linux keeps no crash dumps here; after a kernel panic the PC restarts as the kernel decides." => {
            "kdump не встановлено, тому дампів аварій тут немає; після паніки ядра ПК перезавантажується за правилами ядра."
        }
        "Show changes..." => "Показати зміни...",
        "The file was not saved." => "Файл не збережено.",
        "os-prober found no other operating system on this PC's drives." => {
            "os-prober не знайшов інших операційних систем на дисках цього ПК."
        }
        "os-prober could not look for other systems." => {
            "os-prober не зміг знайти інші системи."
        }
        "What OK would write to /etc/default/grub (then update-grub rebuilds the boot menu; it also looks for other systems with os-prober):" => {
            "Що буде записано в /etc/default/grub після натискання ОК (далі update-grub перебудує меню завантаження та перевірить інші системи через os-prober):"
        }
        "Change how the hardware clock keeps time?" => {
            "Змінити режим апаратного годинника?"
        }
        "Some operating systems read the hardware clock as local time, Linux as UTC (world time). When they disagree, the clock is off by your time zone's hours after switching systems." => {
            "Деякі ОС зчитують апаратний годинник як місцевий час, а Linux — як UTC. Коли режими різні, час після перемикання систем зсувається на часовий пояс."
        }
        "Hardware clock in local time: another OS then shows the right time with no change there." => {
            "Апаратний годинник у місцевому часі: інша ОС показуватиме правильний час без додаткових налаштувань."
        }
        "Hardware clock in UTC: another OS needs the registry file (RealTimeIsUniversal=1), or its clock is off by your time zone's hours." => {
            "Апаратний годинник у UTC: для іншої ОС потрібен файл реєстру (RealTimeIsUniversal=1), інакше час зсунеться на години часового поясу."
        }
        "You are asked for your password (timedated)." => "Система запитає пароль (timedated).",
        "Now: UTC, as Linux keeps it; dual-boot OS needs RealTimeIsUniversal=1 to agree." => {
            "Зараз: UTC (стандарт Linux; іншій ОС потрібне RealTimeIsUniversal=1)."
        }
        "The hardware clock keeps UTC now. Save the registry file with \"Save registry file...\" below; OK closes this window." => {
            "Апаратний годинник тепер працює в UTC. Збережіть файл реєстру кнопкою «Зберегти файл реєстру...» нижче; ОК закриє це вікно."
        }
        "The hardware clock now keeps UTC.\n\nSave the registry file (the button in this dialog) and import it in the other OS, or its clock is off after the next switch." => {
            "Апаратний годинник тепер працює в UTC.\n\nЗбережіть файл реєстру (кнопка у цьому вікні) та імпортуйте його в іншій ОС, інакше її годинник показуватиме хибний час."
        }
        "Change how this PC starts?" => "Змінити параметри запуску цього ПК?",
        "A wrong default can start another system instead of this one." => {
            "Неправильний вибір за замовчуванням може запустити іншу систему замість цієї."
        }
        "/etc/default/grub is copied first; update-grub then rebuilds the boot menu, and if it fails both files are put back." => {
            "/etc/default/grub спершу резервується; далі update-grub перебудовує меню завантаження, і в разі помилки обидва файли відновлюються."
        }
        "You are asked for your password every time." => "Пароль запитується кожного разу.",
        "The boot menu was rebuilt." => "Меню завантаження перебудовано.",

        // ---- Performance Options + Virtual Memory + Mitigations ----
        "All visual effects apply live with zero full-screen compositor overhead — fullscreen games stay at native latency." => {
            "Усі візуальні ефекти застосовуються миттєво без навантаження від повноекранного композитора — повноекранні ігри зберігають нативну затримку."
        }
        "Virtual Memory" => "Віртуальна пам'ять",
        "Automatically manage paging file size for all drives" => {
            "Автоматично керувати розміром файлу довантаження для всіх дисків"
        }
        "Paging file size for each drive" => "Розмір файлу довантаження для кожного диска",
        "Drive [Volume Label]" => "Диск [мітка тому]",
        "Paging File Size (MB)" => "Файл довантаження (МБ)",
        "Custom size:" => "Користувацький розмір:",
        "System managed size" => "Розмір визначається системою",
        "No paging file" => "Без файлу довантаження",
        "Total paging file size for all drives" => "Загальний розмір файлу довантаження для всіх дисків",
        "Minimum allowed:" => "Мінімально допустимо:",
        "Recommended:" => "Рекомендовано:",
        "Currently allocated:" => "Зараз виділено:",
        "Swappiness / page-cluster:" => "Swappiness / page-cluster:",
        "Swap is tuned by hand; it is shown here, not changed." => {
            "Область підкачування налаштовано вручну; тут вона лише відображається."
        }
        "Performance Options" => "Параметри швидкодії",
        "Visual Effects" => "Візуальні ефекти",
        "Data Execution Prevention" => "Запобігання виконанню даних",
        "CPU Mitigations" => "Захист ЦП",
        "Select settings for the appearance and performance of NFUA OS on this computer" => {
            "Виберіть параметри оформлення та швидкодії NFUA OS для цього комп'ютера"
        }
        "Let NFUA OS choose what's best for my computer" => {
            "Дозволити NFUA OS обрати найкращі параметри"
        }
        "Adjust for best appearance" => "Забезпечити найкращий вигляд",
        "Adjust for best performance" => "Забезпечити найкращу швидкодію",
        "Custom:" => "Особливі параметри:",
        "Smooth edges of screen fonts" => "Згладжувати нерівності екранних шрифтів",
        "Rounded window corners" => "Заокруглені кути вікон",
        "Animate windows with Crisp Springs motion" => "Плавна пружинна анімація вікон Crisp Springs",
        "Snap windows automatically when dragged to screen edges" => {
            "Автоматично прикріплювати вікна при перетягуванні до країв екрана"
        }
        "Show Snap Assist to tile neighboring windows" => {
            "Показувати підказки розміщення сусідніх вікон"
        }
        "Show top-edge Snap Layouts bar when dragging windows" => {
            "Показувати верхню панель макетів при перетягуванні вікон"
        }
        "Show Snap Layouts grid when hovering Maximize" => {
            "Показувати сітку макетів при наведенні на «Розгорнути»"
        }
        "Hold Shift while dragging for power layout zones" => {
            "Утримувати Shift при перетягуванні для розширених зон макета"
        }
        "Resize adjacent snapped windows together" => {
            "Змінювати розмір суміжних прикріплених вікон разом"
        }
        "Remember last window position and size" => {
            "Запам'ятовувати останню позицію та розмір вікон"
        }
        "Show live window preview thumbnails on taskbar hover" => {
            "Показувати ескізи вікон при наведенні на панель завдань"
        }
        "Show thumbnails instead of icons on the desktop" => {
            "Показувати ескізи замість значків на робочому столі"
        }
        "Show content previews on folder icons" => {
            "Показувати попередній перегляд вмісту на значках тек"
        }
        "Use drop shadows for icon labels on the desktop" => {
            "Відкидати тіні підписів значків на робочому столі"
        }
        "Modern Titanium Neon shell style" => "Сучасний стиль оболонки Titanium Neon",
        "Processor scheduling" => "Розподіл ресурсів процесора",
        "Choose how to allocate processor resources." => {
            "Виберіть спосіб розподілу ресурсів процесора."
        }
        "Adjust for best performance of:" => "Оптимізувати швидкодію для:",
        "Programs" => "Програм",
        "Background services" => "Фонових служб",
        "Virtual memory" => "Віртуальна пам'ять",
        "A paging file is an area on the hard disk that NFUA OS uses as if it were RAM." => {
            "Файл довантаження (підкачування) — це область пам'яті, яку NFUA OS використовує як додаткову ОЗП."
        }
        "Data Execution Prevention (DEP)" => "Запобігання виконанню даних (DEP)",
        "Helps protect memory against damage from unauthorized code execution" => {
            "Допомагає захистити пам'ять від виконання несанкціонованого коду"
        }
        "Turn on DEP for essential NFUA OS programs and services only" => {
            "Увімкнути DEP лише для основних програм і служб NFUA OS"
        }
        "Turn on DEP for all programs and services except those I select:" => {
            "Увімкнути DEP для всіх програм і служб, крім вибраних:"
        }
        "Your computer's processor supports hardware-based DEP (the NX bit), and Linux uses it for all programs." => {
            "Процесор комп'ютера підтримує апаратний DEP (біт NX), і Linux використовує його для всіх програм."
        }
        "The NX bit was not found in /proc/cpuinfo." => "Біт NX не знайдено у /proc/cpuinfo.",
        "CPU security mitigations status" => "Стан апаратних заходів безпеки ЦП",
        "Boot policy (/etc/default/grub.d/60-nfua-mitigations.cfg)" => {
            "Політика завантаження (/etc/default/grub.d/60-nfua-mitigations.cfg)"
        }
        "On — Safe Default (recommended)" => "Увімкнено — безпечно за замовчуванням (рекомендовано)",
        "Off — Max Performance (mitigations=off)" => {
            "Вимкнено — максимальна швидкодія (mitigations=off)"
        }
        "Trade-off disclosure: Disabling CPU mitigations stops hardware and kernel protections against speculative-execution and side-channel leaks. Changes require a reboot and administrator password." => {
            "Попередження: вимкнення заходів безпеки ЦП відключає захист від атак спекулятивного виконання та сторонніх каналів. Потрібні пароль адміністратора та перезавантаження."
        }
        "Kernel CPU Vulnerability Status" => "Стан вразливостей ЦП у ядрі",
        "Vulnerability" => "Вразливість",
        "Status" => "Стан",
        "CPU Security Mitigations" => "Захист безпеки ЦП",
        "Enable CPU security mitigations (Safe Default)?" => {
            "Увімкнути заходи безпеки ЦП (безпечно за замовчуванням)?"
        }
        "Disable CPU security mitigations (mitigations=off)?" => {
            "Вимкнути заходи безпеки ЦП (mitigations=off)?"
        }
        "CPU speculative-execution mitigations will be restored to their safe defaults at the next boot." => {
            "Захист від спекулятивного виконання ЦП буде відновлено під час наступного завантаження."
        }
        "Disabling mitigations removes speculative-execution protections to maximize CPU speed. Never run untrusted code in this mode." => {
            "Вимкнення знімає захист від спекулятивного виконання задля максимальної швидкості ЦП. Ніколи не запускайте недовірений код у цьому режимі."
        }
        "Creates an atomic backup and runs update-grub (auto-rollback on error)." => {
            "Створює атомарну резервну копію та запускає update-grub (автовідкат у разі помилки)."
        }
        "Requires administrator authentication and a computer restart to take effect." => {
            "Вимагає автентифікації адміністратора та перезавантаження комп'ютера."
        }

        // ---- User Profiles Dialog ----
        "User profiles contain settings for desktops and other information related to your sign-in. A different profile can be created on each computer you use, or you can select a roaming profile." => {
            "Профілі користувачів містять параметри стільниць та інші відомості для входу. Для кожного комп'ютера можна створити окремий або переміщуваний профіль."
        }
        "Profiles stored on this computer" => "Профілі, збережені на цьому комп'ютері",
        "Name" => "Ім'я",
        "Size" => "Розмір",
        "Type" => "Тип",
        "Modified" => "Змінено",
        "To create new user accounts, open User Accounts in Control Panel." => {
            "Щоб створити нові облікові записи, відкрийте «Облікові записи» на панелі керування."
        }

        // ---- Computer Name / Domain Changes ----
        "Computer Name/Domain Changes" => "Зміна імені комп'ютера або домену",
        "The new computer name may contain only letters (a-z, A-Z), numbers (0-9) and hyphens (-), may not start or end with a hyphen and may not be only numbers." => {
            "Нове ім'я комп'ютера може містити лише латинські літери (a-z, A-Z), цифри (0-9) та дефіс (-), не може починатися чи закінчуватися дефісом або складатися лише з цифр."
        }
        "Change the name and network identity of this computer." => {
            "Змініть ім'я та мережеву ідентифікацію цього комп'ютера."
        }
        "Member of" => "Є членом",
        "Domain:" => "Домену:",
        "DNS Suffix and NetBIOS Computer Name" => "DNS-суфікс і NetBIOS-ім'я комп'ютера",
        "This name is used for interoperability with older computers and services (Samba's folder sharing)." => {
            "Це ім'я використовується для сумісності зі старішими комп'ютерами та службами (спільні теки Samba)."
        }
        "A copy of /etc/hostname and /etc/hosts is kept first; you are asked for your password." => {
            "Спершу зберігається копія /etc/hostname і /etc/hosts; система запитає ваш пароль."
        }

        // ---- Units & short status fragments ----
        "GB" => "ГБ",
        "MB" => "МБ",
        "KB" => "КБ",
        "B" => "Б",
        "never" => "ніколи",
        "(succeeded)" => "(успішно)",
        "(system)" => "(системний)",
        "(user service)" => "(служба користувача)",
        "not known" => "невідомо",
        "unavailable" => "недоступний",
        "space not measured yet" => "розмір ще не виміряно",
        "Protection is off: no restore points are made." => {
            "Захист вимкнено: точки відновлення не створюються."
        }
        "No restore points yet." => "Точок відновлення ще немає.",
        "Network time is off, so neither system corrects the clock on its own." => {
            "Мережевий час вимкнено, тому жодна система не коригує годинник самостійно."
        }
        "It runs the backup's system unit now." => {
            "Це запустить системний модуль копіювання просто зараз."
        }
        "Enable remote SSH access?" => "Увімкнути віддалений доступ SSH?",
        "Install the SSH server?" => "Встановити сервер SSH?",
        "Install" => "Встановити",
        "Installing..." => "Встановлення...",
        "This installs OpenSSH, then enables and starts ssh.service and configures it to start at boot." => {
            "Буде встановлено OpenSSH, після чого ssh.service буде увімкнено, запущено й налаштовано на запуск під час ввімкнення ПК."
        }
        "The openssh-server package is downloaded and installed, with a restore point first." => {
            "Пакунок openssh-server буде завантажено й встановлено; перед цим створюється точка відновлення."
        }
        "Waiting for the administrator password..." => "Очікування пароля адміністратора...",
        "Preparing the installation..." => "Підготовка до встановлення...",
        "Refreshing the package lists..." => "Оновлення списків пакунків...",
        "Downloading... {0}%" => "Завантаження... {0}%",
        "Installing... {0}%" => "Встановлення... {0}%",
        "Starting the SSH server..." => "Запуск сервера SSH...",
        "Could not install the SSH server.\n\n{0}" => "Не вдалося встановити сервер SSH.\n\n{0}",
        "Wait" => "Зачекати",
        "Close anyway" => "Усе одно закрити",
        "Enable SSH" => "Увімкнути SSH",
        "This enables and starts ssh.service (OpenSSH) and configures it to start at boot." => {
            "Це увімкне та запустить ssh.service (OpenSSH) і налаштує його запуск під час ввімкнення ПК."
        }
        "Remote users will be able to sign in over port 22/tcp whenever the firewall or network permits it." => {
            "Віддалені користувачі зможуть підключатися до порту 22/tcp, якщо це дозволяє брандмауер або мережа."
        }
        "Make sure local accounts use strong passwords or SSH keys; you will be asked for your administrator password." => {
            "Переконайтеся, що облікові записи мають надійні паролі або ключі SSH; система запитає пароль адміністратора."
        }
        "New User Variable" => "Нова змінна користувача",
        "New System Variable" => "Нова системна змінна",
        "Edit User Variable" => "Зміна змінної користувача",
        "Edit System Variable" => "Зміна системної змінної",
        "If it is wrong, the next sign-in may show no windows at all or lose your files' places." => {
            "Якщо значення хибне, наступний вхід може не відкрити жодного вікна або втратити ваші теки."
        }
        "Wrong code there can stop programs, sudo and the sign-in from starting, and it runs with the rights of every account that signs in." => {
            "Помилковий код може заблокувати запуск програм, sudo і вхід у систему та виконується з правами кожного користувача."
        }
        "Without /usr/bin and /bin the sign-in, sudo and most commands are not found; a folder in front of the system's own (or a relative one) runs its programs instead of the real commands, also for root sign-ins." => {
            "Без /usr/bin і /bin не працюватимуть вхід, sudo та більшість команд; зайва або відносна тека попереду може підмінити системні утиліти, зокрема для root."
        }

        // ---- Parameterized UI templates ----
        "Compressed swap in RAM ({0})" => "Стиснена підкачка в ОЗП ({0})",
        "{0} on the system drive" => "{0} на системному диску",
        "{0} (yours)" => "{0} (ваш)",
        "Managed by {0}" => "Керується: {0}",
        "Set by {0}" => "Задано: {0}",
        "From the package file {0}: set a system variable of the same name to override it" => {
            "З файлу пакета {0}: створіть однойменну системну змінну, щоб перевизначити її"
        }
        "{0} MB (priority {1})" => "{0} МБ (пріоритет {1})",
        "Restore points do not answer: {0}" => "Точки відновлення не відповідають: {0}",
        "1 restore point, using {0}" => "1 точка відновлення, використано {0}",
        "{0} restore points, using {1}" => "{0} точок відновлення, використано {1}",
        "; newest: {0} {1}" => "; найновіша: {0} {1}",
        "A restore to {0} runs at the next start." => {
            "Відновлення до {0} запуститься при наступному старті."
        }
        "{0} (it reads the boot menu, which only root may read, and changes it)." => {
            "{0} (він читає та змінює меню завантаження, доступне лише root)."
        }
        "{0} is set by the sign-in itself (LightDM, systemd, your account)." => {
            "{0} задається самим входом у систему (LightDM, systemd, ваш обліковий запис)."
        }
        "{0} makes programs load or run extra code first (a library, module, plugin or start-up script)." => {
            "{0} змушує програми спершу завантажувати або виконувати додатковий код (бібліотеку, модуль, плагін чи скрипт)."
        }
        "{0} decides where every command is found." => {
            "{0} визначає, де система шукає всі команди."
        }
        "Restart required to apply the new computer name ({0})." => {
            "Потрібне перезавантаження, щоб застосувати нове ім'я комп'ютера ({0})."
        }
        "Remove the old name {0} from /etc/hosts" => {
            "Прибрати старе ім'я {0} із /etc/hosts"
        }
        "Not readable: {0}" => "Не вдається прочитати: {0}",
        "Last run: {0}{1}.  Next run: {2}." => "Останній запуск: {0}{1}.  Наступний: {2}.",
        "No backups are listed. Add your backup timers to {0}." => {
            "Резервних копій не додано. Додайте таймери копіювання до {0}."
        }
        "Status: {0}{1}" => "Стан: {0}{1}",
        "OpenSSH server: {0}\nxrdp: {1}\n{2}" => "Сервер OpenSSH: {0}\nxrdp: {1}\n{2}",
        "/etc/hosts was not changed.\n\n{0}" => "/etc/hosts не змінено.\n\n{0}",
        "What: {0}\n\nWhere: {1}\n\nRestore: {2}\n\nSchedule: user timer {3} ({4}). Size: {5}\n\nTo turn it on or off, use the Task Scheduler." => {
            "Що: {0}\n\nКуди: {1}\n\nВідновлення: {2}\n\nРозклад: користувацький таймер {3} ({4}). Розмір: {5}\n\nЩоб увімкнути або вимкнути його, відкрийте Планувальник завдань."
        }
        "What: {0}\n\nWhere: {1}\n\nRestore: {2}\n\nSchedule: system timer {3} ({4}). Size: {5}\n\nTo turn it on or off, use the Task Scheduler." => {
            "Що: {0}\n\nКуди: {1}\n\nВідновлення: {2}\n\nРозклад: системний таймер {3} ({4}). Розмір: {5}\n\nЩоб увімкнути або вимкнути його, відкрийте Планувальник завдань."
        }
        "Run the backup \"{0}\" now?" => "Запустити резервне копіювання «{0}» зараз?",
        "It runs as the system unit {0}; you are asked for your password." => {
            "Запуск відбувається як системний модуль {0}; система запитає пароль."
        }
        "The backup did not start.\n\n{0}" => "Резервне копіювання не запустилося.\n\n{0}",
        "Could not change NFUA Remote startup setting.\n\n{0}" => {
            "Не вдалося змінити автозапуск NFUA Remote.\n\n{0}"
        }
        "Could not toggle NFUA Remote host.\n\n{0}" => "Не вдалося перемкнути стан хоста NFUA Remote.\n\n{0}",
        "Could not change the SSH server.\n\n{0}" => "Не вдалося змінити стан сервера SSH.\n\n{0}",
        "The computer description was not changed.\n\n{0}" => {
            "Опис комп'ютера не змінено.\n\n{0}"
        }
        "Type {0} to confirm:" => "Введіть {0} для підтвердження:",
        "{0} already exists: use Edit." => "{0} уже існує: скористайтеся «Змінити».",
        "{0}   (system + sign-in: 1 folder)" => "{0}   (система + вхід: 1 тека)",
        "{0}   (system + sign-in: {1} folders)" => "{0}   (система + вхід: {1} тек)",
        "Missing: {0}. Without them the sign-in, sudo and most commands are not found." => {
            "Бракує: {0}. Без них не працюватимуть вхід, sudo та більшість команд."
        }
        "At the next sign-in your own files ({0}) also reach programs started from the desktop, not only services." => {
            "Під час наступного входу ваші файли ({0}) також діятимуть для програм робочого столу, а не лише для служб."
        }
        "User variables for {0}" => "Змінні користувача для {0}",
        "Changing {0} can break the next sign-in" => "Зміна {0} може зламати наступний вхід",
        "Where: {0}" => "Де: {0}",
        "Variables: {0}" => "Змінні: {0}",
        "The system variables were not changed.\n\n{0}" => "Системні змінні не змінено.\n\n{0}",
        "Your user variables were not saved:\n\n{0}" => "Ваші змінні користувача не збережено:\n\n{0}",
        "(current: {0})" => "(поточна: {0})",
        "In the boot menu now: {0}." => "Зараз у меню завантаження: {0}.",
        "The clock mode could not be read (timedated): {0}" => {
            "Не вдалося прочитати режим годинника (timedated): {0}"
        }
        "Now: local time ({0})." => "Зараз: місцевий час ({0}).",
        "On this PC the list still shows for {0} seconds: the boot loader always shows it when the time is 0 and another system is found." => {
            "На цьому ПК список усе одно показується {0} с: завантажувач завжди відкриває меню, коли час 0 і знайдено іншу систему."
        }
        "Saved {0}.\n\nIn the other OS: open it (double-click, Yes), then restart. From then on it keeps the hardware clock in UTC, as Linux does." => {
            "Збережено {0}.\n\nВ іншій ОС: відкрийте файл (подвійний клік, «Так»), а потім перезавантажтеся. Відтоді вона триматиме апаратний годинник у UTC, як Linux."
        }
        "{0} on {1}" => "{0} на {1}",
        "os-prober found:\n\n{0}" => "os-prober знайшов:\n\n{0}",
        "The clock mode was not changed: {0}" => "Режим годинника не змінено: {0}",
        "The boot menu was not changed: {0}" => "Меню завантаження не змінено: {0}",
        "Selected drive:   {0}" => "Вибраний диск:   {0}",
        "Total paging file size for all drives:   {0}" => {
            "Загальний обсяг файлу довантаження:   {0}"
        }
        "Current boot:   {0}" => "Поточне завантаження:   {0}",
        "{0} (pending reboot)" => "{0} (потрібне перезавантаження)",
        "Next boot:      {0}" => "Наступне завантаження: {0}",
        "{0} entries ({1} mitigated, {2} vulnerable, {3} not affected)" => {
            "{0} записів ({1} пом'якшено, {2} вразливі, {3} не стосується)"
        }
        "Full computer name:  {0}" => "Повне ім'я комп'ютера:  {0}",
        "NetBIOS computer name: {0}" => "NetBIOS-ім'я комп'ютера: {0}",
        "The computer name is longer than 15 characters. Older computers and folder sharing (Samba's NetBIOS name) will see it shortened to \"{0}\". Do you want to continue?" => {
            "Ім'я комп'ютера довше за 15 символів. Старіші системи та спільні теки (NetBIOS-ім'я Samba) бачитимуть його скороченим до «{0}». Продовжити?"
        }
        "Rename this computer to {0}?" => "Перейменувати цей комп'ютер на {0}?",
        "The new name takes effect when you restart the PC. Things that know this PC as {0}:" => {
            "Нове ім'я почне діяти після перезавантаження. Для вузлів, які знали цей ПК як {0}:"
        }
        "Other computers: drive mappings and ssh known_hosts entries for {0} stop matching." => {
            "Інші комп'ютери: підключені диски та записи ssh known_hosts для {0} перестануть збігатися."
        }
        "Devices and services on your network that use {0}.local." => {
            "Пристрої та служби в мережі, що використовують {0}.local."
        }
        "The computer was not renamed.\n\n{0}" => "Комп'ютер не перейменовано.\n\n{0}",
        "The package manager stopped with exit code {0}." => "Менеджер пакунків завершився з кодом {0}.",
        "Could not undo: {0}" => "Не вдалося скасувати: {0}",
        "Already done: {0}" => "Уже виконано: {0}",

        _ => key,
    }
}

pub fn tr_dyn<'a>(s: &'a str) -> Cow<'a, str> {
    if is_en() {
        return Cow::Borrowed(s);
    }
    let cat = nfua_common_rs::i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    if is_uk() {
        let tr_s = tr_exact_uk(s);
        if tr_s != s {
            return Cow::Borrowed(tr_s);
        }
    }
    if let Some(rest) = s.strip_prefix("Compressed swap in RAM (").and_then(|x| x.strip_suffix(')')) {
        return Cow::Owned(tr("Compressed swap in RAM ({0})").replace("{0}", rest));
    }
    if let Some(rest) = s.strip_suffix(" on the system drive") {
        return Cow::Owned(tr("{0} on the system drive").replace("{0}", rest));
    }
    if let Some(rest) = s.strip_suffix(" (yours)") {
        return Cow::Owned(tr("{0} (yours)").replace("{0}", rest));
    }
    if let Some(code) = s.strip_prefix("The package manager stopped with exit code ").and_then(|x| x.strip_suffix('.')) {
        return Cow::Owned(tr("The package manager stopped with exit code {0}.").replace("{0}", code));
    }
    if let Some(rest) = s.strip_prefix("Managed by ") {
        return Cow::Owned(tr("Managed by {0}").replace("{0}", rest));
    }
    if let Some(rest) = s.strip_prefix("Set by ") {
        return Cow::Owned(tr("Set by {0}").replace("{0}", rest));
    }
    if let Some(rest) = s.strip_prefix("From the package file ") {
        if let Some((p, _)) = rest.split_once(": set a system variable of the same name to override it") {
            return Cow::Owned(
                tr("From the package file {0}: set a system variable of the same name to override it")
                    .replace("{0}", p),
            );
        }
    }
    Cow::Borrowed(s)
}

fn tr_exact_uk(s: &str) -> &str {
    match s {
        "The password window was closed, so SSH access was not turned on. Nothing was left changed." => {
            "Вікно пароля закрито, тому доступ SSH не увімкнено. Нічого не залишилося зміненим."
        }
        "SSH access could not be turned on, and the steps already done could not all be undone. Check the SSH server in Services." => {
            "Не вдалося увімкнути доступ SSH, і не всі вже виконані кроки вдалося скасувати. Перевірте сервер SSH у «Службах»."
        }
        "The password window was closed part-way: SSH access is only partly off. Click the checkbox again to finish." => {
            "Вікно пароля закрито на півдорозі: доступ SSH вимкнено лише частково. Клацніть прапорець ще раз, щоб завершити."
        }
        "The SSH server is not running after the start." => "Після запуску сервер SSH не працює.",
        "The service did not start." => "Служба не запустилася.",
        "The service did not stop." => "Служба не зупинилася.",
        "The service did not finish starting in time." => "Служба не встигла запуститися вчасно.",
        "The service did not finish stopping in time." => "Служба не встигла зупинитися вчасно.",
        "The change was saved, but systemd did not reload its settings." => {
            "Зміну збережено, але systemd не перечитав свої налаштування."
        }
        "The system did not answer in time." => "Система не відповіла вчасно.",
        "The package helper stopped answering." => "Помічник пакунків перестав відповідати.",
        "The package helper gave an unreadable answer." => "Помічник пакунків дав незрозумілу відповідь.",
        "The installation was cancelled." => "Встановлення скасовано.",
        "The package manager failed." => "Помилка менеджера пакунків.",
        "The system bus connection closed." => "З'єднання із системною шиною закрито.",
        "Turning on SSH access requires confirmation." => "Щоб увімкнути доступ SSH, потрібне підтвердження.",
        "Turning off SSH access requires confirmation." => "Щоб вимкнути доступ SSH, потрібне підтвердження.",
        "The package was installed, but systemd does not know ssh.service yet. Reopen System Properties." => {
            "Пакунок встановлено, але systemd ще не бачить ssh.service. Відкрийте «Властивості системи» ще раз."
        }
        "The package helper (nfua-helperd) is not installed, so packages cannot be installed from here." => {
            "Помічник пакунків (nfua-helperd) не встановлено, тому встановлювати пакунки звідси неможливо."
        }
        "The System Properties helper is not installed: run nfua-sysprop's installer." => {
            "Помічник властивостей системи не встановлено: запустіть інсталятор nfua-sysprop."
        }
        "Started from an automation session (agent marker variables): this window only shows the settings. To change something, open System Properties from the Start menu, the Control Panel or the Run box (sysdm.cpl)." => {
            "Запущено із сеансу автоматизації: це вікно працює лише для перегляду. Щоб змінити параметри, відкрийте «Властивості системи» з меню Пуск, Панелі керування або вікна «Виконати» (sysdm.cpl)."
        }
        "Read-only mode ($NFUA_SYSPROP_READONLY): nothing is changed." => {
            "Режим лише для читання ($NFUA_SYSPROP_READONLY): зміни заборонені."
        }
        "Inside a test harness only the stand-in services may be changed." => {
            "У тестовому середовищі дозволено змінювати лише імітовані служби."
        }
        "On — Safe Default" => "Увімкнено — безпечно за замовчуванням",
        "Off — Max Performance" => "Вимкнено — максимальна швидкодія",
        "LightDM, at sign-in" => "LightDM, при вході",
        "your account (/etc/passwd), at sign-in" => "ваш обліковий запис (/etc/passwd), при вході",
        "your account, at sign-in" => "ваш обліковий запис, при вході",
        "systemd-logind, at sign-in" => "systemd-logind, при вході",
        "LightDM (the chosen session)" => "LightDM (обраний сеанс)",
        "systemd (the user's session bus)" => "systemd (шина сеансу користувача)",
        "startxfce4 / Xsession" => "startxfce4 / Xsession",
        "startxfce4 / Xsession (60x11-common_xdg_path)" => "startxfce4 / Xsession (60x11-common_xdg_path)",
        "the shell" => "оболонка",
        "your language setting (/etc/default/locale, ~/.pam_environment)" => {
            "налаштування мови (/etc/default/locale, ~/.pam_environment)"
        }
        "your language setting" => "налаштування мови",
        "the SSH agent (Xsession 90x11-common_ssh-agent / gnome-keyring)" => {
            "SSH-агент (Xsession 90x11-common_ssh-agent / gnome-keyring)"
        }
        "the GPG agent" => "GPG-агент",
        "a program started before this one (not in any sign-in file)" => {
            "програма, запущена раніше за цю (не у файлах входу)"
        }
        "Settings > Display > Scale and layout (~/.xsessionrc)" => {
            "Параметри > Дисплей > Масштаб і макет (~/.xsessionrc)"
        }
        "~/.xsessionrc: the Qt look (qt6ct), kept by the coordinator" => {
            "~/.xsessionrc: оформлення Qt (qt6ct), підтримується координатором"
        }
        other => tr_if_known_key(other),
    }
}

fn tr_if_known_key(s: &str) -> &str {
    match s {
        "Installing..." => tr("Installing..."),
        "Port 22/tcp: Allowed (firewall on)" => tr("Port 22/tcp: Allowed (firewall on)"),
        "Port 22/tcp: Blocked (firewall on)" => tr("Port 22/tcp: Blocked (firewall on)"),
        "Port 22/tcp: Not filtered (firewall off)" => tr("Port 22/tcp: Not filtered (firewall off)"),
        "Port 22/tcp: Firewall status unknown" => tr("Port 22/tcp: Firewall status unknown"),
        "Unknown" => tr("Unknown"),
        "Running" => tr("Running"),
        "On" => tr("On"),
        "Off" => tr("Off"),
        "Local" => tr("Local"),
        _ => s,
    }
}

/// The detail lines under an SSH access error: the steps it could not undo or had already done
/// read in the user's language; tool output (apt, systemd) stays as it came.
pub fn ssh_detail_tr(detail: &str) -> String {
    if is_en() {
        return detail.to_string();
    }
    detail
        .lines()
        .map(|l| {
            if let Some(rest) = l.strip_prefix("Could not undo: ") {
                tr("Could not undo: {0}").replace("{0}", rest)
            } else if let Some(rest) = l.strip_prefix("Already done: ") {
                tr("Already done: {0}").replace("{0}", rest)
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Status-line text for an "Enable / disable SSH access" step.
pub fn ssh_access_status(stage: &crate::remote_ssh::AccessStage) -> String {
    let (key, pct) = stage.text();
    let t = match key {
        "Waiting for the administrator password..." => tr("Waiting for the administrator password..."),
        "Preparing the installation..." => tr("Preparing the installation..."),
        "Refreshing the package lists..." => tr("Refreshing the package lists..."),
        "Downloading... {0}%" => tr("Downloading... {0}%"),
        "Installing... {0}%" => tr("Installing... {0}%"),
        "Starting the SSH server..." => tr("Starting the SSH server..."),
        "Opening port 22/tcp in the firewall..." => tr("Opening port 22/tcp in the firewall..."),
        "Stopping the SSH server..." => tr("Stopping the SSH server..."),
        "Removing the firewall rule for port 22/tcp..." => tr("Removing the firewall rule for port 22/tcp..."),
        other => other,
    };
    match pct {
        Some(p) => t.replace("{0}", &p.to_string()),
        None => t.to_string(),
    }
}

pub fn format_size(bytes: u64) -> String {
    let raw = crate::sysinfo::format_size(bytes);
    if is_en() {
        return raw;
    }
    if let Some(n) = raw.strip_suffix(" GB") {
        format!("{n} {}", tr("GB"))
    } else if let Some(n) = raw.strip_suffix(" MB") {
        format!("{n} {}", tr("MB"))
    } else if let Some(n) = raw.strip_suffix(" KB") {
        format!("{n} {}", tr("KB"))
    } else if let Some(n) = raw.strip_suffix(" B") {
        format!("{n} {}", tr("B"))
    } else {
        raw
    }
}

pub fn mb_unit() -> &'static str {
    tr("MB")
}

pub fn unit_priority(mb: u64, priority: i32) -> String {
    if is_en() {
        format!("{mb} (priority {priority})")
    } else {
        tr("{0} MB (priority {1})")
            .replace("{0}", &mb.to_string())
            .replace("{1}", &priority.to_string())
    }
}

pub fn restore_detail_tr(st: &serde_json::Value) -> String {
    if is_en() {
        return crate::sysinfo::restore_detail(st);
    }
    if let Some(err) = st.get("error").and_then(serde_json::Value::as_str) {
        return tr("Restore points do not answer: {0}").replace("{0}", err);
    }
    let prot = st.get("protection").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let n = st.get("points").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let mut text = if !prot && n == 0 {
        tr("Protection is off: no restore points are made.").to_string()
    } else if n == 0 {
        tr("No restore points yet.").to_string()
    } else {
        let used = st
            .get("used_bytes")
            .and_then(serde_json::Value::as_u64)
            .map(format_size)
            .unwrap_or_else(|| tr("space not measured yet").into());
        let mut s = if is_uk() {
            let noun = uk_plural(n as usize, "точка відновлення", "точки відновлення", "точок відновлення");
            format!("{n} {noun}, використано {used}")
        } else if n == 1 {
            tr("1 restore point, using {0}").replace("{0}", &used)
        } else {
            tr("{0} restore points, using {1}")
                .replace("{0}", &n.to_string())
                .replace("{1}", &used)
        };
        if let Some(new) = st.get("newest").and_then(serde_json::Value::as_object) {
            let when = new
                .get("time")
                .and_then(serde_json::Value::as_f64)
                .map(crate::sysinfo::format_timestamp)
                .or_else(|| new.get("created").and_then(serde_json::Value::as_str).map(String::from))
                .unwrap_or_default();
            let desc = new.get("description").and_then(serde_json::Value::as_str).unwrap_or("");
            s.push_str(&tr("; newest: {0} {1}").replace("{0}", &when).replace("{1}", desc));
        }
        format!("{}.", s.trim_end())
    };
    if let Some(id) = st
        .get("pending")
        .and_then(|p| p.get("id"))
        .and_then(serde_json::Value::as_str)
    {
        text.push('\n');
        text.push_str(&tr("A restore to {0} runs at the next start.").replace("{0}", id));
    }
    if !crate::sysinfo::restore_helper_ok(st) {
        text.push('\n');
        text.push_str(tr(crate::sysinfo::RESTORE_NO_HELPER));
    }
    text
}

pub fn source_list_tr(from: &str) -> String {
    if is_en() {
        return from.to_string();
    }
    from.split("; ")
        .map(|part| tr_dyn(part).into_owned())
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn helper_reason_tr(raw: &str) -> String {
    if is_en() {
        return raw.to_string();
    }
    let clean = raw
        .trim_end()
        .strip_suffix(" (it reads the boot menu, which only root may read, and changes it).")
        .unwrap_or(raw);
    let head = tr_dyn(clean);
    let head_t = head.trim_end().trim_end_matches('.');
    tr("{0} (it reads the boot menu, which only root may read, and changes it).")
        .replace("{0}", head_t)
}

pub fn risk_words_tr(kind: crate::rules::RiskKind, name: &str) -> (String, &'static str) {
    if is_en() {
        return kind.words(name);
    }
    match kind {
        crate::rules::RiskKind::Session => (
            tr("{0} is set by the sign-in itself (LightDM, systemd, your account).")
                .replace("{0}", name),
            tr("If it is wrong, the next sign-in may show no windows at all or lose your files' places."),
        ),
        crate::rules::RiskKind::Loader => (
            tr("{0} makes programs load or run extra code first (a library, module, plugin or start-up script).")
                .replace("{0}", name),
            tr("Wrong code there can stop programs, sudo and the sign-in from starting, and it runs with the rights of every account that signs in."),
        ),
        crate::rules::RiskKind::Path => (
            tr("{0} decides where every command is found.").replace("{0}", name),
            tr("Without /usr/bin and /bin the sign-in, sudo and most commands are not found; a folder in front of the system's own (or a relative one) runs its programs instead of the real commands, also for root sign-ins."),
        ),
    }
}

#[cfg(test)]
pub(crate) static TEST_LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    struct Reset(String);
    impl Drop for Reset {
        fn drop(&mut self) {
            let _ = nfua_common_rs::i18n::set_active_locale(&self.0);
        }
    }

    /// `"…"` source literals with their escapes resolved.
    fn unescape(lit: &str) -> String {
        let mut out = String::new();
        let mut it = lit.chars();
        while let Some(c) = it.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(o) => out.push(o),
                None => {}
            }
        }
        out
    }

    /// The text of a string literal that starts at `rest` (up to its closing quote).
    fn literal(rest: &str) -> Option<&str> {
        let mut esc = false;
        for (i, c) in rest.char_indices() {
            match c {
                '\\' if !esc => esc = true,
                '"' if !esc => return Some(&rest[..i]),
                _ => esc = false,
            }
        }
        None
    }

    #[test]
    fn ukrainian_texts_have_no_russian_letters() {
        let src = include_str!("i18n.rs");
        let bad: Vec<&str> = src.lines().filter(|l| l.chars().any(|c| "ыэёъЫЭЁЪ".contains(c))).filter(|l| !l.contains("ыэёъЫЭЁЪ")).collect();
        assert!(bad.is_empty(), "{bad:#?}");
    }

    /// Every literal passed to `tr` or `tr_dyn` in this crate reads in Ukrainian, from the shared
    /// catalog or the table here.
    #[test]
    fn every_tr_literal_has_ukrainian() {
        let _guard = TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = Reset(nfua_common_rs::i18n::active_locale());
        nfua_common_rs::i18n::set_active_locale("uk").unwrap();
        // Names that stay as they are in every language.
        let keep = ["NFUA OS"];
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            for call in ["tr(\"", "tr_dyn(\""] {
                let mut rest = text.as_str();
                while let Some(i) = rest.find(call) {
                    let prev = rest[..i].chars().last();
                    rest = &rest[i + call.len()..];
                    if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let Some(lit) = literal(rest) else { break };
                    let en = unescape(lit);
                    if keep.contains(&en.as_str()) {
                        continue;
                    }
                    let leaked: &'static str = Box::leak(en.clone().into_boxed_str());
                    if tr(leaked) == leaked && tr_dyn(leaked) == leaked {
                        missing.push(format!("{}: {en}", e.file_name().to_string_lossy()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }

    #[test]
    fn ssh_job_messages_read_in_ukrainian() {
        let _guard = TEST_LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = Reset(nfua_common_rs::i18n::active_locale());
        nfua_common_rs::i18n::set_active_locale("uk").unwrap();
        for m in [
            crate::ssh_install::HELPER_SILENT,
            "The package helper gave an unreadable answer.",
            "The installation was cancelled.",
            "The package manager failed.",
            "The system bus connection closed.",
            crate::remote_ssh::ENABLE_INTERRUPTED,
            crate::remote_ssh::DISABLE_INTERRUPTED,
            crate::remote_ssh::UNDO_FAILED,
            crate::remote_ssh::NOT_SERVING,
        ] {
            assert_ne!(tr_dyn(m), m, "{m}");
        }
        assert_eq!(tr_dyn("The package manager stopped with exit code 100."), "Менеджер пакунків завершився з кодом 100.");
        assert_eq!(
            ssh_detail_tr("Could not undo: stop ssh.service: denied\nE: apt said no\nAlready done: enable ssh.service"),
            "Не вдалося скасувати: stop ssh.service: denied\nE: apt said no\nУже виконано: enable ssh.service"
        );
        nfua_common_rs::i18n::set_active_locale("en").unwrap();
        assert_eq!(ssh_detail_tr("Could not undo: x"), "Could not undo: x");
    }
}
