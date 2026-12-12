//! i18n helpers for `nfua-regedit-rs`: delegates first to `nfua_common_rs::i18n`
//! (13,245 catalog phrases across Ukrainian + 11 global languages) and supplies
//! complete Ukrainian (`"uk"`) fallbacks, plurals, and UI-boundary adapters for
//! dynamic guard/store/validation texts without altering backend or CLI schemas.

use std::borrow::Cow;

pub fn reload() {
    let _ = nfua_common_rs::i18n::reload_active_locale();
}

pub fn is_uk() -> bool {
    matches!(nfua_common_rs::i18n::current_locale(), "uk" | "uk_UA" | "uk-UA")
}

pub fn is_en() -> bool {
    matches!(nfua_common_rs::i18n::current_locale(), "en" | "en_US" | "en-US" | "en_GB" | "en-GB")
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
        "Close" => "Закрити",
        "Yes" => "Так",
        "No" => "Ні",
        "Save" => "Зберегти",
        "Open" => "Відкрити",
        "Import" => "Імпортувати",
        "Export key first..." => "Спочатку експортувати розділ...",
        "Export first..." => "Спочатку експортувати...",

        // ---- Window & structural UI ----
        "Registry Editor" => "Редактор реєстру",
        "Computer" => "Комп'ютер",
        "(Default)" => "(За замовчуванням)",
        "(value not set)" => "(значення не задано)",
        "Read-only" => "Лише читання",
        "read-only" => "лише читання",
        "Name" => "Ім'я",
        "Type" => "Тип",
        "Data" => "Дані",
        "NFUA OS Desktop Shell" => "Стільниця NFUA OS",

        // ---- Menubar & menus ----
        "File" => "Файл",
        "Edit" => "Редагування",
        "View" => "Вигляд",
        "Favorites" => "Уподобання",
        "Help" => "Довідка",
        "Import..." => "Імпорт...",
        "Export..." => "Експорт...",
        "Load Hive..." => "Завантажити кущ...",
        "Unload Hive..." => "Вивантажити кущ...",
        "Connect Network Registry..." => "Підключити мережевий реєстр...",
        "Disconnect Network Registry..." => "Відключити мережевий реєстр...",
        "Print..." => "Друк...",
        "Exit" => "Вихід",
        "Modify..." => "Змінити...",
        "Modify Binary Data..." => "Змінити двійкові дані...",
        "New" => "Створити",
        "Key" => "Розділ",
        "Permissions..." => "Дозволи...",
        "Delete" => "Видалити",
        "Rename" => "Перейменувати",
        "Copy Key Name" => "Копіювати ім'я розділу",
        "Find..." => "Знайти...",
        "Find Next" => "Знайти далі",
        "Undo Last Change" => "Скасувати останню зміну",
        "Changes..." => "Зміни...",
        "Status Bar" => "Рядок стану",
        "Split" => "Розділити",
        "Address Bar" => "Рядок адреси",
        "Refresh" => "Оновити",
        "Add to Favorites..." => "Додати до уподобань...",
        "Remove Favorite..." => "Видалити з уподобань...",
        "Help Topics" => "Теми довідки",
        "About Registry Editor" => "Про Редактор реєстру",
        "Collapse" => "Згорнути",
        "Expand" => "Розгорнути",
        "Export" => "Експорт",

        // ---- Value kinds (NEW_KINDS) ----
        "String Value" => "Рядковий параметр",
        "Binary Value" => "Двійковий параметр",
        "DWORD (32-bit) Value" => "Параметр DWORD (32-розрядний)",
        "QWORD (64-bit) Value" => "Параметр QWORD (64-розрядний)",
        "Multi-String Value" => "Багаторядковий параметр",
        "Expandable String Value" => "Розширюваний рядковий параметр",
        "Boolean Value (0 / 1)" => "Логічне значення (0 / 1)",

        // ---- Dialogs ----
        "WARNING: this is a protected setting of this PC" => {
            "УВАГА: це захищене налаштування цього ПК"
        }
        "To go on, type " => "Щоб продовжити, введіть ",
        " below:" => " нижче:",
        "Edit String" => "Редагування рядка",
        "Edit DWORD (32-bit) Value" => "Редагування параметра DWORD (32 біт)",
        "Edit QWORD (64-bit) Value" => "Редагування параметра QWORD (64 біт)",
        "Edit Multi-String" => "Редагування багаторядкового параметра",
        "Value name:" => "Ім'я параметра:",
        "Value data:" => "Значення:",
        "Base" => "Система числення",
        "Hexadecimal" => "Шістнадцяткова",
        "Decimal" => "Десяткова",
        "This is a boolean: 1 = true, 0 = false." => "Це логічне значення: 1 = true, 0 = false.",
        "This value is a boolean: type 1 (true) or 0 (false)." => {
            "Це логічне значення: введіть 1 (true) або 0 (false)."
        }

        // Find dialog
        "Find" => "Пошук",
        "Find what:" => "Що шукати:",
        "Look at" => "Шукати в",
        "Keys" => "Розділах",
        "Values" => "Параметрах",
        "Match whole string only" => "Лише цілий рядок",

        // Favorites / Prompt / Export / Import
        "Add to Favorites" => "Додати до уподобань",
        "Favorite name:" => "Ім'я уподобання:",
        "Remove Favorites" => "Видалення уподобань",
        "Select Favorite(s):" => "Виберіть уподобання:",
        "Export Registry File" => "Експорт файлу реєстру",
        "Export to file:" => "Експортувати у файл:",
        "Import Registry File" => "Імпорт файлу реєстру",
        "Import from file:" => "Імпортувати з файлу:",

        // Changes dialog
        "Changes" => "Зміни",
        "Time" => "Час",
        "Change" => "Зміна",
        "Note" => "Примітка",
        "Old" => "Було",
        "(none)" => "(немає)",
        "rolled back" => "відкочено",
        "partial" => "частково",
        "failed" => "помилка",
        "Undo last change" => "Скасувати останню зміну",
        "Every change made with the Registry Editor, newest first. The old value was saved before each change; Undo puts back the newest change that is not undone yet." => {
            "Усі зміни, зроблені в Редакторі реєстру, спочатку найновіші. Попереднє значення збережено перед кожною зміною; «Скасувати» повертає найновішу нескасовану зміну."
        }
        "Not finished" => "Не завершено",
        "not finished" => "не завершено",
        "undone" => "скасовано",
        "key" => "розділ",
        "Undo puts back the newest change that is not undone yet." => {
            "Скасування повертає найновішу нескасовану зміну."
        }
        "The old value goes to the undo journal first (Edit > Undo Last Change)." => {
            "Старе значення спершу зберігається в журналі скасування (Редагування > Скасувати останню зміну)."
        }
        "(delete)" => "(видалити)",
        "PROTECTED (red warning)" => "ЗАХИЩЕНО (червоне попередження)",

        // Dialog titles & fixed bodies in lib.rs
        "Edit Value" => "Змінити параметр",
        "New Key" => "Створити розділ",
        "New Value" => "Створити параметр",
        "Rename Value" => "Перейменувати параметр",
        "Error Renaming Value" => "Помилка перейменування параметра",
        "Rename Key" => "Перейменувати розділ",
        "Error Renaming Key" => "Помилка перейменування розділу",
        "Confirm Value Delete" => "Підтвердження видалення параметра",
        "Error Deleting Values" => "Помилка видалення параметрів",
        "Confirm Key Delete" => "Підтвердження видалення розділу",
        "Error Deleting Key" => "Помилка видалення розділу",
        "Settings stores have no default value of a key: (Default) cannot be set here." => {
            "Сховища налаштувань не мають стандартного значення розділу: параметр (За замовчуванням) тут не задається."
        }
        "The shell apps define their own options: new values cannot be added, only changed (each through the app's --set)." => {
            "Програми оболонки самі визначають свої параметри: нові параметри додавати не можна, їх можна лише змінювати (через --set програми)."
        }
        "This key is part of the registry's own layout and cannot be renamed." => {
            "Цей розділ є частиною самої структури реєстру і не може бути перейменований."
        }
        "This key is part of the registry's own layout and cannot be deleted." => {
            "Цей розділ є частиною самої структури реєстру і не може бути видалений."
        }
        "Are you sure you want to permanently delete this key and all of its subkeys?" => {
            "Ви впевнені, що хочете остаточно видалити цей розділ та всі його підрозділи?"
        }
        "Export saves the key to a file first; File > Import puts it back." => {
            "Експорт спершу зберігає розділ у файл; «Файл > Імпорт» повертає його назад."
        }
        "Finished searching through the registry." => "Пошук у реєстрі завершено.",
        "There is no change to undo." => "Немає змін для скасування.",
        "The file changes careful keys: are you sure?" => {
            "Файл змінює важливі розділи: ви впевнені?"
        }

        // Store & session notes
        "NFUA OS settings file" => "Файл налаштувань NFUA OS",
        "NFUA OS system defaults" => "Системні типові налаштування NFUA OS",
        "dconf user database" => "База даних користувача dconf",
        "dconf system databases" => "Системні бази даних dconf",
        "the app's own options, changed through its --set" => {
            "власні параметри програми, змінюються через її --set"
        }
        "Started read-only (NFUA_REGEDIT_READONLY)." => {
            "Запущено в режимі лише читання (NFUA_REGEDIT_READONLY)."
        }
        "Started from an automated session on the real desktop: read-only. An automation session never edits real settings; changes are the user's own." => {
            "Запущено з автоматизованої сесії на реальній стільниці: лише читання. Сесія автоматизації не змінює реальні налаштування; зміни робить лише користувач."
        }
        "HKEY_LOCAL_MACHINE holds the system-wide defaults: read-only (they would need root, which the Registry Editor never uses)." => {
            "HKEY_LOCAL_MACHINE містить загальносистемні типові значення: лише читання (для запису потрібні права root, яких Редактор реєстру ніколи не використовує)."
        }
        "This key is part of the registry's own layout; open one of the keys below it." => {
            "Цей розділ є частиною структури реєстру; відкрийте один із підрозділів нижче."
        }
        "This part of the registry is read-only." => "Ця частина реєстру відкрита лише для читання.",
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf shows the system databases in /etc/dconf/db: read-only (root)." => {
            "HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf показує системні бази даних у /etc/dconf/db: лише читання (root)."
        }

        // About dialog
        "Browse and edit desktop settings stores in a unified key and value tree." => {
            "Перегляд і редагування сховищ налаштувань стільниці у єдиному дереві розділів і параметрів."
        }
        "Edit NFUA OS settings files, dconf user keys, and live app options under HKEY_CURRENT_USER." => {
            "Редагуйте файли налаштувань NFUA OS, ключі користувача dconf і поточні параметри програм у HKEY_CURRENT_USER."
        }
        "View package defaults under HKEY_LOCAL_MACHINE (read-only)." => {
            "Переглядайте типові налаштування пакунків у HKEY_LOCAL_MACHINE (лише читання)."
        }
        "Import and export .reg files, save Favorites, and search keys, values, or data." => {
            "Імпортуйте та експортуйте .reg-файли, зберігайте уподобання та шукайте розділи, параметри або дані."
        }
        "Saves changes to an undo journal first (Edit > Changes) and warns before modifying protected keys." => {
            "Спочатку зберігає зміни в журналі скасування (Редагування > Зміни) та попереджає перед зміною захищених розділів."
        }
        "Find keys, values, or data" => "Знайти розділи, параметри або дані",
        "Find next match" => "Знайти наступний збіг",
        "Rename selected key or value" => "Перейменувати вибраний розділ або параметр",
        "Delete selected key or value" => "Видалити вибраний розділ або параметр",
        "Refresh tree and values" => "Оновити дерево та параметри",

        // Multi-language dynamic templates, change actions, tooltips, and error fallbacks
        "+{0} more" => "+ще {0}",
        "To go on, type {0} below:" => "Щоб продовжити, введіть {0} нижче:",
        "Changing {0} can break this PC's setup. Are you sure you want to change it?" => {
            "Зміна «{0}» може порушити налаштування цього ПК. Ви впевнені, що хочете продовжити?"
        }
        "{0} is protected: the Registry Editor does not change it." => {
            "«{0}» захищено: Редактор реєстру не змінює цей параметр."
        }
        "{0}: are you sure you want to change it?" => {
            "«{0}»: ви впевнені, що хочете змінити це?"
        }
        "The change was not made: {0}" => "Зміну не внесено: {0}",
        "The value {0} no longer exists (View > Refresh)." => {
            "Параметр {0} більше не існує (Вигляд > Оновити)."
        }
        "{0} cannot be edited here: {1}" => "{0} не можна редагувати тут: {1}",
        "Saved through {0}'s own --set, which checks the value." => {
            "Зберігається через власний параметр --set програми {0}, яка перевіряє значення."
        }
        "Adding a value in {0} can break this PC's setup. Are you sure?" => {
            "Додавання параметра в «{0}» може порушити налаштування цього ПК. Ви впевнені?"
        }
        "Cannot undo an earlier change because change #{0} ({1}) did not finish cleanly." => {
            "Не вдається скасувати ранішу зміну, оскільки зміна #{0} ({1}) не завершилася чисто."
        }
        "Undo \"{0}\" of {1} ({2})?" => "Скасувати «{0}» для {1} ({2})?",
        "{0} It changes a protected setting." => "{0} Це змінює захищене налаштування.",
        "Cannot export to {0}: {1}" => "Не вдається експортувати до {0}: {1}",
        "Cannot import {0}: {1}" => "Не вдається імпортувати {0}: {1}",
        "Cannot import {0}: the file has errors." => {
            "Не вдається імпортувати {0}: файл містить помилки."
        }
        "{0} holds nothing that differs from the registry: nothing to import." => {
            "{0} не містить змін щодо реєстру: нічого імпортувати."
        }
        "Cannot import {0}: every key it changes is read-only here. Nothing was written." => {
            "Не вдається імпортувати {0}: усі змінювані ним розділи доступні лише для читання. Нічого не записано."
        }
        "Cannot import {0}: nothing was written to the registry." => {
            "Не вдається імпортувати {0}: до реєстру нічого не записано."
        }
        "Keys and values contained in {0} have been successfully added to the registry." => {
            "Розділи та параметри з {0} успішно додано до реєстру."
        }
        "Use instead: {0}" => "Використовуйте замість цього: {0}",
        "careful: {0}" => "обережно: {0}",
        "Modify" => "Зміна",
        "New value" => "Новий параметр",
        "Rename value" => "Перейменування параметра",
        "Rename key" => "Перейменування розділу",
        "Delete value" => "Видалення параметра",
        "Delete key" => "Видалення розділу",
        "Import {0}" => "Імпорт {0}",
        "protected setting" => "захищене налаштування",
        "protected settings" => "захищених налаштувань",
        "{0} changes {1} value. Nothing has been written yet; the old values go to the undo journal first." => {
            "{0} змінює {1} параметр. Нічого ще не записано; старі значення спочатку потраплять у журнал скасування."
        }
        "{0} changes {1} values. Nothing has been written yet; the old values go to the undo journal first." => {
            "{0} змінює {1} параметрів. Нічого ще не записано; старі значення спочатку потраплять у журнал скасування."
        }
        "{0} value goes back to what it was before." => {
            "{0} параметр повернеться до попереднього стану."
        }
        "{0} values go back to what they were before." => {
            "{0} параметрів повернуться до попереднього стану."
        }
        "{0} of them changed again since (by another program or later edit): undo puts the old value back anyway." => {
            "{0} з них знову змінилися після того (іншою програмою або пізнішим редагуванням): скасування все одно поверне попереднє значення."
        }
        "Deleting certain registry values could cause system instability. Are you sure you want to permanently delete this value?" => {
            "Видалення деяких параметрів реєстру може спричинити нестабільність системи. Ви впевнені, що хочете остаточно видалити цей параметр?"
        }
        "Deleting certain registry values could cause system instability. Are you sure you want to permanently delete these values?" => {
            "Видалення деяких параметрів реєстру може спричинити нестабільність системи. Ви впевнені, що хочете остаточно видалити ці параметри?"
        }
        "{0} changes {1} protected setting of this PC. Are you sure you want to import it?" => {
            "{0} змінює {1} захищене налаштування цього ПК. Ви впевнені, що хочете імпортувати файл?"
        }
        "{0} changes {1} protected settings of this PC. Are you sure you want to import it?" => {
            "{0} змінює {1} захищених налаштувань цього ПК. Ви впевнені, що хочете імпортувати файл?"
        }

        // Value tooltips & array element names
        "strings" => "рядків",
        "32-bit integers" => "32-розрядних цілих",
        "unsigned 32-bit integers" => "беззнакових 32-розрядних цілих",
        "booleans" => "логічних значень",
        "doubles" => "дійсних чисел",
        "64-bit integers" => "64-розрядних цілих",
        "unsigned 64-bit integers" => "беззнакових 64-розрядних цілих",
        "16-bit integers" => "16-розрядних цілих",
        "unsigned 16-bit integers" => "беззнакових 16-розрядних цілих",
        "bytes" => "байтів",
        "A boolean (true / false), shown as a DWORD: 1 = true, 0 = false." => {
            "Логічне значення (true / false), показано як DWORD: 1 = true, 0 = false."
        }
        "A floating point number (double), shown as a string." => {
            "Дійсне число з плаваючою комою (double), показано як рядок."
        }
        "A signed 32-bit integer." => "Ціле 32-розрядне число зі знаком.",
        "An unsigned 32-bit integer." => "Беззнакове 32-розрядне ціле число.",
        "A signed 16-bit integer." => "Ціле 16-розрядне число зі знаком.",
        "An unsigned 16-bit integer." => "Беззнакове 16-розрядне ціле число.",
        "A byte (0 to 255)." => "Байт (від 0 до 255).",
        "A signed 64-bit integer." => "Ціле 64-розрядне число зі знаком.",
        "An unsigned 64-bit integer." => "Беззнакове 64-розрядне ціле число.",
        "An app setting that is a JSON object or a mixed list: read-only here." => {
            "Параметр програми, що є JSON-об'єктом або змішаним списком: тут лише для читання."
        }
        "An array of mixed types ({0}): shown as REG_MULTI_SZ, read-only here." => {
            "Масив змішаних типів ({0}): показано як REG_MULTI_SZ, тут лише для читання."
        }
        "An array of {0}, one item per line." => "Масив ({0}), по одному елементу на рядок.",
        "A GVariant of type {0}, edited as GVariant text." => {
            "GVariant типу {0}, редагується як текст GVariant."
        }

        // Dynamic store & validation templates
        "Value data is empty." => "Дані параметра порожні.",
        "A boolean takes 1 (true) or 0 (false)." => {
            "Логічний параметр приймає 1 (true) або 0 (false)."
        }
        "Not a finite number." => "Число не є скінченним.",
        "Not an integer type: {0}" => "Не цілочисловий тип: {0}",
        "{0} is not a hexadecimal number." => "{0} не є шістнадцятковим числом.",
        "{0} is not a decimal number." => "{0} не є десятковим числом.",
        "{0} is not a {1} number." => "{0} не є {1} числом.",
        "The number must be between {0} and {1} for this type." => {
            "Число для цього типу має бути від {0} до {1}."
        }
        "{0} is not a number (use a point for decimals)." => {
            "{0} не є числом (використовуйте крапку для десяткових дробів)."
        }
        "Items of type {0} cannot be typed here." => {
            "Елементи типу {0} тут не можна вводити вручну."
        }
        "Not a GVariant of type {0}" => "Не є GVariant типу {0}",
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\NFUA shows the system-wide NFUA OS defaults from {0}: they belong to the installed packages and would need root, which the Registry Editor never uses." => {
            "HKEY_LOCAL_MACHINE\\SOFTWARE\\NFUA показує загальносистемні типові налаштування NFUA OS із {0}: вони належать встановленим пакункам і потребували б прав root, яких Редактор реєстру ніколи не використовує."
        }
        "The dconf database {0} cannot be read: {1}" => {
            "Не вдається прочитати базу dconf {0}: {1}"
        }
        "A name cannot be empty or contain \"/\" or \"\\\"." => {
            "Ім'я не може бути порожнім або містити «/» чи «\\»."
        }
        "A dconf value name cannot be empty or contain \"/\"." => {
            "Ім'я параметра dconf не може бути порожнім або містити «/»."
        }
        "dconf cannot store a JSON value." => "dconf не може зберігати JSON-значення.",
        "dconf encoding failed: {0}" => "Помилка кодування dconf: {0}",
        "dconf did not take the change: {0}" => "dconf не прийняв зміну: {0}",
        "The session bus cannot be reached: {0}" => {
            "Не вдається підключитися до шини сесії: {0}"
        }
        "No NFUA OS settings folder is set." => "Теку налаштувань NFUA OS не задано.",
        "This key is a settings folder: values live inside a settings file's key (for example NFUA\\wm\\config)." => {
            "Цей розділ є текою налаштувань: параметри містяться всередині розділу файлу налаштувань (наприклад, NFUA\\wm\\config)."
        }
        "A value name cannot be empty." => "Ім'я параметра не може бути порожнім.",
        "{0} looks like a secret: such values are hidden here on purpose and are changed only in their own app." => {
            "{0} виглядає як секрет: такі значення приховані тут навмисно і змінюються лише у власній програмі."
        }
        "Values live inside a settings file's key." => {
            "Параметри містяться всередині розділу файлу налаштувань."
        }
        "Settings files left out: {0}" => "Пропущені файли налаштувань: {0}",
        "{0} is a symbolic link: not written." => "{0} є символічним посиланням: не записано.",
        "{0} is not a regular file." => "{0} не є звичайним файлом.",
        "{0} is too large to edit here." => "{0} завеликий для редагування тут.",
        "Not changed, the settings file is damaged: {0}" => {
            "Не змінено, файл налаштувань пошкоджено: {0}"
        }
        "\"{0}\" is a value in the settings file, not a key." => {
            "«{0}» є параметром у файлі налаштувань, а не розділом."
        }
        "\"{0}\" is a key in the settings file: a value cannot replace it." => {
            "«{0}» є розділом у файлі налаштувань: параметр не може замінити його."
        }
        "Unknown registry store." => "Невідоме сховище реєстру.",
        "The shell apps' keys are their own: new keys cannot be made here." => {
            "Розділи програм оболонки є їхніми власними: створювати тут нові розділи не можна."
        }
        "The Registry Editor cannot create the key: the key name already exists." => {
            "Редактор реєстру не може створити розділ: розділ із таким іменем уже існує."
        }
        "The shell apps' keys are their own: they cannot be deleted here." => {
            "Розділи програм оболонки є їхніми власними: видаляти їх тут не можна."
        }
        "The shell apps' keys are their own: they cannot be renamed here." => {
            "Розділи програм оболонки є їхніми власними: перейменовувати їх тут не можна."
        }
        "This key is a whole settings file of an app: it cannot be deleted here (change or delete its values instead)." => {
            "Цей розділ є цілим файлом налаштувань програми: його не можна видалити тут (натомість змінюйте або видаляйте його параметри)."
        }
        "This key is a whole settings file of an app: it cannot be renamed here (change or delete its values instead)." => {
            "Цей розділ є цілим файлом налаштувань програми: його не можна перейменувати тут (натомість змінюйте або видаляйте його параметри)."
        }
        "The Registry Editor cannot rename {0}. Specify a value name that is not empty." => {
            "Редактор реєстру не може перейменувати {0}. Укажіть непорожнє ім'я параметра."
        }
        "The Registry Editor cannot rename {0}. The specified value name already exists. Type another name and try again." => {
            "Редактор реєстру не може перейменувати {0}. Указане ім'я параметра вже існує. Введіть інше ім'я та повторіть спробу."
        }
        "The Registry Editor cannot rename {0}. The specified key name already exists. Type another name and try again." => {
            "Редактор реєстру не може перейменувати {0}. Указане ім'я розділу вже існує. Введіть інше ім'я та повторіть спробу."
        }
        "Exported to {0}" => "Експортовано до {0}",
        "Cannot find {0}" => "Не вдається знайти {0}",

        _ => key,
    }
}

