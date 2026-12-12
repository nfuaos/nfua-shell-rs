//! Ukrainian text for archive jobs.
//!
//! The archive worker and the archive core report questions and errors in English (they are
//! also logged). Before Explorer or NFUA Archive shows one, it goes through [`localize`]: in
//! the Ukrainian locale known sentences are translated, file names and numbers stay as they
//! are, and sizes get Ukrainian units. Anything unknown is shown unchanged.

use nfua_common_rs::i18n;

/// Archive menu entries the shared catalog does not have yet, `(English, Українська)`.
const MENU: &[(&str, &str)] = &[
    ("Compress to tar.zst", "Стиснути в tar.zst"),
    ("Compress...", "Стиснути..."),
    ("Extract to...", "Видобути до..."),
    ("Open with NFUA Archive", "Відкрити в NFUA Archive"),
];

/// A menu label in the active language: the table above first, then the shared catalog.
pub fn tr(en: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        if let Some((_, u)) = MENU.iter().find(|(e, _)| *e == en) {
            return u;
        }
    }
    i18n::tr(en)
}

/// [`tr`] for a label that is not a literal (menu keys in the menu arranger).
pub fn tr_dyn(en: &str) -> std::borrow::Cow<'_, str> {
    tr_dyn_in(i18n::current_locale(), en)
}

fn tr_dyn_in<'a>(loc: &str, en: &'a str) -> std::borrow::Cow<'a, str> {
    if loc == "uk" {
        if let Some((_, u)) = MENU.iter().find(|(e, _)| *e == en) {
            return std::borrow::Cow::Borrowed(u);
        }
    }
    i18n::tr_dyn_locale(loc, en)
}

