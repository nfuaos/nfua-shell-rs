//! Ukrainian voice command translator mirroring `nfua-voice/uk.py`.
//!
//! Translates Ukrainian spoken sentences into the English command grammar while
//! keeping a reverse map (`back`) so search queries, reminders, timer names, and
//! typed text preserve the user's exact Ukrainian words.

use std::collections::HashMap;

const TYPE_WORDS: &[&str] = &["надрукуй", "напиши", "набери"];

/// Longest-match-first Ukrainian phrase -> English command phrase table.
const PHRASES: &[(&str, &str)] = &[
    // verbs
    ("відкрий", "open"),
    ("відкрити", "open"),
    ("запусти", "open"),
    ("запустити", "open"),
    ("увімкни", "open"),
    ("закрий", "close"),
    ("закрити", "close"),
    ("вийди з", "close"),
    ("заверши", "close"),
    ("згорни", "minimize"),
    ("згорнути", "minimize"),
    ("розгорни", "maximize"),
    ("розгорнути", "maximize"),
    ("віднови вікно", "restore the window"),
    ("перейди до", "switch to"),
    ("перейди в", "switch to"),
    ("переключись на", "switch to"),
    ("переключи на", "switch to"),
    ("покажи", "show"),
    // active window, desktops
    ("закрий це вікно", "close this window"),
    ("закрий вікно", "close this window"),
    ("згорни все", "minimize everything"),
    ("покажи робочий стіл", "show desktop"),
    ("наступний робочий стіл", "next desktop"),
    ("попередній робочий стіл", "previous desktop"),
    ("новий робочий стіл", "new desktop"),
    ("робочий стіл", "desktop"),
    ("перегляд завдань", "task view"),
    ("прикріпи ліворуч", "snap left"),
    ("прикріпи праворуч", "snap right"),
    ("вліво", "left"),
    ("вправо", "right"),
    ("ліворуч", "left"),
    ("праворуч", "right"),
    // sound
    ("гучніше", "louder"),
    ("голосніше", "louder"),
    ("тихіше", "quieter"),
    ("зроби гучніше", "louder"),
    ("зроби тихіше", "quieter"),
    ("вимкни звук", "mute"),
    ("увімкни звук", "unmute"),
    ("без звуку", "mute"),
    ("гучність", "volume"),
    ("звук", "sound"),
    ("максимальна гучність", "max volume"),
    // screen, media, other
    ("яскравість", "brightness"),
    ("максимальна яскравість", "brightness max"),
    ("приглуши екран", "dim the screen"),
    ("зроби скріншот", "take a screenshot"),
    ("скріншот", "screenshot"),
    ("знімок екрана", "screenshot"),
    ("заблокуй комп'ютер", "lock the computer"),
    ("заблокуй екран", "lock the screen"),
    ("заблокуй", "lock"),
    ("наступний трек", "next track"),
    ("наступна пісня", "next track"),
    ("попередній трек", "previous track"),
    ("попередня пісня", "previous track"),
    ("пауза", "pause"),
    ("продовжи", "play"),
    ("відтвори", "play"),
    ("котра година", "what time is it"),
    ("скільки часу", "what time is it"),
    ("яка година", "what time is it"),
    ("яке сьогодні число", "whats the date"),
    ("яка сьогодні дата", "whats the date"),
    ("яка дата", "whats the date"),
    ("шукай", "search for"),
    ("знайди", "search for"),
    ("пошукай", "search for"),
    ("загугли", "google"),
    ("на ютубі", "on youtube"),
    ("в ютубі", "on youtube"),
    ("у ютубі", "on youtube"),
    ("в гуглі", "on google"),
    ("файли", "files"),
    ("в файлах", "in files"),
    ("постав таймер на", "set a timer for"),
    ("таймер на", "timer for"),
    ("нагадай мені через", "remind me in"),
    ("нагадай через", "remind me in"),
    ("скасуй таймери", "cancel all timers"),
    ("хвилин", "minutes"),
    ("хвилини", "minutes"),
    ("хвилину", "minute"),
    ("хвилина", "minute"),
    ("секунд", "seconds"),
    ("секунди", "seconds"),
    ("годин", "hours"),
    ("години", "hours"),
    ("годину", "hour"),
    ("розбуди мене о", "wake me at"),
    ("розбуди мене в", "wake me at"),
    ("розбуди о", "wake me at"),
    ("будильник на", "set an alarm for"),
    ("постав будильник на", "set an alarm for"),
    ("на будні", "on weekdays"),
    ("по буднях", "on weekdays"),
    ("на вихідні", "on weekends"),
    ("щодня", "every day"),
    ("запусти секундомір", "start the stopwatch"),
    ("увімкни секундомір", "start the stopwatch"),
    ("зупини секундомір", "stop the stopwatch"),
    ("скинь секундомір", "reset the stopwatch"),
    ("секундомір", "stopwatch"),
    ("коло", "lap"),
    ("почни фокус", "start focus"),
    ("запусти фокус", "start focus"),
    ("зупини фокус", "stop focus"),
    ("пауза фокусу", "pause focus"),
    ("почни помідор", "start a pomodoro"),
    ("пропусти перерву", "skip the break"),
    ("скільки залишилось", "how long is left"),
    ("скільки лишилось", "how long is left"),
    ("скасуй таймер", "cancel the timer"),
    ("скасуй усі таймери", "cancel all timers"),
    ("скасуй всі таймери", "cancel all timers"),
    ("поставь таймер на", "set a timer for"),
    ("таймер", "timer"),
    ("о", "at"),
    ("не турбувати", "do not disturb"),
    ("вимкни не турбувати", "turn off do not disturb"),
    ("режим гри", "game mode"),
    ("ігровий режим", "game mode"),
    ("увімкни режим гри", "turn on game mode"),
    ("вимкни режим гри", "turn off game mode"),
    ("зміни розкладку", "switch layout"),
    ("переключи розкладку", "switch layout"),
    ("зміни мову", "switch layout"),
    ("на англійську", "to english"),
    ("на українську", "to ukrainian"),
    ("що я можу сказати", "what can i say"),
    ("допомога", "help"),
    ("останні команди", "last commands"),
    ("скасуй", "cancel"),
    ("відміна", "cancel"),
    ("нічого", "nothing"),
    ("налаштування", "settings"),
    ("параметри", "settings"),
    // common app and site names said in Ukrainian
    ("хром", "chrome"),
    ("гугл хром", "google chrome"),
    ("браузер", "browser"),
    ("стім", "steam"),
    ("пейнт", "paint"),
    ("калькулятор", "calculator"),
    ("блокнот", "notepad"),
    ("провідник", "explorer"),
    ("термінал", "terminal"),
    ("диспетчер завдань", "task manager"),
    ("диспетчер пристроїв", "device manager"),
    ("ютуб", "youtube"),
    ("гугл", "google"),
    ("телеграм", "telegram"),
    ("дота", "dota"),
    ("торрент", "torrent"),
    ("завантаження", "downloads"),
    ("документи", "documents"),
    ("зображення", "pictures"),
    ("музика", "music"),
    ("кошик", "recycle bin"),
    ("і", "and"),
    ("та", "and"),
    ("на", "to"),
    ("до", "to"),
    ("мені", "me"),
    ("будь ласка", "please"),
];

