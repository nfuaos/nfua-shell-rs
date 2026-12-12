//! Sign-in name rules, display-name checks, group-name checks, and
//! Ukrainian/Cyrillic transliteration (1:1 parity with `nfua-accounts/names.py`).

pub const MAX_LEN: usize = 32;

use nfua_common_rs::i18n;

pub const RESERVED: &[&str] = &[
    "root",
    "daemon",
    "bin",
    "sys",
    "sync",
    "games",
    "man",
    "lp",
    "mail",
    "news",
    "uucp",
    "proxy",
    "www-data",
    "backup",
    "list",
    "irc",
    "gnats",
    "nobody",
    "systemd-network",
    "systemd-resolve",
    "messagebus",
    "syslog",
    "polkitd",
    "lightdm",
    "nfua-dm",
    "_nfua-dm",
    "sshd",
    "administrator",
    "guest",
    "admin",
    "sudo",
    "users",
    "adm",
    "shadow",
    "staff",
    "operator",
    "wheel",
    "empower",
];

fn ua_map(ch: char, word_start: bool) -> Option<&'static str> {
    if word_start {
        match ch {
            'є' => return Some("ye"),
            'ї' => return Some("yi"),
            'й' => return Some("y"),
            'ю' => return Some("yu"),
            'я' => return Some("ya"),
            _ => {}
        }
    }
    let mapped = match ch {
        'а' => "a",
        'б' => "b",
        'в' => "v",
        'г' => "h",
        'ґ' => "g",
        'д' => "d",
        'е' => "e",
        'є' => "ie",
        'ж' => "zh",
        'з' => "z",
        'и' => "y",
        'і' => "i",
        'ї' => "i",
        'й' => "i",
        'к' => "k",
        'л' => "l",
        'м' => "m",
        'н' => "n",
        'о' => "o",
        'п' => "p",
        'р' => "r",
        'с' => "s",
        'т' => "t",
        'у' => "u",
        'ф' => "f",
        'х' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' => "sh",
        'щ' => "shch",
        'ю' => "iu",
        'я' => "ia",
        'ь' | '\'' | '’' | 'ʼ' => "",
        _ => return None,
    };
    Some(mapped)
}

/// Ukrainian national transliteration (2010 table). Only the Ukrainian alphabet is mapped;
/// any other letter passes through and is then dropped by [`login_from`]'s ASCII filter.
pub fn transliterate(text: &str) -> String {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut prev_letter = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == 'з' && chars.get(i + 1) == Some(&'г') {
            out.push_str("zgh");
            prev_letter = true;
            i += 2;
            continue;
        }
        if let Some(rep) = ua_map(ch, !prev_letter) {
            out.push_str(rep);
            prev_letter = true;
        } else {
            out.push(ch);
            prev_letter = ch.is_alphabetic();
        }
        i += 1;
    }
    out
}

/// Check `^[a-z][a-z0-9_-]*$` matching adduser's default `NAME_REGEX`.
pub fn is_valid_unix_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Suggest a free sign-in name from the first word of a display name.
pub fn login_from(display: &str, taken: &[String]) -> String {
    let t = transliterate(display);
    let first = t.split_whitespace().next().unwrap_or("");
    let filtered: String = first
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect();
    let stripped = filtered.trim_start_matches(|c: char| !c.is_ascii_lowercase());
    let mut base: String = stripped.chars().take(MAX_LEN).collect();
    if base.is_empty() {
        base = "user".to_string();
    }
    if RESERVED.contains(&base.as_str()) {
        base.push('1');
        base.truncate(MAX_LEN);
    }
    let mut name = base.clone();
    let mut n = 2usize;
    while taken.iter().any(|x| x == &name) {
        let suffix = n.to_string();
        let keep = MAX_LEN.saturating_sub(suffix.len());
        name = format!("{}{}", &base[..base.len().min(keep)], suffix);
        n += 1;
    }
    name
}

/// Returns `None` when `name` is valid as a new sign-in name, else the plain reason.
pub fn problem(name: &str, taken: &[String], groups: &[String]) -> Option<String> {
    if name.is_empty() {
        return Some(i18n::tr("Type a sign-in name.").into());
    }
    if name.len() > MAX_LEN {
        return Some(if i18n::active_locale() == "en" {
            format!("A sign-in name can be at most {MAX_LEN} characters long.")
        } else {
            format!("{} ({MAX_LEN})", i18n::tr("Sign-in name"))
        });
    }
    if !is_valid_unix_name(name) {
        return Some(
            i18n::tr(
                "Use only small letters a-z, digits, - and _ in a sign-in name, starting with a letter (for example olena or anna_k).",
            )
            .into(),
        );
    }
    if RESERVED.contains(&name) {
        return Some(if i18n::active_locale() == "en" {
            format!("The name {name} is reserved for the system. Choose another one.")
        } else {
            format!("{name}: {}", i18n::tr("System"))
        });
    }
    if taken.iter().any(|x| x == name) {
        return Some(if i18n::active_locale() == "en" {
            format!("The account {name} already exists. Choose another name.")
        } else {
            format!("{name}: {}", i18n::tr("Type a sign-in name."))
        });
    }
    if groups.iter().any(|x| x == name) {
        return Some(if i18n::active_locale() == "en" {
            format!("A group called {name} already exists. Choose another name.")
        } else {
            format!("{name}: {}", i18n::tr("Type a sign-in name."))
        });
    }
    None
}