/// Whole messages, `(English, Українська)`.
const EXACT: &[(&str, &str)] = &[
    // Questions.
    ("This archive is over the limits.", "Цей архів перевищує ліміти."),
    ("Several files share the same packed bytes.", "Кілька файлів використовують ті самі стиснені байти."),
    // Explorer's own job errors.
    ("The archive worker cannot be started.", "Не вдається запустити обробник архівів."),
    ("no archive format chosen", "формат архіву не вибрано"),
    // The worker client.
    ("the archive worker stopped", "обробник архівів зупинився"),
    ("the archive worker sent an over-long line", "обробник архівів надіслав задовгий рядок"),
    ("cancelled", "скасовано"),
    ("failed", "помилка"),
    ("no pipe", "немає каналу зв'язку"),
    ("parent gone", "батьківський процес завершився"),
    // The worker itself.
    ("refusing to run archive jobs as root", "завдання з архівами не запускаються від імені root"),
    ("the caller is gone", "програма, що запустила завдання, уже закрилася"),
    ("this kernel has no Landlock; archive jobs need it", "це ядро не має Landlock, а завдання з архівами потребують його"),
    ("no stage folder", "немає тимчасової теки"),
    ("no work folder", "немає робочої теки"),
    ("empty password", "порожній пароль"),
    ("line too long", "задовгий рядок"),
    // Archive core.
    ("the password is wrong", "пароль неправильний"),
    ("the disk is full", "диск заповнено"),
    ("the archive has too many files", "в архіві забагато файлів"),
    ("the archive's list of files is too large", "список файлів архіву завеликий"),
    ("The archive changed while it was being extracted.", "Архів змінився під час видобування."),
    ("an earlier write to this archive failed", "попередній запис у цей архів не вдався"),
    ("a single compressed file holds exactly one file", "окремий стиснений файл містить рівно один файл"),
    ("a source has no name", "одне з джерел не має назви"),
    ("bad name", "хибна назва"),
    ("no free name for the archive", "немає вільної назви для архіву"),
    ("pick one file", "виберіть один файл"),
    ("7z: pick items from one folder", "7z: виберіть елементи з однієї теки"),
    ("7z: a name with a line break cannot be packed", "7z: назву з розривом рядка не можна запакувати"),
    ("7-Zip could not create the archive", "7-Zip не зміг створити архів"),
    ("7-Zip cannot open it", "7-Zip не може його відкрити"),
    ("7-Zip found errors", "7-Zip знайшов помилки"),
    ("7-Zip listed an over-long line", "7-Zip видав задовгий рядок у списку"),
    ("7-Zip reported an error", "7-Zip повідомив про помилку"),
    ("a member name breaks the 7-Zip listing", "назва файлу в архіві ламає список 7-Zip"),
    ("unexpected 7-Zip listing block", "неочікуваний блок у списку 7-Zip"),
    ("a member name is too long", "назва файлу в архіві задовга"),
    ("bad header checksum", "хибна контрольна сума заголовка"),
    ("bad PAX size", "хибний розмір PAX"),
    ("header records too large", "записи заголовків завеликі"),
    ("number too large", "число завелике"),
    ("sizes overflow", "розміри переповнюють лічильник"),
    ("the declared sizes overflow", "заявлені розміри переповнюють лічильник"),
    ("the archive ends early", "архів закінчується передчасно"),
    ("the archive ends inside a header", "архів обривається посеред заголовка"),
    ("the archive ends inside a file", "архів обривається посеред файлу"),
    ("the encrypted data does not match its authentication code", "зашифровані дані не збігаються з кодом автентифікації"),
    ("too many extension headers", "забагато розширених заголовків"),
    ("member is larger than declared", "файл більший, ніж заявлено"),
    ("unknown", "причина невідома"),
    ("unknown op", "невідома операція"),
    ("the member's local header is missing", "немає локального заголовка файлу"),
    ("the member's local name does not match the directory", "локальна назва файлу не збігається з каталогом архіву"),
    ("the member's data runs past the end of the archive", "дані файлу виходять за кінець архіву"),
    ("7-Zip (7z) is not installed", "7-Zip (7z) не встановлено"),
    ("AES key length", "довжина ключа AES"),
    ("HMAC key", "ключ HMAC"),
    ("GNU sparse files", "розріджені файли GNU"),
    ("only ZIP (AES-256) and 7z archives take a password", "пароль підтримують лише архіви ZIP (AES-256) і 7z"),
    ("PKWARE strong encryption", "посилене шифрування PKWARE"),
    ("split (multi-part) ZIP archives", "розділені (багатотомні) архіви ZIP"),
    ("this is not an archive this app can open", "це не архів, який може відкрити ця програма"),
    ("unknown format", "невідомий формат"),
    ("it is empty", "вона порожня"),
    ("it is an absolute path", "це абсолютний шлях"),
    ("it holds a NUL byte", "вона містить байт NUL"),
    ("it climbs out with \"..\"", "вона виходить за межі через \"..\""),
    ("it is too long", "вона задовга"),
    ("xz: not enough memory", "xz: недостатньо пам'яті"),
    ("bzip2: not enough memory", "bzip2: недостатньо пам'яті"),
    ("zstd: no memory", "zstd: недостатньо пам'яті"),
    // A path that is not a regular file, refused before it is opened.
    ("it is a named pipe, not a file", "це іменований канал, а не файл"),
    ("it is a socket, not a file", "це сокет, а не файл"),
    ("it is a device, not a file", "це пристрій, а не файл"),
    ("it is a folder, not a file", "це тека, а не файл"),
    ("it is not a regular file", "це не звичайний файл"),
    ("not an absolute path", "шлях не абсолютний"),
    ("the path is not valid UTF-8", "шлях не є коректним UTF-8"),
    // Operating system errors (`io::Error` text).
    ("Permission denied", "Доступ заборонено"),
    ("Operation not permitted", "Операцію не дозволено"),
    ("No such file or directory", "Немає такого файлу або теки"),
    ("No space left on device", "На пристрої не залишилося місця"),
    ("Read-only file system", "Файлова система лише для читання"),
    ("File exists", "Файл уже існує"),
    ("Disk quota exceeded", "Перевищено дискову квоту"),
    ("Input/output error", "Помилка введення-виведення"),
    ("Is a directory", "Це тека"),
    ("Not a directory", "Це не тека"),
    ("File name too long", "Задовга назва файлу"),
    ("Directory not empty", "Тека не порожня"),
    ("Too many open files", "Забагато відкритих файлів"),
    ("Too many levels of symbolic links", "Забагато рівнів символьних посилань"),
    ("Device or resource busy", "Пристрій або ресурс зайнятий"),
    ("Broken pipe", "Канал зв'язку розірвано"),
    ("Cannot allocate memory", "Не вдається виділити пам'ять"),
];

