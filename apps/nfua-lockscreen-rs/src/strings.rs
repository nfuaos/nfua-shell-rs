//! Lock screen texts the shared catalog does not have, in Ukrainian.
//!
//! For `uk` the table below comes first; every other locale goes through the shared catalog
//! (English when it has no entry).

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    ("Couldn't sleep.", "Не вдалося перевести ПК у сон."),
    ("Couldn't shut down.", "Не вдалося вимкнути ПК."),
    ("Couldn't restart.", "Не вдалося перезапустити ПК."),
    ("The system did not answer.", "Система не відповіла."),
    ("The PC is still running.", "ПК досі працює."),
];

/// Translate `en` for `locale`.
pub fn tr_locale(locale: &str, en: &'static str) -> &'static str {
    if i18n::resolve_locale(locale).code == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    i18n::tr_locale(locale, en)
}

/// Translate `en` for the active locale.
pub fn tr(en: &'static str) -> &'static str {
    tr_locale(i18n::current_locale(), en)
}

/// The lock screen has its own words for a failed power action only in these languages; the
/// rest get "<action>: Failed" from the shared catalog.
pub fn has_power_texts(locale: &str) -> bool {
    matches!(i18n::resolve_locale(locale).code, "en" | "uk")
}

/// The power action's failure heading (`what` is the English menu label).
pub fn power_failed_head(what: &str) -> &'static str {
    match what {
        "Sleep" => "Couldn't sleep.",
        "Restart" => "Couldn't restart.",
        _ => "Couldn't shut down.",
    }
}

/// Label of the tile that opens the sign-in screen for another account.
pub fn other_user_label(locale: &str) -> &'static str {
    if i18n::resolve_locale(locale).code == "en" {
        "Other user"
    } else {
        i18n::tr_locale(locale, "Switch user")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_string_has_a_real_ukrainian_text() {
        let mut seen = std::collections::HashSet::new();
        for (en, uk) in UK {
            assert!(seen.insert(*en), "duplicate {en}");
            assert_ne!(en, uk, "{en} is not translated");
            // Letters that exist in Russian but never in Ukrainian.
            assert!(!uk.chars().any(|c| "ыэёъЫЭЁЪ".contains(c)), "{uk}");
        }
        for what in ["Sleep", "Shut down", "Restart"] {
            let head = power_failed_head(what);
            assert_ne!(tr_locale("uk", head), head);
        }
        assert_eq!(other_user_label("en"), "Other user");
        assert_ne!(other_user_label("uk"), "Switch user");
        assert!(has_power_texts("uk_UA.UTF-8") && has_power_texts("en") && !has_power_texts("de"));
    }

    /// The "Other user" tile (280 px, label elided to the tile width minus 80) and the note
    /// it can raise fit in English and Ukrainian at every scale, with and without large text.
    #[test]
    fn other_user_tile_and_its_note_fit_en_and_uk_at_every_scale() {
        use nfua_common_rs::text::{FontRole, TextEngine};
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no FreeType: skipped");
            return;
        };
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for boost in [1.0f32, 1.22] {
                for loc in ["en", "uk"] {
                    let label = other_user_label(loc);
                    let max_w = 280.0 * s - 80.0 * s;
                    let shown = crate::view::fit_label(&mut text, label, max_w, 15.0 * boost, s);
                    assert_eq!(shown, label, "{loc} @{s} x{boost}: tile label is elided");
                    let lw = text.measure_width(label, 15.0 * boost, s, FontRole::UiRegular);
                    assert!((70.0 * s).round() as i32 + lw <= (280.0 * s - 8.0 * s).round() as i32);

                    // The note box is sized to its text; it must stay on a 1024 px wide screen.
                    let note = i18n::tr_locale(loc, "Couldn't open the sign-in screen");
                    let nw = text.measure_width(note, 12.0 * boost, s, FontRole::UiRegular) as f32;
                    assert!(24.0 * s + nw + 16.0 * s <= 1024.0 * s, "{loc} @{s}: note too wide");
                }
            }
        }
    }

    #[test]
    fn every_tr_call_in_the_sources_is_in_the_table() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("tr(\"") {
                // `tr(` must not be the end of a longer name.
                let prev = rest[..i].chars().last();
                rest = &rest[i + 4..];
                if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let Some(end) = rest.find("\")") else { break };
                let lit = &rest[..end];
                let local = UK.iter().any(|(e, _)| *e == lit);
                if !lit.contains('\\') && !local && i18n::tr_dyn_locale("uk", lit) == lit {
                    missing.push(format!("{}: {lit}", e.file_name().to_string_lossy()));
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }
}