pub fn tr_col_new() -> &'static str {
    if is_uk() {
        "Стало"
    } else {
        tr("New")
    }
}

pub fn plural_more(n: usize) -> String {
    tr("+{0} more").replace("{0}", &n.to_string())
}

pub fn format_confirm_prompt(_word: &str) -> (&'static str, &'static str) {
    tr("To go on, type {0} below:")
        .split_once("{0}")
        .unwrap_or((tr("To go on, type "), tr(" below:")))
}

pub fn format_change_break_pc(what: &str) -> String {
    tr("Changing {0} can break this PC's setup. Are you sure you want to change it?")
        .replace("{0}", what)
}

pub fn format_protected_refuse(what: &str) -> String {
    tr("{0} is protected: the Registry Editor does not change it.").replace("{0}", what)
}

pub fn format_warn_sure(what: &str) -> String {
    tr("{0}: are you sure you want to change it?").replace("{0}", what)
}

pub fn format_change_not_made(err: &str) -> String {
    let e = tr_dyn_or(err);
    tr("The change was not made: {0}").replace("{0}", &e)
}

pub fn format_value_missing(name: &str) -> String {
    tr("The value {0} no longer exists (View > Refresh).").replace("{0}", name)
}

pub fn format_cannot_edit_here(name: &str, tooltip: &str) -> String {
    let tip = tr_dyn_or(tooltip);
    tr("{0} cannot be edited here: {1}")
        .replace("{0}", name)
        .replace("{1}", &tip)
}