/// Messages with parts that change. `{}` is kept as it is (a name, a number or a size; sizes
/// get Ukrainian units), `{m}` is itself a message and is translated too. Tried in order.
const TEMPLATES: &[(&str, &str)] = &[
    // Zip-bomb questions.
    ("This archive expands to {} from {} ({}:1). {m}", "Після розпакування цей архів займе {} замість {} ({}:1). {m}"),
    ("This archive expands to {} from {} ({}:1).", "Після розпакування цей архів займе {} замість {} ({}:1)."),
    ("Over the limit of {}.", "Перевищено ліміт {}."),
    ("One file is {}, over the limit of {}.", "Один файл має розмір {}, а ліміт {}."),
    ("Packed more than {}:1.", "Стиснено більш ніж {}:1."),
    ("{} files, over the limit of {}.", "Файлів: {}, а ліміт {}."),
    ("This file has unpacked to {} so far from {} ({}:1) and is still growing.", "Цей файл уже розпакувався до {} із {} ({}:1) і далі росте."),
    // Wrappers.
    ("the archive is damaged: {m}", "архів пошкоджено: {m}"),
    ("not supported: {m}", "не підтримується: {m}"),
    ("the archive worker did not start: {m}", "не вдалося запустити обробник архівів: {m}"),
    ("the archive worker stopped: {m}", "обробник архівів зупинився: {m}"),
    ("the archive worker stopped ({})", "обробник архівів зупинився ({})"),
    ("sandbox: {m}", "ізоляція: {m}"),
    ("bad job: {}", "хибне завдання: {}"),
    // Browsing inside an archive.
    ("This archive cannot be unpacked ({}): {m}", "Цей архів не вдається розпакувати ({}): {m}"),
    // Free space, checked before anything is written.
    ("Not enough free space: {} needed, {} free.", "Недостатньо вільного місця: потрібно {}, вільно {}."),
    ("Not enough free space: {} needed.", "Недостатньо вільного місця: потрібно {}."),
    // Archive core.
    ("{}: already exists", "{}: уже існує"),
    ("{}: a symlink or file is in the way, not written", "{}: заважає символьне посилання або файл, не записано"),
    ("{}: the archive unpacks to more than approved", "{}: архів розпаковується до більшого розміру, ніж дозволено"),
    ("{}: more data than declared", "{}: даних більше, ніж заявлено"),
    ("{}: {} of {} bytes", "{}: {} з {} байтів"),
    ("{}: changed while extracting, not replaced", "{}: змінився під час видобування, не замінено"),
    ("{}: bad link target", "{}: хибна ціль посилання"),
    ("{} changed while it was being packed", "{} змінився під час пакування"),
    ("The archive lists more than {} members or too many long names.", "Архів містить понад {} записів або забагато довгих назв."),
    ("The archive lists more than {} members.", "Архів містить понад {} записів."),
    ("the archive has no member number {}", "в архіві немає запису з номером {}"),
    ("the name {} cannot be stored: {m}", "назву {} не можна зберегти: {m}"),
    ("the link {} has no usable target", "посилання {} не має придатної цілі"),
    ("{} archives cannot be created", "архіви {} не можна створювати"),
    ("ZIP compression method {}", "метод стиснення ZIP {}"),
    ("AES strength {}", "стійкість AES {}"),
    ("bad number field {}", "хибне числове поле {}"),
    ("{} file(s): permissions could not be set on this drive", "Файлів: {}, права доступу на цьому диску встановити не вдалося"),
    // Operating system errors.
    ("{m} (os error {})", "{m} (помилка ОС {})"),
];

