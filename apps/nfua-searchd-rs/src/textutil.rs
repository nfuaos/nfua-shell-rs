//! Text normalization, word tokenization, wrong-layout variants (US <-> Ukrainian),
//! Cyrillic transliteration, Damerau-Levenshtein typo tolerance, and match quality scoring.
//!
//! Mirrors `nfua-search/textutil.py` with full UTF-8 / Cyrillic support (preserving distinct
//! Ukrainian/Cyrillic letters like `й`/`и`, `ї`/`і`, `є`, `ґ`).

/// Match quality tiers (higher = better).
pub const EXACT: u8 = 7;
pub const STARTS: u8 = 6;
pub const WORDS_ORDER: u8 = 5;
pub const WORDS_ANY: u8 = 4;
pub const ACRONYM: u8 = 3;
pub const INFIX: u8 = 2;
pub const NONE: u8 = 0;

/// Fold UTF-8 text to lowercase and strip common Latin diacritics while preserving
/// distinct Ukrainian characters (`й`, `ї`, `і`, `є`, `ґ`).
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
            continue;
        }
        for lc in ch.to_lowercase() {
            out.push(strip_latin_diacritic(lc));
        }
    }
    out
}

fn strip_latin_diacritic(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

/// Split a filename or title into lowercase search tokens, breaking on punctuation,
/// underscores, camelCase transitions, and letter<->digit boundaries.
/// Example: `"MyHoliday_IMG2024.final.JPG"` -> `["my", "holiday", "img", "2024", "final", "jpg"]`.
pub fn split_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev: Option<char> = None;

    for ch in name.chars() {
        let is_alnum = ch.is_alphanumeric();
        if !is_alnum {
            if !cur.is_empty() {
                words.push(fold(&cur));
                cur.clear();
            }
            prev = None;
            continue;
        }
        if let Some(p) = prev {
            let camel = p.is_lowercase() && ch.is_uppercase();
            let alpha_digit = (p.is_alphabetic() && ch.is_numeric())
                || (p.is_numeric() && ch.is_alphabetic());
            if (camel || alpha_digit) && !cur.is_empty() {
                words.push(fold(&cur));
                cur.clear();
            }
        }
        cur.push(ch);
        prev = Some(ch);
    }
    if !cur.is_empty() {
        words.push(fold(&cur));
    }
    words
}

/// Produce all indexed tokens for a filename: split words plus joined camelCase runs
/// (e.g., `"MyHoliday"` yields `["my", "holiday", "myholiday"]`).
pub fn name_tokens(name: &str) -> Vec<String> {
    let mut words = split_words(name);
    // Detect joined alphabetic runs if camelCase occurred.
    let mut run = String::new();
    let mut had_camel = false;
    let mut prev: Option<char> = None;
    let mut extra = Vec::new();
    for ch in name.chars() {
        if ch.is_alphabetic() {
            if let Some(p) = prev {
                if p.is_lowercase() && ch.is_uppercase() {
                    had_camel = true;
                }
            }
            run.push(ch);
            prev = Some(ch);
        } else {
            if had_camel && run.chars().count() >= 2 {
                let f = fold(&run);
                if !words.contains(&f) && !extra.contains(&f) {
                    extra.push(f);
                }
            }
            run.clear();
            had_camel = false;
            prev = None;
        }
    }
    if had_camel && run.chars().count() >= 2 {
        let f = fold(&run);
        if !words.contains(&f) && !extra.contains(&f) {
            extra.push(f);
        }
    }
    words.extend(extra);
    words
}

/// Tokenize a typed query (breaks on punctuation & letter<->digit boundaries, no camelCase split).
pub fn query_words(q: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev: Option<char> = None;

    for ch in q.chars() {
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(fold(&cur));
                cur.clear();
            }
            prev = None;
            continue;
        }
        if let Some(p) = prev {
            let alpha_digit = (p.is_alphabetic() && ch.is_numeric())
                || (p.is_numeric() && ch.is_alphabetic());
            if alpha_digit && !cur.is_empty() {
                words.push(fold(&cur));
                cur.clear();
            }
        }
        cur.push(ch);
        prev = Some(ch);
    }
    if !cur.is_empty() {
        words.push(fold(&cur));
    }
    words
}

const EN_KEYS: &str = "`qwertyuiop[]asdfghjkl;'zxcvbnm,./";
const UA_KEYS: &str = "'йцукенгшщзхїфівапролджєячсмитьбю.";