pub fn format_saved_via_app_set(app: &str) -> String {
    tr("Saved through {0}'s own --set, which checks the value.").replace("{0}", app)
}

pub fn format_adding_value_break(key_name: &str) -> String {
    tr("Adding a value in {0} can break this PC's setup. Are you sure?").replace("{0}", key_name)
}

pub fn format_incomplete_undo(id: u64, what: &str) -> String {
    let w = change_what_tr(what);
    tr("Cannot undo an earlier change because change #{0} ({1}) did not finish cleanly.")
        .replace("{0}", &id.to_string())
        .replace("{1}", &w)
}

pub fn format_undo_question(what: &str, target: &str, time: &str) -> String {
    let w = change_what_tr(what);
    tr("Undo \"{0}\" of {1} ({2})?")
        .replace("{0}", &w)
        .replace("{1}", target)
        .replace("{2}", time)
}

pub fn format_undo_protected_suffix(text: &str) -> String {
    tr("{0} It changes a protected setting.").replace("{0}", text)
}

pub fn format_cannot_export(dest: &str, err: &str) -> String {
    let e = tr_dyn_or(err);
    tr("Cannot export to {0}: {1}")
        .replace("{0}", dest)
        .replace("{1}", &e)
}

pub fn format_cannot_import_err(src: &str, err: &str) -> String {
    let e = tr_dyn_or(err);
    tr("Cannot import {0}: {1}")
        .replace("{0}", src)
        .replace("{1}", &e)
}