fn number_word(w: &str) -> Option<u32> {
    match w {
        "нуль" => Some(0),
        "один" | "одна" | "одну" => Some(1),
        "два" | "дві" => Some(2),
        "три" => Some(3),
        "чотири" => Some(4),
        "п'ять" => Some(5),
        "шість" => Some(6),
        "сім" => Some(7),
        "вісім" => Some(8),
        "дев'ять" => Some(9),
        "десять" => Some(10),
        "одинадцять" => Some(11),
        "дванадцять" => Some(12),
        "п'ятнадцять" => Some(15),
        "двадцять" => Some(20),
        "тридцять" => Some(30),
        "сорок" => Some(40),
        "п'ятдесят" => Some(50),
        "шістдесят" => Some(60),
        "сімдесят" => Some(70),
        "вісімдесят" => Some(80),
        "дев'яносто" => Some(90),
        "сто" => Some(100),
        _ => None,
    }
}

fn translit_char(ch: char) -> Option<&'static str> {
    match ch {
        'а' => Some("a"),
        'б' => Some("b"),
        'в' => Some("v"),
        'г' => Some("g"),
        'ґ' => Some("g"),
        'д' => Some("d"),
        'е' => Some("e"),
        'є' => Some("ye"),
        'ж' => Some("zh"),
        'з' => Some("z"),
        'и' => Some("y"),
        'і' => Some("i"),
        'ї' => Some("yi"),
        'й' => Some("y"),
        'к' => Some("k"),
        'л' => Some("l"),
        'м' => Some("m"),
        'н' => Some("n"),
        'о' => Some("o"),
        'п' => Some("p"),
        'р' => Some("r"),
        'с' => Some("s"),
        'т' => Some("t"),
        'у' => Some("u"),
        'ф' => Some("f"),
        'х' => Some("kh"),
        'ц' => Some("ts"),
        'ч' => Some("ch"),
        'ш' => Some("sh"),
        'щ' => Some("shch"),
        'ь' => Some(""),
        'ю' => Some("yu"),
        'я' => Some("ya"),
        '\'' => Some(""),
        'ё' => Some("yo"),
        'ы' => Some("y"),
        'э' => Some("e"),
        'ъ' => Some(""),
        _ => None,
    }
}