/// Returns `None` when `text` is valid as an account display name (GECOS full name).
pub fn display_problem(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return Some(i18n::tr("Type a name.").into());
    }
    if text.chars().count() > 100 {
        return Some(i18n::tr("The name is too long (at most 100 characters).").into());
    }
    if text
        .chars()
        .any(|c| matches!(c, ':' | ',' | '=' | '\n' | '\r' | '\t') || (c as u32) < 32)
    {
        return Some(i18n::tr("A name can't contain : , = or line breaks.").into());
    }
    None
}

/// Returns `None` when `name` is valid as a new group name.
pub fn group_problem(name: &str, taken_groups: &[String], _users: &[String]) -> Option<String> {
    if name.is_empty() {
        return Some(i18n::tr("Type a group name.").into());
    }
    if name.len() > MAX_LEN {
        return Some(if i18n::active_locale() == "en" {
            format!("A group name can be at most {MAX_LEN} characters long.")
        } else {
            format!("{} ({MAX_LEN})", i18n::tr("Group name"))
        });
    }
    if !is_valid_unix_name(name) {
        return Some(
            i18n::tr(
                "Use only small letters a-z, digits, - and _ in a group name, starting with a letter.",
            )
            .into(),
        );
    }
    if taken_groups.iter().any(|x| x == name) {
        return Some(if i18n::active_locale() == "en" {
            format!("The group {name} already exists.")
        } else {
            format!("{name}: {}", i18n::tr("Type a group name."))
        });
    }
    if RESERVED.contains(&name) {
        return Some(if i18n::active_locale() == "en" {
            format!("The name {name} is reserved for the system.")
        } else {
            format!("{name}: {}", i18n::tr("System"))
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transliterate_ukrainian() {
        assert_eq!(transliterate("Олена Петренко"), "olena petrenko");
        assert_eq!(transliterate("Згорани"), "zghorany");
        assert_eq!(transliterate("Євген Їжак Юрій Ярослав"), "yevhen yizhak yurii yaroslav");
        assert_eq!(login_from("Олена Петренко", &[]), "olena");
        assert_eq!(login_from("Олена", &["olena".into()]), "olena2");
        assert_eq!(login_from("Admin", &[]), "admin1");
    }

    #[test]
    fn test_only_the_ukrainian_alphabet_is_mapped() {
        for ch in ['\u{451}', '\u{44b}', '\u{44d}', '\u{44a}'] {
            assert_eq!(ua_map(ch, false), None, "{ch}");
            assert_eq!(ua_map(ch, true), None, "{ch}");
        }
        // Unmapped letters never leak into a sign-in name; an all-unmapped name falls back.
        assert_eq!(login_from("\u{44d}\u{44a}", &[]), "user");
        assert_eq!(login_from("", &[]), "user");
        assert_eq!(login_from("   ", &[]), "user");
        assert_eq!(login_from("Ґанна", &[]), "ganna");
    }

    #[test]
    fn test_login_from_never_panics_on_long_or_odd_input() {
        let long = "Я".repeat(10_000);
        let base = login_from(&long, &[]);
        assert_eq!(base.len(), MAX_LEN);
        let mut taken = vec![base.clone()];
        for _ in 0..12 {
            let next = login_from(&long, &taken);
            assert!(!taken.contains(&next));
            taken.push(next);
        }
        let name = login_from(&long, &taken);
        assert!(name.len() <= MAX_LEN, "{name}");
        assert!(is_valid_unix_name(&name), "{name}");
        assert!(!taken.contains(&name));
        let odd = login_from("\u{0}\u{202e}<script>/../..", &[]);
        assert!(is_valid_unix_name(&odd), "{odd}");
    }

    #[test]
    fn test_validation() {
        assert!(problem("alice", &[], &[]).is_none());
        assert!(problem("Alice", &[], &[]).is_some());
        assert!(problem("root", &[], &[]).is_some());
        assert!(problem("nfua-dm", &[], &[]).is_some());
        assert!(problem("_nfua-dm", &[], &[]).is_some());
        assert!(problem("alice", &["alice".into()], &[]).is_some());
        assert!(problem("devs", &[], &["devs".into()]).is_some());
        assert!(display_problem("Alice Smith").is_none());
        assert!(display_problem("Alice:Smith").is_some());
        assert!(group_problem("media_team", &[], &[]).is_none());
        assert!(group_problem("root", &[], &[]).is_some());
    }
}