pub fn format_import_has_errors(src: &str) -> String {
    tr("Cannot import {0}: the file has errors.").replace("{0}", src)
}

pub fn format_import_nothing_new(src: &str) -> String {
    tr("{0} holds nothing that differs from the registry: nothing to import.").replace("{0}", src)
}

pub fn format_import_all_readonly(src: &str) -> String {
    tr("Cannot import {0}: every key it changes is read-only here. Nothing was written.")
        .replace("{0}", src)
}

pub fn format_import_nothing_written(src: &str) -> String {
    tr("Cannot import {0}: nothing was written to the registry.").replace("{0}", src)
}

pub fn format_import_success(src: &str) -> String {
    tr("Keys and values contained in {0} have been successfully added to the registry.")
        .replace("{0}", src)
}

fn tr_static_probe(s: &str) -> &'static str {
    match s {
        "OK" => tr("OK"),
        "Cancel" => tr("Cancel"),
        "Close" => tr("Close"),
        "Yes" => tr("Yes"),
        "No" => tr("No"),
        "Save" => tr("Save"),
        "Open" => tr("Open"),
        "Import" => tr("Import"),
        "Read-only" => tr("Read-only"),
        "read-only" => tr("read-only"),
        "Computer" => tr("Computer"),
        "(Default)" => tr("(Default)"),
        "(value not set)" => tr("(value not set)"),
        "NFUA OS settings file" => tr("NFUA OS settings file"),
        "NFUA OS system defaults" => tr("NFUA OS system defaults"),
        "dconf user database" => tr("dconf user database"),
        "dconf system databases" => tr("dconf system databases"),
        "the app's own options, changed through its --set" => {
            tr("the app's own options, changed through its --set")
        }
        "Started read-only (NFUA_REGEDIT_READONLY)." => {
            tr("Started read-only (NFUA_REGEDIT_READONLY).")
        }
        "Started from an automated session on the real desktop: read-only. An automation session never edits real settings; changes are the user's own." => {
            tr("Started from an automated session on the real desktop: read-only. An automation session never edits real settings; changes are the user's own.")
        }
        "HKEY_LOCAL_MACHINE holds the system-wide defaults: read-only (they would need root, which the Registry Editor never uses)." => {
            tr("HKEY_LOCAL_MACHINE holds the system-wide defaults: read-only (they would need root, which the Registry Editor never uses).")
        }
        "This key is part of the registry's own layout; open one of the keys below it." => {
            tr("This key is part of the registry's own layout; open one of the keys below it.")
        }
        "This part of the registry is read-only." => tr("This part of the registry is read-only."),
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf shows the system databases in /etc/dconf/db: read-only (root)." => {
            tr("HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf shows the system databases in /etc/dconf/db: read-only (root).")
        }
        _ => "",
    }
}

