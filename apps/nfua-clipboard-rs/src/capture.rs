//! Records what another application put on `CLIPBOARD`, and stands in for it after it went away.
//!
//! Everything is read while the source is alive and goes to the history store on disk. Nothing
//! stays in memory until the source lets go of the clipboard; then the newest item is offered
//! again with the bytes the source provided.

use std::path::Path;
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::format_gnome_copied_files;
use x11rb::protocol::xproto::Atom;
use x11rb::rust_connection::RustConnection;

use crate::selection::{
    build_offers, decode_text, uris_from_gnome, ReadLimits, ReadOutcome, Selection, M_GNOME,
    M_HTML, M_KDE_CUT, M_TEXT, M_URIS,
};
use crate::store::{parse_file_urls, Captured, ClipStore, ItemKind, IMAGE_CAP, TEXT_CAP};

/// Marks password managers set on what they copy, read for their value: empty, `secret`, `1`,
/// `true`, or a refused/unanswered answer means the copy is never recorded.
const SECRET_HINTS: [&str; 5] = [
    "x-kde-passwordManagerHint",
    "application/x-kde-passwordManagerHint",
    "application/x-password",
    "x-gnome-passwordManagerHint",
    "application/x-copyq-hidden",
];
/// Marks that count by being offered at all, whatever their bytes say (the `org.nspasteboard`
/// convention leaves the value empty or arbitrary): concealed (a secret) and transient (gone
/// in a moment, not worth a history entry).
const PRESENCE_HINTS: [&str; 3] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
    "application/x-nfua-concealed",
];
const TEXT_SOURCES: [&str; 5] = [
    "UTF8_STRING",
    "text/plain;charset=utf-8",
    "text/plain",
    "STRING",
    "TEXT",
];
/// Picture formats, best first.
const IMAGE_SOURCES: [&str; 4] = ["image/png", "image/webp", "image/jpeg", "image/bmp"];
/// A picture next to text (spreadsheet cells) is kept only when it is small.
const TEXT_IMAGE_CAP: usize = 4 << 20;
/// Further formats of a picture that is already safe get this much time together.
const EXTRA_IMAGE_MS: u64 = 500;

const SHORT: ReadLimits = limits(500, 2000, TEXT_CAP);
const IMAGE: ReadLimits = limits(2500, 8000, IMAGE_CAP);
/// Overall deadline for reading text / metadata formats during one clipboard capture.
pub const COPY_TEXT_DEADLINE: Duration = Duration::from_secs(3);
/// Overall deadline for reading image formats during one clipboard capture.
pub const COPY_IMAGE_DEADLINE: Duration = Duration::from_secs(10);

const fn limits(first_ms: u64, total_ms: u64, cap: usize) -> ReadLimits {
    ReadLimits {
        first: Duration::from_millis(first_ms),
        stall: Duration::from_millis(1500),
        total: Duration::from_millis(total_ms),
        cap,
    }
}

pub fn clamp_limits(lim: ReadLimits, deadline: Instant, now: Instant) -> Option<ReadLimits> {
    let left = deadline.saturating_duration_since(now);
    if left.is_zero() {
        return None;
    }
    Some(ReadLimits {
        first: lim.first.min(left),
        stall: lim.stall.min(left),
        total: lim.total.min(left),
        cap: lim.cap,
    })
}

pub fn is_secret_value(raw: &[u8]) -> bool {
    let trimmed = String::from_utf8_lossy(raw)
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
        .to_string();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("secret")
        || trimmed == "1"
        || trimmed.eq_ignore_ascii_case("true")
}

/// Evaluate the outcome of reading an advertised secret-hint atom.
/// Returns `true` when the clipboard item must be treated as secret and skipped.
pub(crate) fn secret_hint_blocks(outcome: &ReadOutcome, legacy: bool) -> bool {
    match outcome {
        ReadOutcome::Data(v) => is_secret_value(v),
        // When TARGETS explicitly advertised the secret hint (`!legacy`), a Refused response
        // MUST fail closed (treat as secret). Only legacy clients without TARGETS may refuse.
        ReadOutcome::Refused => !legacy,
        _ => true,
    }
}

