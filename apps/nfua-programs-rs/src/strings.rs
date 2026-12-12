//! Programs and Features texts the shared catalog does not have, in Ukrainian.
//!
//! For `uk` the table below comes first; every other locale goes through the shared catalog
//! (English when it has no entry).

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[("Removed old kernels", "Видалено старі ядра")];

/// Translate `en` for `locale`.
pub fn tr_locale(locale: &str, en: &'static str) -> &'static str {
    if i18n::resolve_locale(locale).code == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    i18n::tr_locale(locale, en)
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
    }

    /// The kernel history row in Installed Updates: its words and one kernel fit the default
    /// Name column (icon and padding taken off) at every scale, also bold when selected.
    #[test]
    fn kernel_history_row_fits_the_name_column() {
        use nfua_common_rs::text::{FontRole, TextEngine};
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts available: skipped");
            return;
        };
        let col = crate::ui::UPD_DEFAULT_WIDTHS[0];
        for sc in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let px = |v: i32| ((v as f32) * sc).round() as i32;
            let icon = px(20).max(16);
            let room = px(col) - px(12) - icon - px(8) - px(6);
            for loc in ["en", "uk"] {
                for role in [FontRole::UiRegular, FontRole::UiBold] {
                    let name = format!("{} (7.0.14-nfua2)", tr_locale(loc, "Removed old kernels"));
                    let w = text.measure_width(&name, 12.5, sc, role);
                    assert!(w <= room, "{loc} @{sc}: {name:?} is {w} px, column has {room}");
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