pub fn tr_dyn_or(s: &str) -> Cow<'_, str> {
    let cat = nfua_common_rs::i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    let probed = tr_static_probe(s);
    if !probed.is_empty() {
        return Cow::Borrowed(probed);
    }
    if is_en() {
        return Cow::Borrowed(s);
    }
    if let Some(t) = translate_dynamic(s) {
        return Cow::Owned(t);
    }
    Cow::Borrowed(s)
}

pub fn guard_reason_uk(s: &str) -> &'static str {
    match s {
        "The window manager's compositor is off by default in this shell: turned on here it starts at once and at every log-in (frame pacing and input lag in games and video players change)." => {
            "Композитор віконного менеджера у цій оболонці типово вимкнений: після ввімкнення тут він запускатиметься одразу й при кожному вході (зміниться синхронізація кадрів і затримка введення в іграх і відеоплеєрах)."
        }
        "The window manager reads this file at every start: a value it cannot use leaves windows without frames, focus or snapping until it is fixed." => {
            "Віконний менеджер зчитує цей файл при кожному запуску: некоректне значення залишить вікна без рамок, фокусу або прилипання до виправлення."
        }
        "The session starts this window manager at every log-in: a wrong name means no window frames after the next log-in." => {
            "Сесія запускає цей віконний менеджер при кожному вході: неправильна назва означає відсутність рамок вікон після наступного входу."
        }
        "The session starts these services at every log-in (taskbar, desktop, notifications): a wrong list leaves the desktop half started after the next log-in." => {
            "Сесія запускає ці служби при кожному вході (панель завдань, стільниця, сповіщення): неправильний список залишить стільницю запущеною лише частково."
        }
        "Monitor modes, refresh rates and placement: a mode the screen cannot show leaves it black." => {
            "Режими монітора, частота оновлення та розташування: режим, який екран не підтримує, залишить його чорним."
        }
        "The screen scale is set in more than one place that must agree; the shell's apps and the window frames are drawn for it." => {
            "Масштаб екрана задається у кількох місцях, які мають збігатися; під нього малюються програми оболонки та рамки вікон."
        }
        "The font DPI belongs to the screen scale: changing it alone makes text a different size from everything else." => {
            "DPI шрифтів пов'язаний із масштабом екрана: зміна лише його зробить розмір тексту неузгодженим з усім іншим."
        }
        "GTK 4 / libadwaita apps take the screen scale from here; it must agree with the session's scale." => {
            "Програми GTK 4 / libadwaita беруть масштаб екрана звідси; він має збігатися з масштабом сесії."
        }
        "Text scale of GTK 4 apps, part of the screen scale." => {
            "Масштаб тексту програм GTK 4, частина загального масштабу екрана."
        }
        "Power Options decide what the power button does, sleep and screen blanking: a wrong value can power the computer off at a touch or never blank the screen." => {
            "Параметри живлення визначають дію кнопки живлення, сон і гасіння екрана: неправильне значення може вимкнути ПК одним дотиком або ніколи не гасити екран."
        }
        "Keyboard shortcuts are kept by the shell's keyboard shortcut tool (nfua-keybinder), which writes these files; a change made only here can be lost or undone when it writes them again." => {
            "Комбінації клавіш зберігаються інструментом оболонки (nfua-keybinder), який перезаписує ці файли; зміна лише тут може загубитися при наступному записі."
        }
        "The session's global hotkeys: a wrong entry can take a key away from every app." => {
            "Глобальні гарячі клавіші сесії: неправильний запис може перехопити клавішу в усіх програм."
        }
        "Key repeat delay and rate: extreme values make the keyboard unusable until they are changed back." => {
            "Затримка та швидкість повтору клавіш: крайні значення роблять клавіатуру непридатною для використання, доки їх не повернуть назад."
        }
        "The XKB options decide how the keyboard layout is switched and what extra keys do." => {
            "Параметри XKB визначають спосіб перемикання розкладки клавіатури та дію додаткових клавіш."
        }
        "The lock screen guards the session: a wrong value can keep it from locking, or lock at once." => {
            "Екран блокування захищає сесію: неправильне значення може завадити блокуванню або блокувати одразу."
        }
        "Window manager data (remembered window spots and the like)." => {
            "Дані віконного менеджера (запам'ятовані позиції вікон тощо)."
        }
        "Session settings decide the look the session starts with (themes, cursor, fonts) and what starts at log-in." => {
            "Налаштування сесії визначають початковий вигляд (теми, курсор, шрифти) і те, що запускається при вході."
        }
        "The window frames are the shell's own theme (nfua-frames)." => {
            "Рамки вікон — власна тема оболонки (nfua-frames)."
        }
        "The shell-wide theme (dark / light, accent colour) all apps follow." => {
            "Загальнооболонкова тема (темна / світла, колір акценту), якої дотримуються всі програми."
        }
        "The UI fonts are chosen by the shell's font roles and the font smoothing switch." => {
            "Шрифти інтерфейсу визначаються ролями шрифтів оболонки та перемикачем згладжування."
        }
        "The UI fonts are chosen by the shell's font roles." => {
            "Шрифти інтерфейсу визначаються ролями шрифтів оболонки."
        }
        "The taskbar's layout and buttons." => "Макет і кнопки панелі завдань.",
        "Settings app data (display modes, storage, window spots)." => {
            "Дані програми «Параметри» (режими екрана, сховище, позиції вікон)."
        }
        "The UI font is chosen by the shell's font roles." => {
            "Шрифт інтерфейсу визначається ролями шрифтів оболонки."
        }
        "The UI fonts are chosen on purpose." => "Шрифти інтерфейсу підібрано навмисно.",
        _ => "",
    }
}

