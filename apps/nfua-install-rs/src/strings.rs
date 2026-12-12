//! App Installer texts the shared catalog does not have, in Ukrainian: the parallel download
//! line and a few progress words.
//!
//! For `uk` the table below comes first; every other locale goes through the shared catalog
//! (English when it has no entry). Templates keep their `{name}` placeholders.

use std::borrow::Cow;

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    ("Confirm cancel?", "Підтвердити скасування?"),
    (
        "Click Confirm cancel? again to stop this operation.",
        "Натисніть «Підтвердити скасування?» ще раз, щоб зупинити цю операцію.",
    ),
    (
        "Wait for the current operation to finish, or click Cancel.",
        "Дочекайтеся завершення поточної операції або натисніть «Скасувати».",
    ),
    ("Back to top", "Нагору"),
    (
        "Downloading {files_done} of {files_total} · {done} of {total} MB · {rate} MB/s",
        "Завантаження {files_done} з {files_total} · {done} з {total} МБ · {rate} МБ/с",
    ),
    (" · {eta} s left", " · ще {eta} с"),
];

/// Translate `en` for `locale`.
pub fn tr_dyn_locale<'a>(locale: &str, en: &'a str) -> Cow<'a, str> {
    if i18n::resolve_locale(locale).code == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return Cow::Borrowed(uk);
        }
    }
    i18n::tr_dyn_locale(locale, en)
}

/// Translate `en` for the active locale.
pub fn tr_dyn(en: &str) -> Cow<'_, str> {
    tr_dyn_locale(i18n::current_locale(), en)
}

/// Translate a static `en` for the active locale.
pub fn tr(en: &'static str) -> &'static str {
    if i18n::current_locale() == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    i18n::tr(en)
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
            let holes = |s: &str| s.matches('{').count();
            assert_eq!(holes(en), holes(uk), "placeholders differ: {uk}");
            for ph in ["{files_done}", "{files_total}", "{done}", "{total}", "{rate}", "{eta}"] {
                assert_eq!(en.contains(ph), uk.contains(ph), "{ph} in {uk}");
            }
        }
        assert_eq!(tr_dyn_locale("uk_UA.UTF-8", "Back to top"), "Нагору");
        assert_eq!(tr_dyn_locale("en", "Back to top"), "Back to top");
    }

    /// The download line under the progress bar (560 px dialog, 20 px padding, the percentage on
    /// the right) shows in full in English and Ukrainian at every scale, even for a 10 GB run.
    #[test]
    fn download_line_fits_the_progress_dialog_at_every_scale() {
        use crate::deb::TransferInfo;
        use crate::ui::pt;
        use nfua_common_rs::text::{FontRole, TextEngine};
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no fonts available: skipped");
            return;
        };
        let t = TransferInfo {
            done: 9_999_900_000,
            total: 9_999_900_000,
            rate: 999_900_000,
            eta: Some(9999),
            files_done: 9999,
            files_total: 9999,
            workers: 8,
        };
        for sc in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let s = |v: i32| ((v as f32) * sc).round() as i32;
            let bar_w = s(560) - s(20) * 2;
            let pct_w = text.measure_width("100%", pt(9.0), sc, FontRole::UiBold) + s(10);
            for loc in ["en", "uk"] {
                let line = t.status_for(loc);
                let w = text.measure_width(&line, pt(9.5), sc, FontRole::UiRegular);
                assert!(w <= bar_w - pct_w, "{loc} @{sc}: {line:?} is {w} px, room {}", bar_w - pct_w);
            }
            // Buttons are sized to their label (as `calc_button_width`): [Details] on the left,
            // [Close] and [Confirm cancel?] on the right all fit side by side.
            for loc in ["en", "uk"] {
                let mut btn = |en: &str, min: i32| {
                    (text.measure_width(&tr_dyn_locale(loc, en), pt(9.0), sc, FontRole::UiBold) + s(26)).max(s(min))
                };
                let row = btn("Hide details", 96) + s(10) + btn("Close", 92) + s(10) + btn("Confirm cancel?", 96);
                assert!(row <= bar_w, "{loc} @{sc}: buttons need {row} px, dialog has {bar_w}");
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
                if !lit.contains('\\') && tr_dyn_locale("uk", lit) == lit {
                    missing.push(format!("{}: {lit}", e.file_name().to_string_lossy()));
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }
}