/// Evaluate a presence marker. With TARGETS the marker was advertised, so any answer counts;
/// without TARGETS (`legacy`) only a refusal proves it absent.
pub(crate) fn presence_hint_blocks(outcome: &ReadOutcome, legacy: bool) -> bool {
    !(legacy && *outcome == ReadOutcome::Refused)
}

/// Read the current clipboard. `cancelled` is asked between reads: a newer copy makes this one
/// pointless. `None` = nothing to record (a secret, a marked or empty copy, or a failed read).
pub fn capture(
    conn: &RustConnection,
    clip: &mut Selection,
    cancelled: &dyn Fn() -> bool,
) -> Option<Captured> {
    let copy_start = Instant::now();
    let text_deadline = copy_start + COPY_TEXT_DEADLINE;
    let image_deadline = copy_start + COPY_IMAGE_DEADLINE;

    let targets_atom = clip.atom(conn, "TARGETS");
    let tlim = clamp_limits(ReadLimits::new(1000, 1500, 1 << 20), text_deadline, Instant::now())?;
    let targets: Vec<Atom> = match clip.read(conn, targets_atom, tlim) {
        ReadOutcome::Data(b) => b
            .as_chunks::<4>().0
            .iter()
            .map(|c| u32::from_ne_bytes(*c))
            .collect(),
        // Very old clients know no TARGETS: they are asked directly below.
        ReadOutcome::Refused => Vec::new(),
        _ => return None,
    };
    let legacy = targets.is_empty();

    // Password managers and transient copies: cannot be turned off, and an unanswered hint
    // counts as a secret.
    for (name, by_value) in SECRET_HINTS
        .iter()
        .map(|n| (*n, true))
        .chain(PRESENCE_HINTS.iter().map(|n| (*n, false)))
    {
        if cancelled() {
            return None;
        }
        let hint = clip.atom(conn, name);
        if !legacy && !targets.contains(&hint) {
            continue;
        }
        // An advertised presence marker needs no read at all.
        if !by_value && !legacy {
            return None;
        }
        let slim = clamp_limits(ReadLimits::new(500, 1000, 4096), text_deadline, Instant::now())?;
        let outcome = clip.read(conn, hint, slim);
        let blocks = if by_value {
            secret_hint_blocks(&outcome, legacy)
        } else {
            presence_hint_blocks(&outcome, legacy)
        };
        if blocks {
            return None;
        }
    }

    let mut fetch = |name: &str, lim: ReadLimits, dl: Instant| -> ReadOutcome {
        if cancelled() {
            return ReadOutcome::Superseded;
        }
        let atom = clip.atom(conn, name);
        if !legacy && !targets.contains(&atom) {
            return ReadOutcome::Refused;
        }
        let Some(clamped) = clamp_limits(lim, dl, Instant::now()) else {
            return ReadOutcome::Timeout;
        };
        clip.read(conn, atom, clamped)
    };
    // `Superseded` ends the reading; what is complete by then is still worth keeping.
    let mut over = false;
    let mut take = |name: &str, lim: ReadLimits, dl: Instant| -> Option<Vec<u8>> {
        if over {
            return None;
        }
        let res = fetch(name, lim, dl);
        over = res == ReadOutcome::Superseded;
        res.data().filter(|d| !d.is_empty())
    };

    let mut extras: Vec<(String, Vec<u8>)> = Vec::new();
    let mut uris = None;
    let mut gnome = None;
    let mut kde = None;
    if !legacy {
        uris = take(M_URIS, SHORT, text_deadline);
        gnome = take(M_GNOME, SHORT, text_deadline);
        kde = take(M_KDE_CUT, SHORT, text_deadline);
    }
    if uris.is_none() {
        uris = gnome.as_deref().and_then(uris_from_gnome);
    }
    let is_files = uris.as_deref().and_then(parse_file_urls).is_some();
    let cut = gnome.as_deref().is_some_and(|g| g.starts_with(b"cut"))
        || kde.as_deref().is_some_and(|k| decode_text(k).trim() == "1");

    let mut text = None;
    for name in TEXT_SOURCES {
        text = take(name, SHORT, text_deadline);
        if text.is_some() {
            break;
        }
    }
    let html = if legacy { None } else { take(M_HTML, SHORT, text_deadline) };

    if let Some(list) = uris.as_ref().filter(|_| is_files) {
        for (mime, data) in [(M_KDE_CUT, kde), (M_GNOME, gnome), (M_TEXT, text), (M_HTML, html)] {
            if let Some(d) = data {
                extras.push((mime.to_string(), d));
            }
        }
        return Some(Captured::Files {
            uri_list: list.clone(),
            cut,
            extras,
        });
    }

    if let Some(d) = html {
        extras.push((M_HTML.to_string(), d));
    }
    if let Some(d) = uris {
        extras.push((M_URIS.to_string(), d));
    }

    if let Some(txt) = text.map(|t| decode_text(&t)).filter(|t| !t.trim().is_empty()) {
        if !legacy {
            let lim = ReadLimits::new(400, 1000, TEXT_IMAGE_CAP);
            if let Some((name, d)) = IMAGE_SOURCES
                .iter()
                .find_map(|n| take(n, lim, text_deadline).map(|d| (*n, d)))
            {
                extras.push((name.to_string(), d));
            }
        }
        return Some(Captured::Text { text: txt, extras });
    }
    if legacy {
        return None;
    }

    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    let mut room = IMAGE_CAP;
    let mut extra_until: Option<Instant> = None;
    for name in IMAGE_SOURCES {
        if room == 0 {
            break;
        }
        let eff_dl = extra_until.map_or(image_deadline, |u| u.min(image_deadline));
        let Some(lim) = clamp_limits(
            ReadLimits {
                cap: room,
                ..IMAGE
            },
            eff_dl,
            Instant::now(),
        ) else {
            break;
        };
        if let Some(d) = take(name, lim, eff_dl) {
            room = room.saturating_sub(d.len());
            images.push((name.to_string(), d));
            extra_until
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(EXTRA_IMAGE_MS));
        }
    }
    if images.is_empty() {
        return match extras.iter().find(|(m, _)| m == M_HTML) {
            // Rich content without any plain text.
            Some((_, h)) => {
                let plain = crate::store::strip_html_plain(&decode_text(h));
                Some(Captured::Text { text: plain, extras })
            }
            None => None,
        };
    }
    Some(Captured::Image { images, extras })
}