fn guard_tool_uk(s: &str) -> &'static str {
    match s {
        "Settings > System > Display (the compositor switch)." => {
            "Параметри > Система > Дисплей (перемикач композитора)."
        }
        "Settings > Personalization and Settings > System > Multitasking." => {
            "Параметри > Персоналізація та Параметри > Система > Багатозадачність."
        }
        "Settings > System (session)." => "Параметри > Система (сесія).",
        "Startup apps (nfua-startup) for programs started at log-in." => {
            "Програми автозавантаження (nfua-startup) для програм, що запускаються під час входу."
        }
        "Settings > System > Display (nfua-settings display), which keeps the old mode if you do not confirm." => {
            "Параметри > Система > Дисплей (nfua-settings display), який повертає попередній режим без підтвердження."
        }
        "Settings > System > Display." => "Параметри > Система > Дисплей.",
        "Power Options (nfua-power)." => "Параметри живлення (nfua-power).",
        "Settings > Keyboard shortcuts (nfua-keybinder)." => {
            "Параметри > Комбінації клавіш (nfua-keybinder)."
        }
        "Settings > Devices > Keyboard." => "Параметри > Пристрої > Клавіатура.",
        "Settings > Time & Language > Keyboard." => "Параметри > Час і мова > Клавіатура.",
        "Settings > Accounts > Sign-in options." => "Параметри > Облікові записи > Варіанти входу.",
        "Settings > Personalization." => "Параметри > Персоналізація.",
        "Settings > Personalization > Window frames." => "Параметри > Персоналізація > Рамки вікон.",
        "Settings > Personalization > Colours." => "Параметри > Персоналізація > Кольори.",
        "Settings > Fonts." => "Параметри > Шрифти.",
        "Settings > Personalization > Taskbar." => "Параметри > Персоналізація > Панель завдань.",
        "Settings." => "Параметри.",
        _ => "",
    }
}

pub fn guard_reason_tr<'a>(s: &'a str) -> Cow<'a, str> {
    let cat = nfua_common_rs::i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    if is_uk() {
        let uk = guard_reason_uk(s);
        if !uk.is_empty() {
            return Cow::Borrowed(uk);
        }
    }
    Cow::Borrowed(s)
}

fn guard_tool_tr<'a>(s: &'a str) -> Cow<'a, str> {
    let cat = nfua_common_rs::i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    if is_uk() {
        let uk = guard_tool_uk(s);
        if !uk.is_empty() {
            return Cow::Borrowed(uk);
        }
    }
    Cow::Borrowed(s)
}

pub fn rule_text_tr(rule: &crate::guards::Rule) -> String {
    if is_en() {
        return rule.text();
    }
    let reason = guard_reason_tr(rule.reason);
    if rule.tool.is_empty() {
        reason.into_owned()
    } else {
        let tool = guard_tool_tr(rule.tool);
        let use_instead = tr("Use instead: {0}").replace("{0}", &tool);
        format!("{reason}\n\n{use_instead}")
    }
}

pub fn guard_reason_short_uk(reason: &str, max_chars: usize) -> String {
    guard_reason_tr(reason).chars().take(max_chars).collect()
}

pub fn format_import_preview_note_careful(reason: &str) -> String {
    let short = guard_reason_short_uk(reason, 60);
    tr("careful: {0}").replace("{0}", &short)
}

pub fn change_what_tr(what: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(what);
    }
    match what {
        "Modify" => Cow::Borrowed(tr("Modify")),
        "New value" | "New Value" => Cow::Borrowed(tr("New value")),
        "Rename value" => Cow::Borrowed(tr("Rename value")),
        "Rename key" => Cow::Borrowed(tr("Rename key")),
        "Delete value" => Cow::Borrowed(tr("Delete value")),
        "Delete key" => Cow::Borrowed(tr("Delete key")),
        _ => {
            if let Some(rest) = what.strip_prefix("Import ") {
                Cow::Owned(tr("Import {0}").replace("{0}", rest))
            } else {
                tr_dyn_or(what)
            }
        }
    }
}

pub fn address_display_text(raw: &str) -> Cow<'_, str> {
    let comp = tr("Computer");
    if comp == "Computer" {
        return Cow::Borrowed(raw);
    }
    if raw == "Computer" {
        return Cow::Borrowed(comp);
    }
    if let Some(rest) = raw.strip_prefix("Computer\\") {
        return Cow::Owned(format!("{comp}\\{rest}"));
    }
    Cow::Borrowed(raw)
}

pub fn status_display(raw: &str) -> Cow<'_, str> {
    if is_en() {
        return Cow::Borrowed(raw);
    }
    if let Some((base, rhs)) = raw.split_once("   \u{2014}  ") {
        let base_tr = address_display_text(base);
        let parts: Vec<String> = rhs
            .split("; ")
            .map(|p| tr_dyn_or(p).into_owned())
            .collect();
        Cow::Owned(format!("{base_tr}   \u{2014}  {}", parts.join("; ")))
    } else {
        address_display_text(raw)
    }
}

pub fn plural_protected_settings(n: usize) -> &'static str {
    if is_uk() {
        uk_plural(
            n,
            "захищене налаштування",
            "захищених налаштування",
            "захищених налаштувань",
        )
    } else if n == 1 {
        tr("protected setting")
    } else {
        tr("protected settings")
    }
}

pub fn format_import_intro(filename: &str, count: usize) -> String {
    if is_uk() {
        let word = uk_plural(count, "параметр", "параметри", "параметрів");
        format!(
            "{filename} змінює {count} {word}. Нічого ще не записано; старі значення спочатку потраплять у журнал скасування."
        )
    } else {
        let tmpl = if count == 1 {
            tr("{0} changes {1} value. Nothing has been written yet; the old values go to the undo journal first.")
        } else {
            tr("{0} changes {1} values. Nothing has been written yet; the old values go to the undo journal first.")
        };
        tmpl.replace("{0}", filename)
            .replace("{1}", &count.to_string())
    }
}