/// `message` in the active language.
pub fn localize(message: &str) -> String {
    localize_for(i18n::current_locale(), message)
}

/// `message` in `locale` (Ukrainian or English; English for any other locale).
pub fn localize_for(locale: &str, message: &str) -> String {
    if locale != "uk" {
        return message.to_string();
    }
    let out = uk(message);
    // The core's sentences start in lower case because they are often embedded; shown on
    // their own they start with a capital.
    let mut chars = out.chars();
    match chars.next() {
        Some(c) if out != message && c.is_lowercase() && message.starts_with(|m: char| m.is_lowercase()) => c.to_uppercase().chain(chars).collect(),
        _ => out,
    }
}

fn uk(s: &str) -> String {
    if let Some((_, u)) = EXACT.iter().find(|(e, _)| *e == s) {
        return (*u).to_string();
    }
    for (en, ukt) in TEMPLATES {
        if let Some(parts) = match_template(en, s) {
            return fill(ukt, &parts);
        }
    }
    // Several sentences: translate each one.
    if s.contains(". ") {
        let sentences: Vec<&str> = s.split_inclusive(". ").map(str::trim_end).collect();
        let done: Vec<String> = sentences.iter().map(|p| uk(p)).collect();
        if done.iter().zip(&sentences).any(|(d, p)| d != p) {
            return done.join(" ");
        }
    }
    // `path: reason`: keep the path, translate the reason.
    if let Some((head, tail)) = s.split_once(": ") {
        let t = uk(tail);
        if t != tail {
            return format!("{head}: {t}");
        }
    }
    s.to_string()
}

/// A captured part of a template: plain or a nested message.
struct Part<'a> {
    text: &'a str,
    nested: bool,
}

/// Match `s` against `template`; on success the parts in order. A part takes as little text
/// as it can, except the last one, which takes the rest.
fn match_template<'a>(template: &str, s: &'a str) -> Option<Vec<Part<'a>>> {
    let mut lits: Vec<&str> = Vec::new();
    let mut kinds: Vec<bool> = Vec::new();
    let mut rest = template;
    loop {
        let plain = rest.find("{}");
        let nested = rest.find("{m}");
        let (at, len, is_nested) = match (plain, nested) {
            (Some(p), Some(n)) if n < p => (n, 3, true),
            (Some(p), _) => (p, 2, false),
            (None, Some(n)) => (n, 3, true),
            (None, None) => break,
        };
        lits.push(&rest[..at]);
        kinds.push(is_nested);
        rest = &rest[at + len..];
    }
    lits.push(rest);
    if kinds.is_empty() {
        return None;
    }
    let sentence = template.ends_with('.');
    let mut cur = s.strip_prefix(lits[0])?;
    let mut parts = Vec::with_capacity(kinds.len());
    for (i, &nested) in kinds.iter().enumerate() {
        let next = lits[i + 1];
        let last = i + 1 == kinds.len();
        let end = if last {
            if !cur.ends_with(next) || cur.len() < next.len() {
                return None;
            }
            cur.len() - next.len()
        } else if next.is_empty() {
            return None;
        } else {
            cur.find(next)?
        };
        let text = &cur[..end];
        // A sentence template never swallows the next sentence.
        if text.is_empty() || (!nested && sentence && text.contains(". ")) {
            return None;
        }
        parts.push(Part { text, nested });
        cur = &cur[end + next.len()..];
    }
    Some(parts)
}