/// Put a history item on `CLIPBOARD`. `keep_cut` = exactly what the source offered, including a
/// pending cut; a paste picked from the history always copies.
pub fn offer_item(
    conn: &RustConnection,
    clip: &mut Selection,
    store: &ClipStore,
    idx: usize,
    plain: bool,
    keep_cut: bool,
    time: u32,
) -> bool {
    let Some(it) = store.items.get(idx) else {
        return false;
    };
    if plain {
        if let Some(txt) = store.read_plain_text(it) {
            return clip.own_text(conn, txt);
        }
    }
    let mut fmts = store.read_formats(it);
    if fmts.is_empty() {
        return false;
    }
    let is_files = it.kind == ItemKind::Files;
    let cut = it.cut && keep_cut;
    if is_files && it.cut && !keep_cut {
        fmts.retain(|(m, _)| m != M_GNOME && m != M_KDE_CUT);
        if let Some((_, u)) = fmts.iter().find(|(m, _)| m == M_URIS) {
            let g = format_gnome_copied_files(&String::from_utf8_lossy(u), false);
            fmts.push((M_GNOME.to_string(), g.into_bytes()));
        }
    }
    clip.own(conn, build_offers(fmts, is_files, cut), time)
}

/// `CLIPBOARD` has no owner any more: offer the newest item. `emptied` = the owner cleared it on
/// purpose instead of going away. After a finished move that must not bring the cut back.
pub fn take_over(
    conn: &RustConnection,
    clip: &mut Selection,
    store: &ClipStore,
    emptied: bool,
    time: u32,
) -> bool {
    let Some(it) = store.items.first() else {
        return false;
    };
    if emptied && it.cut && !it.files.iter().any(|f| Path::new(f).exists()) {
        return false;
    }
    // Never push aside an owner that appeared meanwhile (the server also checks `time`).
    if clip.current_owner(conn) != Some(x11rb::NONE) {
        return false;
    }
    offer_item(conn, clip, store, 0, false, true, time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_hint_values() {
        for v in [
            &b"secret"[..],
            b"SECRET",
            b" secret\n",
            b"secret\0",
            b"",
            b" \n\0",
            b"1",
            b"true",
            b"TRUE",
        ] {
            assert!(is_secret_value(v), "{v:?}");
        }
        for v in [&b"0"[..], b"false", b"public", b"not secret"] {
            assert!(!is_secret_value(v), "{v:?}");
        }
        // Fail closed when a secret-hint atom was advertised in TARGETS (`!legacy`) and Refused.
        assert!(secret_hint_blocks(&ReadOutcome::Refused, false));
        assert!(!secret_hint_blocks(&ReadOutcome::Refused, true));
        assert!(secret_hint_blocks(&ReadOutcome::Data(b"".to_vec()), false));
        assert!(secret_hint_blocks(&ReadOutcome::Data(b"1".to_vec()), false));
        assert!(secret_hint_blocks(&ReadOutcome::Data(b"true".to_vec()), false));
        assert!(!secret_hint_blocks(&ReadOutcome::Data(b"public".to_vec()), false));
        assert!(SECRET_HINTS.contains(&"application/x-password"));
        assert!(SECRET_HINTS.contains(&"x-gnome-passwordManagerHint"));
        assert!(SECRET_HINTS.contains(&"application/x-copyq-hidden"));
    }

    #[test]
    fn test_presence_markers_block_whatever_their_value() {
        for m in [
            "org.nspasteboard.ConcealedType",
            "org.nspasteboard.TransientType",
            "application/x-nfua-concealed",
        ] {
            assert!(PRESENCE_HINTS.contains(&m), "{m}");
            assert!(!SECRET_HINTS.contains(&m), "{m} is not read for a value");
        }
        // Advertised in TARGETS: any answer, even an innocent-looking value, blocks the copy.
        for outcome in [
            ReadOutcome::Data(b"public".to_vec()),
            ReadOutcome::Data(Vec::new()),
            ReadOutcome::Refused,
            ReadOutcome::Timeout,
        ] {
            assert!(presence_hint_blocks(&outcome, false), "{outcome:?}");
        }
        // Without TARGETS only a refusal proves the marker absent.
        assert!(!presence_hint_blocks(&ReadOutcome::Refused, true));
        assert!(presence_hint_blocks(&ReadOutcome::Data(b"x".to_vec()), true));
        assert!(presence_hint_blocks(&ReadOutcome::Timeout, true));
    }

    #[test]
    fn test_clamp_limits_enforces_overall_copy_deadlines() {
        let now = Instant::now();
        let expired = now - Duration::from_millis(1);
        assert!(clamp_limits(SHORT, expired, now).is_none());

        let rem = Duration::from_millis(450);
        let c = clamp_limits(IMAGE, now + rem, now).expect("remaining time");
        assert!(c.first <= rem);
        assert!(c.stall <= rem);
        assert!(c.total <= rem);
        assert_eq!(c.cap, IMAGE.cap);
        assert_eq!(COPY_TEXT_DEADLINE, Duration::from_secs(3));
        assert_eq!(COPY_IMAGE_DEADLINE, Duration::from_secs(10));
    }
}