pub fn format_undo_detail(n: usize, changed_count: usize) -> String {
    if is_uk() {
        let word = uk_plural(n, "параметр", "параметри", "параметрів");
        let verb = uk_plural(n, "повернеться", "повернуться", "повернуться");
        let mut s = format!("{n} {word} {verb} до попереднього стану.");
        if changed_count > 0 {
            let cw = uk_plural(changed_count, "параметр з них знову змінився", "параметри з них знову змінилися", "параметрів з них знову змінилися");
            s.push_str(&format!(
                "\n\n{changed_count} {cw} після того (іншою програмою або пізнішим редагуванням): скасування все одно поверне попереднє значення."
            ));
        }
        s
    } else {
        let mut s = if n == 1 {
            tr("{0} value goes back to what it was before.")
        } else {
            tr("{0} values go back to what they were before.")
        }
        .replace("{0}", &n.to_string());
        if changed_count > 0 {
            s.push_str("\n\n");
            s.push_str(
                &tr("{0} of them changed again since (by another program or later edit): undo puts the old value back anyway.")
                    .replace("{0}", &changed_count.to_string()),
            );
        }
        s
    }
}

pub fn format_delete_values_confirm(count: usize) -> String {
    if count == 1 {
        tr("Deleting certain registry values could cause system instability. Are you sure you want to permanently delete this value?").to_string()
    } else {
        tr("Deleting certain registry values could cause system instability. Are you sure you want to permanently delete these values?").to_string()
    }
}

pub fn format_import_protected_prompt(base: &str, count: usize) -> String {
    if is_uk() {
        let what = plural_protected_settings(count);
        format!("{base} змінює {count} {what} цього ПК. Ви впевнені, що хочете імпортувати файл?")
    } else {
        let tmpl = if count == 1 {
            tr("{0} changes {1} protected setting of this PC. Are you sure you want to import it?")
        } else {
            tr("{0} changes {1} protected settings of this PC. Are you sure you want to import it?")
        };
        tmpl.replace("{0}", base)
            .replace("{1}", &count.to_string())
    }
}

fn array_elem_name_tr(en: &str) -> &str {
    match en {
        "strings" => tr("strings"),
        "32-bit integers" => tr("32-bit integers"),
        "unsigned 32-bit integers" => tr("unsigned 32-bit integers"),
        "booleans" => tr("booleans"),
        "doubles" => tr("doubles"),
        "64-bit integers" => tr("64-bit integers"),
        "unsigned 64-bit integers" => tr("unsigned 64-bit integers"),
        "16-bit integers" => tr("16-bit integers"),
        "unsigned 16-bit integers" => tr("unsigned 16-bit integers"),
        "bytes" => tr("bytes"),
        other => other,
    }
}