fn map_layout(s: &str, from: &str, to: &str) -> String {
    let from_chars: Vec<char> = from.chars().collect();
    let to_chars: Vec<char> = to.chars().collect();
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == 'ґ' && from == UA_KEYS {
            out.push('\\');
            continue;
        }
        if let Some(idx) = from_chars.iter().position(|&c| c == ch) {
            if let Some(&mapped) = to_chars.get(idx) {
                out.push(mapped);
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn is_cyrillic(c: char) -> bool {
    matches!(c, 'а'..='я' | 'і' | 'ї' | 'є' | 'ґ')
}

/// Generate wrong-keyboard-layout variants (US <-> Ukrainian) for single-script queries.
pub fn layout_variants(q: &str) -> Vec<String> {
    let lower = q.to_lowercase();
    let has_lat = lower.chars().any(|c| c.is_ascii_lowercase());
    let has_cyr = lower.chars().any(is_cyrillic);
    let mut out = Vec::new();
    if has_cyr && !has_lat {
        // Try mapping Ukrainian keys back to US QWERTY.
        let mut en = String::with_capacity(lower.len());
        let en_chars: Vec<char> = EN_KEYS.chars().collect();
        let ua_chars: Vec<char> = UA_KEYS.chars().collect();
        for ch in lower.chars() {
            if ch == 'ґ' {
                en.push('\\');
            } else if ch != '\'' && ch != '.' {
                let mapped = ua_chars
                    .iter()
                    .position(|&c| c == ch)
                    .and_then(|i| en_chars.get(i).copied());
                en.push(mapped.unwrap_or(ch));
            } else {
                en.push(ch);
            }
        }
        if en != lower {
            out.push(en);
        }
    } else if has_lat && !has_cyr {
        let ua = map_layout(&lower, EN_KEYS, UA_KEYS);
        if ua != lower {
            out.push(ua);
        }
    }
    out
}

/// Cyrillic -> Latin transliteration (Ukrainian national system).
pub fn translit(s: &str) -> String {
    let folded = fold(s);
    let mut out = String::with_capacity(folded.len());
    for ch in folded.chars() {
        match ch {
            'а' => out.push('a'),
            'б' => out.push('b'),
            'в' => out.push('v'),
            'г' => out.push('h'),
            'ґ' => out.push('g'),
            'д' => out.push('d'),
            'е' => out.push('e'),
            'є' => out.push_str("ye"),
            'ж' => out.push_str("zh"),
            'з' => out.push('z'),
            'и' | 'й' => out.push('y'),
            'і' => out.push('i'),
            'ї' => out.push_str("yi"),
            'к' => out.push('k'),
            'л' => out.push('l'),
            'м' => out.push('m'),
            'н' => out.push('n'),
            'о' => out.push('o'),
            'п' => out.push('p'),
            'р' => out.push('r'),
            'с' => out.push('s'),
            'т' => out.push('t'),
            'у' => out.push('u'),
            'ф' => out.push('f'),
            'х' => out.push_str("kh"),
            'ц' => out.push_str("ts"),
            'ч' => out.push_str("ch"),
            'ш' => out.push_str("sh"),
            'щ' => out.push_str("shch"),
            'ю' => out.push_str("yu"),
            'я' => out.push_str("ya"),
            'ь' | '\'' | 'ʼ' => {}
            other => out.push(other),
        }
    }
    out
}

/// Bounded Damerau-Levenshtein edit distance (adjacent swaps count as 1).
pub fn edit_distance(a: &str, b: &str, limit: usize) -> usize {
    if a == b {
        return 0;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (ac, bc) = if ac.len() > bc.len() {
        (bc, ac)
    } else {
        (ac, bc)
    };
    let la = ac.len();
    let lb = bc.len();
    if lb - la > limit {
        return limit + 1;
    }
    let mut prev2: Option<Vec<usize>> = None;
    let mut prev: Vec<usize> = (0..=lb).collect();
    for i in 1..=la {
        let mut cur = vec![0usize; lb + 1];
        cur[0] = i;
        let ca = ac[i - 1];
        let mut best = i;
        for j in 1..=lb {
            let cb = bc[j - 1];
            let cost = usize::from(ca != cb);
            let mut v = (prev[j - 1] + cost).min(prev[j] + 1).min(cur[j - 1] + 1);
            if let Some(ref p2) = prev2 {
                if i > 1 && j > 1 && ca == bc[j - 2] && ac[i - 2] == cb {
                    v = v.min(p2[j - 2] + 1);
                }
            }
            cur[j] = v;
            if v < best {
                best = v;
            }
        }
        if best > limit {
            return limit + 1;
        }
        prev2 = Some(prev);
        prev = cur;
    }
    if prev[lb] <= limit {
        prev[lb]
    } else {
        limit + 1
    }
}

pub fn typo_limit(word: &str) -> usize {
    let n = word.chars().count();
    if n < 4 {
        0
    } else if n < 8 {
        1
    } else {
        2
    }
}

/// Evaluate how well a folded query + query words match a candidate name.
pub fn match_quality(qfold: &str, qwords: &[String], name: &str, pre_words: Option<&[String]>) -> u8 {
    if qfold.is_empty() {
        return NONE;
    }
    let nf = fold(name);
    if nf == qfold {
        return EXACT;
    }
    if let Some(dot) = nf.rfind('.') {
        if dot > 0 && &nf[..dot] == qfold {
            return EXACT;
        }
    }
    if nf.starts_with(qfold) {
        return STARTS;
    }
    let owned_words;
    let words: &[String] = match pre_words {
        Some(w) => w,
        None => {
            owned_words = split_words(name);
            &owned_words
        }
    };

    if !qwords.is_empty() {
        let mut pos = 0usize;
        let mut in_order = true;
        let mut ok = true;
        let mut used = vec![false; words.len()];
        for qw in qwords {
            let mut hit: Option<usize> = None;
            for (i, w) in words.iter().enumerate() {
                if !used[i] && w.starts_with(qw.as_str()) {
                    hit = Some(i);
                    if i >= pos {
                        break;
                    }
                }
            }
            match hit {
                None => {
                    ok = false;
                    break;
                }
                Some(h) => {
                    used[h] = true;
                    if h < pos {
                        in_order = false;
                    } else {
                        pos = h + 1;
                    }
                }
            }
        }
        if ok {
            return if in_order { WORDS_ORDER } else { WORDS_ANY };
        }
    }

    let qlen = qfold.chars().count();
    if qwords.len() == 1 && (2..=6).contains(&qlen) && words.len() >= qlen {
        let acro: String = words
            .iter()
            .filter_map(|w| w.chars().next())
            .collect();
        if acro.starts_with(qfold) {
            return ACRONYM;
        }
    }

    let is_infix = if !qwords.is_empty() {
        let mut ok = true;
        for (idx, qw) in qwords.iter().enumerate() {
            if qwords[..idx].contains(qw) {
                continue;
            }
            let need = qwords.iter().filter(|x| *x == qw).count();
            if nf.matches(qw.as_str()).count() < need {
                ok = false;
                break;
            }
        }
        ok
    } else {
        nf.contains(qfold)
    };
    if is_infix {
        return INFIX;
    }
    NONE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fold_and_cyrillic_preservation() {
        assert_eq!(fold("Café"), "cafe");
        assert_eq!(fold("Привіт Їжак"), "привіт їжак");
        assert_ne!(fold("і"), fold("ї"));
        assert_ne!(fold("и"), fold("й"));
    }

    #[test]
    fn test_split_words_and_name_tokens() {
        assert_eq!(
            split_words("MyHoliday_IMG2024.final.JPG"),
            vec!["my", "holiday", "img", "2024", "final", "jpg"]
        );
        let toks = name_tokens("MyHoliday.txt");
        assert!(toks.contains(&"myholiday".to_string()));
        assert!(toks.contains(&"holiday".to_string()));
    }

    #[test]
    fn test_layout_variants_and_translit() {
        let v = layout_variants("ghbdsn");
        assert!(v.contains(&"привіт".to_string()));
        let back = layout_variants("іефке");
        assert!(back.contains(&"start".to_string()));
        // Ukrainian layout only: exactly one variant per Latin query.
        assert_eq!(layout_variants("ghbdsn").len(), 1);
        assert_eq!(translit("Привіт"), "pryvit");
    }

    #[test]
    fn test_match_quality_and_edit_distance() {
        assert_eq!(match_quality("report", &["report".into()], "report.pdf", None), EXACT);
        assert_eq!(match_quality("rep", &["rep".into()], "report.pdf", None), STARTS);
        assert_eq!(
            match_quality("vsc", &["vsc".into()], "Visual Studio Code", None),
            ACRONYM
        );
        assert_eq!(edit_distance("report", "reprot", 1), 1);
        assert_eq!(edit_distance("report", "xxxxxx", 2), 3);
    }

    #[test]
    fn test_match_quality_tracks_consumed_word_indices() {
        // Repeated query token ["2", "2"] (from "2+2") must NOT reuse the single "2" in "Dota 2" or "CS2"!
        let qwords = query_words("2+2");
        assert_eq!(qwords, vec!["2", "2"]);
        assert_eq!(match_quality("2+2", &qwords, "Dota 2", None), NONE);
        assert_eq!(match_quality("2+2", &qwords, "CS2", None), NONE);
        assert_eq!(match_quality("2+2", &qwords, "Counter-Strike 2", None), NONE);
        // Distinct occurrences still match cleanly
        assert_eq!(
            match_quality("2 2", &qwords, "Part 2 Chapter 2", None),
            WORDS_ORDER
        );
    }
}