pub fn is_cyrillic_char(c: char) -> bool {
    let lc = c.to_lowercase().next().unwrap_or(c);
    matches!(lc, 'а'..='щ' | 'ь' | 'ю' | 'я' | 'є' | 'і' | 'ї' | 'ґ' | 'ё' | 'ы' | 'э' | 'ъ')
}

pub fn has_cyrillic(text: &str) -> bool {
    text.chars().any(is_cyrillic_char)
}

fn is_uk_word_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '\'' || is_cyrillic_char(c)
}

fn extract_words(text: &str) -> Vec<String> {
    let lowered = text
        .to_lowercase()
        .replace(['’', 'ʼ', '`'], "'");
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in lowered.chars() {
        if is_uk_word_char(c) {
            cur.push(c);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Match `^\W*(надрукуй|напиши|набери)\W+(.+?)\s*$` preserving the exact payload case & punctuation.
fn match_type_prefix(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let start_idx = trimmed
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric() || *c == '_')
        .map(|(i, _)| i)?;
    let rest = &trimmed[start_idx..];
    for &kw in TYPE_WORDS {
        let kw_chars = kw.chars().count();
        let prefix: String = rest.chars().take(kw_chars).collect();
        if prefix.to_lowercase() == kw {
            let byte_len = prefix.len();
            let after_kw = &rest[byte_len..];
            // Must have at least one non-word separator char before payload
            let mut sep_end = None;
            let mut saw_sep = false;
            for (bi, ch) in after_kw.char_indices() {
                if ch.is_alphanumeric() || ch == '_' {
                    if saw_sep {
                        sep_end = Some(bi);
                    }
                    break;
                } else {
                    saw_sep = true;
                }
            }
            if let Some(bi) = sep_end {
                let payload = after_kw[bi..].trim_end();
                if !payload.is_empty() {
                    return Some(payload.to_string());
                }
            }
        }
    }
    None
}

/// Translate Ukrainian sentence into English command words plus a reverse map
/// `{transliterated_latin -> original_ukrainian_word}`.
pub fn translate_map(text: &str) -> (String, HashMap<String, String>) {
    let mut back = HashMap::new();
    if !has_cyrillic(text) {
        return (text.to_string(), back);
    }
    if let Some(payload) = match_type_prefix(text) {
        return (format!("type {payload}"), back);
    }

    // Build phrase patterns sorted by word count descending
    let mut keys: Vec<(Vec<&str>, &str)> = PHRASES
        .iter()
        .map(|(k, v)| (k.split_whitespace().collect::<Vec<_>>(), *v))
        .collect();
    keys.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let words = extract_words(text);
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let mut matched = false;
        for (pat_words, eng) in &keys {
            let n = pat_words.len();
            if i + n <= words.len()
                && words[i..i + n]
                    .iter()
                    .zip(pat_words.iter())
                    .all(|(a, b)| a == b)
            {
                out.push((*eng).to_string());
                i += n;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        let w = &words[i];
        if let Some(mut val) = number_word(w) {
            if let Some(nxt) = words.get(i + 1) {
                if val >= 20 && val % 10 == 0 {
                    if let Some(nv) = number_word(nxt) {
                        if nv < 10 {
                            val += nv;
                            i += 1;
                        }
                    }
                }
            }
            out.push(val.to_string());
        } else if has_cyrillic(w) {
            let mut latin = String::new();
            for ch in w.chars() {
                if let Some(rep) = translit_char(ch) {
                    latin.push_str(rep);
                } else {
                    latin.push(ch);
                }
            }
            back.insert(latin.clone(), w.clone());
            out.push(latin);
        } else {
            out.push(w.clone());
        }
        i += 1;
    }
    (out.join(" "), back)
}

#[cfg(test)]
pub fn translate(text: &str) -> String {
    translate_map(text).0
}

/// Restore transliterated tokens in a query/reminder/label back to the original Ukrainian words.
pub fn restore(value: &str, back: &HashMap<String, String>) -> String {
    value
        .split_whitespace()
        .map(|w| back.get(w).map(String::as_str).unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uk_translate_basics() {
        assert_eq!(translate("Open Chrome"), "Open Chrome");
        assert_eq!(translate("Відкрий Хром."), "open chrome");
        assert_eq!(translate("відкрий телеграм"), "open telegram");
        assert_eq!(translate("сімдесят п'ять"), "75");
        assert_eq!(translate("Гучність шістдесят"), "volume 60");
        assert_eq!(
            translate("Надрукуй Привіт, світе!"),
            "type Привіт, світе!"
        );
    }

    #[test]
    fn test_uk_back_map_restores_query() {
        let (eng, back) = translate_map("Знайди котиків на ютубі");
        assert_eq!(eng, "search for kotykiv on youtube");
        assert_eq!(restore("kotykiv", &back), "котиків");
    }
}