fn translate_dynamic(s: &str) -> Option<String> {
    // 1. Value tooltips
    match s {
        "A boolean (true / false), shown as a DWORD: 1 = true, 0 = false." => {
            return Some(tr("A boolean (true / false), shown as a DWORD: 1 = true, 0 = false.").into());
        }
        "A floating point number (double), shown as a string." => {
            return Some(tr("A floating point number (double), shown as a string.").into());
        }
        "A signed 32-bit integer." => return Some(tr("A signed 32-bit integer.").into()),
        "An unsigned 32-bit integer." => return Some(tr("An unsigned 32-bit integer.").into()),
        "A signed 16-bit integer." => return Some(tr("A signed 16-bit integer.").into()),
        "An unsigned 16-bit integer." => return Some(tr("An unsigned 16-bit integer.").into()),
        "A byte (0 to 255)." => return Some(tr("A byte (0 to 255).").into()),
        "A signed 64-bit integer." => return Some(tr("A signed 64-bit integer.").into()),
        "An unsigned 64-bit integer." => return Some(tr("An unsigned 64-bit integer.").into()),
        "An app setting that is a JSON object or a mixed list: read-only here." => {
            return Some(tr("An app setting that is a JSON object or a mixed list: read-only here.").into());
        }
        _ => {}
    }
    if let Some(rest) = s
        .strip_prefix("An array of mixed types (")
        .and_then(|r| r.strip_suffix("): shown as REG_MULTI_SZ, read-only here."))
    {
        return Some(
            tr("An array of mixed types ({0}): shown as REG_MULTI_SZ, read-only here.")
                .replace("{0}", rest),
        );
    }
    if let Some(rest) = s
        .strip_prefix("An array of ")
        .and_then(|r| r.strip_suffix(", one item per line."))
    {
        let name = array_elem_name_tr(rest);
        return Some(tr("An array of {0}, one item per line.").replace("{0}", name));
    }
    if let Some(rest) = s
        .strip_prefix("A GVariant of type ")
        .and_then(|r| r.strip_suffix(", edited as GVariant text."))
    {
        return Some(tr("A GVariant of type {0}, edited as GVariant text.").replace("{0}", rest));
    }

    // 2. BadValue & parse errors from values.rs
    if s == "Value data is empty." {
        return Some(tr("Value data is empty.").into());
    }
    if s == "A boolean takes 1 (true) or 0 (false)." {
        return Some(tr("A boolean takes 1 (true) or 0 (false).").into());
    }
    if s == "Not a finite number." {
        return Some(tr("Not a finite number.").into());
    }
    if let Some(rest) = s.strip_prefix("Not an integer type: ") {
        return Some(tr("Not an integer type: {0}").replace("{0}", rest));
    }
    if let Some((tok, base_word)) = s
        .strip_suffix(" number.")
        .and_then(|p| p.rsplit_once(" is not a "))
    {
        return Some(match base_word {
            "hexadecimal" => tr("{0} is not a hexadecimal number.").replace("{0}", tok),
            "decimal" => tr("{0} is not a decimal number.").replace("{0}", tok),
            other => tr("{0} is not a {1} number.")
                .replace("{0}", tok)
                .replace("{1}", other),
        });
    }
    if let Some(mid) = s
        .strip_prefix("The number must be between ")
        .and_then(|r| r.strip_suffix(" for this type."))
    {
        if let Some((lo, hi)) = mid.split_once(" and ") {
            return Some(
                tr("The number must be between {0} and {1} for this type.")
                    .replace("{0}", lo)
                    .replace("{1}", hi),
            );
        }
    }
    if let Some(tok) = s.strip_suffix(" is not a number (use a point for decimals).") {
        return Some(tr("{0} is not a number (use a point for decimals).").replace("{0}", tok));
    }
    if let Some(other) = s
        .strip_prefix("Items of type ")
        .and_then(|r| r.strip_suffix(" cannot be typed here."))
    {
        return Some(tr("Items of type {0} cannot be typed here.").replace("{0}", other));
    }
    if let Some(rest) = s.strip_prefix("Not a GVariant of type ") {
        return Some(tr("Not a GVariant of type {0}").replace("{0}", rest));
    }

    // 3. Read-only / store messages / nfua_config / stores
    if let Some(roots) = s
        .strip_prefix("HKEY_LOCAL_MACHINE\\SOFTWARE\\NFUA shows the system-wide NFUA OS defaults from ")
        .and_then(|r| r.strip_suffix(": they belong to the installed packages and would need root, which the Registry Editor never uses."))
    {
        return Some(
            tr("HKEY_LOCAL_MACHINE\\SOFTWARE\\NFUA shows the system-wide NFUA OS defaults from {0}: they belong to the installed packages and would need root, which the Registry Editor never uses.")
                .replace("{0}", roots),
        );
    }
    if let Some(rest) = s.strip_prefix("The dconf database ") {
        if let Some((db, err)) = rest.split_once(" cannot be read: ") {
            return Some(
                tr("The dconf database {0} cannot be read: {1}")
                    .replace("{0}", db)
                    .replace("{1}", err),
            );
        }
    }
    if s == "A name cannot be empty or contain \"/\" or \"\\\"." {
        return Some(tr("A name cannot be empty or contain \"/\" or \"\\\".").into());
    }
    if s == "A dconf value name cannot be empty or contain \"/\"." {
        return Some(tr("A dconf value name cannot be empty or contain \"/\".").into());
    }
    if s == "dconf cannot store a JSON value." {
        return Some(tr("dconf cannot store a JSON value.").into());
    }
    if let Some(e) = s.strip_prefix("dconf encoding failed: ") {
        return Some(tr("dconf encoding failed: {0}").replace("{0}", e));
    }
    if let Some(e) = s.strip_prefix("dconf did not take the change: ") {
        return Some(tr("dconf did not take the change: {0}").replace("{0}", e));
    }
    if let Some(e) = s.strip_prefix("The session bus cannot be reached: ") {
        return Some(tr("The session bus cannot be reached: {0}").replace("{0}", e));
    }
    if s == "No NFUA OS settings folder is set." {
        return Some(tr("No NFUA OS settings folder is set.").into());
    }
    if s == "This key is a settings folder: values live inside a settings file's key (for example NFUA\\wm\\config)." {
        return Some(tr("This key is a settings folder: values live inside a settings file's key (for example NFUA\\wm\\config).").into());
    }
    if s == "A value name cannot be empty." {
        return Some(tr("A value name cannot be empty.").into());
    }
    if let Some(name) = s.strip_suffix(" looks like a secret: such values are hidden here on purpose and are changed only in their own app.") {
        return Some(
            tr("{0} looks like a secret: such values are hidden here on purpose and are changed only in their own app.")
                .replace("{0}", name),
        );
    }
    if s == "Values live inside a settings file's key." {
        return Some(tr("Values live inside a settings file's key.").into());
    }
    if let Some(rest) = s.strip_prefix("Settings files left out: ") {
        return Some(tr("Settings files left out: {0}").replace("{0}", rest));
    }
    if let Some(shown) = s.strip_suffix(" is a symbolic link: not written.") {
        return Some(tr("{0} is a symbolic link: not written.").replace("{0}", shown));
    }
    if let Some(shown) = s.strip_suffix(" is not a regular file.") {
        return Some(tr("{0} is not a regular file.").replace("{0}", shown));
    }
    if let Some(shown) = s.strip_suffix(" is too large to edit here.") {
        return Some(tr("{0} is too large to edit here.").replace("{0}", shown));
    }
    if let Some(e) = s.strip_prefix("Not changed, the settings file is damaged: ") {
        return Some(tr("Not changed, the settings file is damaged: {0}").replace("{0}", e));
    }
    if let Some(part) = s
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix("\" is a value in the settings file, not a key."))
    {
        return Some(
            tr("\"{0}\" is a value in the settings file, not a key.").replace("{0}", part),
        );
    }
    if let Some(name) = s
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix("\" is a key in the settings file: a value cannot replace it."))
    {
        return Some(
            tr("\"{0}\" is a key in the settings file: a value cannot replace it.")
                .replace("{0}", name),
        );
    }
    if s == "Unknown registry store." {
        return Some(tr("Unknown registry store.").into());
    }
    if s == "The shell apps' keys are their own: new keys cannot be made here." {
        return Some(tr("The shell apps' keys are their own: new keys cannot be made here.").into());
    }
    if s == "The Registry Editor cannot create the key: the key name already exists." {
        return Some(
            tr("The Registry Editor cannot create the key: the key name already exists.").into(),
        );
    }
    if s == "The shell apps' keys are their own: they cannot be deleted here." {
        return Some(
            tr("The shell apps' keys are their own: they cannot be deleted here.").into(),
        );
    }
    if s == "The shell apps' keys are their own: they cannot be renamed here." {
        return Some(
            tr("The shell apps' keys are their own: they cannot be renamed here.").into(),
        );
    }
    if s == "This key is a whole settings file of an app: it cannot be deleted here (change or delete its values instead)." {
        return Some(
            tr("This key is a whole settings file of an app: it cannot be deleted here (change or delete its values instead).").into(),
        );
    }
    if s == "This key is a whole settings file of an app: it cannot be renamed here (change or delete its values instead)." {
        return Some(
            tr("This key is a whole settings file of an app: it cannot be renamed here (change or delete its values instead).").into(),
        );
    }
    if let Some(rest) = s.strip_prefix("The Registry Editor cannot rename ") {
        if let Some((old, _)) = rest.split_once(". Specify a value name that is not empty.") {
            return Some(
                tr("The Registry Editor cannot rename {0}. Specify a value name that is not empty.")
                    .replace("{0}", old),
            );
        }
        if let Some((old, _)) = rest.split_once(". The specified value name already exists. Type another name and try again.") {
            return Some(
                tr("The Registry Editor cannot rename {0}. The specified value name already exists. Type another name and try again.")
                    .replace("{0}", old),
            );
        }
        if let Some((old, _)) = rest.split_once(". The specified key name already exists. Type another name and try again.") {
            return Some(
                tr("The Registry Editor cannot rename {0}. The specified key name already exists. Type another name and try again.")
                    .replace("{0}", old),
            );
        }
    }
    if let Some(name) = s
        .strip_prefix("The value ")
        .and_then(|r| r.strip_suffix(" no longer exists (View > Refresh)."))
    {
        return Some(tr("The value {0} no longer exists (View > Refresh).").replace("{0}", name));
    }
    if let Some(dest) = s.strip_prefix("Exported to ") {
        return Some(tr("Exported to {0}").replace("{0}", dest));
    }
    if let Some(miss) = s.strip_prefix("Cannot find ") {
        return Some(tr("Cannot find {0}").replace("{0}", miss));
    }
    if let Some((reason, tool)) = s.split_once("\n\nUse instead: ") {
        let rr = guard_reason_tr(reason);
        let tt = guard_tool_tr(tool);
        let use_instead = tr("Use instead: {0}").replace("{0}", &tt);
        return Some(format!("{rr}\n\n{use_instead}"));
    } else {
        let rr = guard_reason_tr(s);
        if rr.as_ref() != s {
            return Some(rr.into_owned());
        }
    }

    None
}