fn fill(template: &str, parts: &[Part<'_>]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    let mut it = parts.iter();
    loop {
        let plain = rest.find("{}");
        let nested = rest.find("{m}");
        let (at, len) = match (plain, nested) {
            (Some(p), Some(n)) if n < p => (n, 3),
            (Some(p), _) => (p, 2),
            (None, Some(n)) => (n, 3),
            (None, None) => break,
        };
        out.push_str(&rest[..at]);
        if let Some(p) = it.next() {
            if p.nested {
                out.push_str(&uk(p.text));
            } else {
                out.push_str(&uk_size(p.text));
            }
        }
        rest = &rest[at + len..];
    }
    out.push_str(rest);
    out
}

/// `48.0 GB` -> `48,0 ГБ`; anything else unchanged.
fn uk_size(v: &str) -> String {
    let Some((num, unit)) = v.split_once(' ') else {
        return v.to_string();
    };
    let unit_uk = match unit {
        "B" => "Б",
        "KB" => "КБ",
        "MB" => "МБ",
        "GB" => "ГБ",
        "TB" => "ТБ",
        _ => return v.to_string(),
    };
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return v.to_string();
    }
    format!("{} {unit_uk}", num.replace('.', ","))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The four letters Russian has and Ukrainian lacks, in either case (written as escapes so
    /// this file passes its own check).
    pub(crate) fn has_russian_letters(s: &str) -> bool {
        s.chars().any(|c| matches!(c, '\u{44b}' | '\u{42b}' | '\u{44d}' | '\u{42d}' | '\u{451}' | '\u{401}' | '\u{44a}' | '\u{42a}'))
    }

    #[test]
    fn archive_text_tables_are_ukrainian() {
        for (en, u) in EXACT.iter().chain(TEMPLATES).chain(MENU) {
            assert!(!has_russian_letters(u), "{u}");
            assert_ne!(en, u, "{en}");
            assert!(u.chars().any(|c| ('а'..='я').contains(&c) || "іїєґІЇЄҐ".contains(c)), "{u}");
        }
        for (en, u) in TEMPLATES {
            assert_eq!(en.matches("{}").count(), u.matches("{}").count(), "{en}");
            assert_eq!(en.matches("{m}").count(), u.matches("{m}").count(), "{en}");
        }
        let src = include_str!("archive_text.rs");
        assert!(!has_russian_letters(src));
    }

    /// Every `archive_text::tr("…")` in Explorer has Ukrainian text.
    #[test]
    fn archive_text_menu_labels_are_ukrainian() {
        let mut n = 0;
        for src in [include_str!("lib.rs"), include_str!("dialogs_ui.rs")] {
            for chunk in src.split("archive_text::tr(\"").skip(1) {
                let en = chunk.split('"').next().unwrap();
                let u = tr_dyn_in("uk", en);
                assert_ne!(u, en, "{en}");
                assert!(!has_russian_letters(&u), "{u}");
                n += 1;
            }
        }
        assert!(n >= 8, "{n}");
        for (en, u) in MENU {
            assert_eq!(tr_dyn_in("uk", en), *u);
            assert_eq!(tr_dyn_in("en", en), *en);
        }
    }

    #[test]
    fn archive_text_budget_question() {
        let en = "This archive expands to 40.0 GB from 4.0 MB (10240:1). Over the limit of 20.0 GB. One file is 40.0 GB, over the limit of 8.0 GB. Packed more than 1000:1. 200000 files, over the limit of 100000. Several files share the same packed bytes.";
        let u = localize_for("uk", en);
        assert_eq!(
            u,
            "Після розпакування цей архів займе 40,0 ГБ замість 4,0 МБ (10240:1). Перевищено ліміт 20,0 ГБ. Один файл має розмір 40,0 ГБ, а ліміт 8,0 ГБ. Стиснено більш ніж 1000:1. Файлів: 200000, а ліміт 100000. Кілька файлів використовують ті самі стиснені байти."
        );
        assert_eq!(localize_for("en", en), en);
        assert_eq!(localize_for("de", en), en);
        assert_eq!(
            localize_for("uk", "This archive cannot be unpacked (zstd): Permission denied (os error 13)"),
            "Цей архів не вдається розпакувати (zstd): Доступ заборонено (помилка ОС 13)"
        );
        assert_eq!(
            localize_for("uk", "This file has unpacked to 64 MB so far from 10 B (6710886:1) and is still growing."),
            "Цей файл уже розпакувався до 64 МБ із 10 Б (6710886:1) і далі росте."
        );
    }

    #[test]
    fn archive_text_errors_keep_names_and_capitalise() {
        assert_eq!(localize_for("uk", "the password is wrong"), "Пароль неправильний");
        assert_eq!(localize_for("uk", "the archive is damaged: docs/a.txt: more data than declared"), "Архів пошкоджено: docs/a.txt: даних більше, ніж заявлено");
        assert_eq!(localize_for("uk", "not supported: ZIP compression method 99"), "Не підтримується: метод стиснення ZIP 99");
        assert_eq!(localize_for("uk", "Фото: Звіт.txt: already exists"), "Фото: Звіт.txt: уже існує");
        assert_eq!(localize_for("uk", "/home/u/Нова тека: Permission denied (os error 13)"), "/home/u/Нова тека: Доступ заборонено (помилка ОС 13)");
        assert_eq!(localize_for("uk", "the archive worker stopped (exit status: 1)"), "Обробник архівів зупинився (exit status: 1)");
        assert_eq!(localize_for("uk", "sandbox: Operation not permitted (os error 1)"), "Ізоляція: Операцію не дозволено (помилка ОС 1)");
        assert_eq!(localize_for("uk", "3 file(s): permissions could not be set on this drive"), "Файлів: 3, права доступу на цьому диску встановити не вдалося");
        assert_eq!(
            localize_for("uk", "the name \"/etc/x\" cannot be stored: it is an absolute path"),
            "Назву \"/etc/x\" не можна зберегти: це абсолютний шлях"
        );
        // Unknown text stays as it is.
        assert_eq!(localize_for("uk", "zstd: Unknown frame descriptor"), "zstd: Unknown frame descriptor");
        // Free space and paths that are not files.
        assert_eq!(
            localize_for("uk", "Not enough free space: 1.5 GB needed, 300 MB free."),
            "Недостатньо вільного місця: потрібно 1,5 ГБ, вільно 300 МБ."
        );
        assert_eq!(localize_for("uk", "Not enough free space: 12 KB needed."), "Недостатньо вільного місця: потрібно 12 КБ.");
        assert_eq!(localize_for("uk", "/tmp/a.zip: it is a named pipe, not a file"), "/tmp/a.zip: це іменований канал, а не файл");
        assert_eq!(localize_for("uk", "it is a folder, not a file"), "Це тека, а не файл");
        assert_eq!(localize_for("uk", "the path is not valid UTF-8"), "Шлях не є коректним UTF-8");
        assert_eq!(localize_for("en", "it is a device, not a file"), "it is a device, not a file");
        assert_eq!(uk_size("12 KB"), "12 КБ");
        assert_eq!(uk_size("1.5 GB"), "1,5 ГБ");
        assert_eq!(uk_size("12 files"), "12 files");
    }

    /// Every error the archive core and the worker can send has Ukrainian text.
    #[test]
    fn archive_text_covers_every_worker_and_core_error() {
        let sources = [
            include_str!("../../nfua-arcworker-rs/src/lib.rs"),
            include_str!("../../../crates/nfua-archive-core/src/lib.rs"),
            include_str!("../../../crates/nfua-archive-core/src/job.rs"),
            include_str!("../../../crates/nfua-archive-core/src/sink.rs"),
            include_str!("../../../crates/nfua-archive-core/src/tar.rs"),
            include_str!("../../../crates/nfua-archive-core/src/sevenz.rs"),
            include_str!("../../../crates/nfua-archive-core/src/budget.rs"),
            include_str!("../../../crates/nfua-archive-core/src/client.rs"),
            include_str!("../../../crates/nfua-archive-core/src/zip/read.rs"),
            include_str!("../../../crates/nfua-archive-core/src/zip/write.rs"),
            include_str!("../../../crates/nfua-archive-core/src/zip/mod.rs"),
            include_str!("../../../crates/nfua-archive-core/src/zip/names.rs"),
            include_str!("../../../crates/nfua-archive-core/src/zip/aes.rs"),
        ];
        let mut seen = 0;
        let mut missing = Vec::new();
        for src in sources {
            let src = src.split("#[cfg(test)]").next().unwrap_or(src);
            for marker in ["Error::Refused(", "Error::Damaged(", "Error::Unsupported(", "return Err(\"", "refuse(\""] {
                for (at, _) in src.match_indices(marker) {
                    let after = &src[at + marker.len()..];
                    // `format!(` and the literal may each start on a line of their own.
                    let after = after.trim_start();
                    let after = after.strip_prefix("format!(").map_or(after, str::trim_start);
                    let Some(body) = after.strip_prefix('"').or_else(|| marker.ends_with('"').then_some(after)) else {
                        continue;
                    };
                    let Some(lit) = rust_literal(body) else { continue };
                    if lit.is_empty() || lit.contains('\n') {
                        continue;
                    }
                    // Fill placeholders with a name.
                    let sample = fill_braces(&lit, "x1");
                    seen += 1;
                    let mut msg = sample.clone();
                    if marker == "Error::Damaged(" {
                        msg = format!("the archive is damaged: {sample}");
                    } else if marker == "Error::Unsupported(" {
                        msg = format!("not supported: {sample}");
                    }
                    let u = localize_for("uk", &msg);
                    let only_ascii = u.is_ascii();
                    let tail_ok = !matches!(marker, "Error::Damaged(" | "Error::Unsupported(") || uk(&sample) != sample || sample == "x1: x1";
                    if only_ascii || !tail_ok {
                        missing.push(msg);
                    }
                }
            }
        }
        assert!(seen > 50, "found {seen} messages");
        assert!(missing.is_empty(), "no Ukrainian text for: {missing:#?}");
    }

    /// The sentences for a path that is not a file, the worker client's path errors and
    /// Explorer's own free-space refusal have Ukrainian text.
    #[test]
    fn archive_text_covers_not_a_file_and_free_space() {
        let core = include_str!("../../../crates/nfua-archive-core/src/lib.rs");
        let body = core.split("fn not_regular_text(").nth(1).expect("not_regular_text").split("\n}\n").next().unwrap();
        let client = include_str!("../../../crates/nfua-archive-core/src/client.rs");
        let paths = client.split("fn path_str(").nth(1).expect("path_str").split("\n}\n").next().unwrap();
        let mut seen = 0;
        for src in [body, paths] {
            for lit in src.split('"').skip(1).step_by(2) {
                if lit.contains(' ') {
                    seen += 1;
                    assert!(!localize_for("uk", lit).is_ascii(), "no Ukrainian text for {lit:?}");
                }
            }
        }
        assert_eq!(seen, 7);
        let own = include_str!("archive_fs.rs");
        let lit = own.split("Err(format!(\"Not enough free space").nth(1).expect("free-space error").split('"').next().unwrap();
        let msg = fill_braces(&format!("Not enough free space{lit}"), "4 GB");
        assert_eq!(localize_for("uk", &msg), "Недостатньо вільного місця: потрібно 4 ГБ.");
    }

    /// The body of a string literal that starts right after its opening quote.
    fn rust_literal(body: &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    'n' => out.push('\n'),
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        None
    }

    /// `{rel}: {e}` -> `x1: x1`; `{s:?}` and `{}` alike.
    fn fill_braces(lit: &str, with: &str) -> String {
        let mut out = String::new();
        let mut rest = lit;
        while let Some(at) = rest.find('{') {
            out.push_str(&rest[..at]);
            match rest[at..].find('}') {
                Some(end) => {
                    out.push_str(with);
                    rest = &rest[at + end + 1..];
                }
                None => {
                    rest = &rest[at..];
                    break;
                }
            }
        }
        out.push_str(rest);
        out
    }
}
