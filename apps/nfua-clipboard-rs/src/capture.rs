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
use crate::store::{parse_file_urls, ClipStore, ItemKind, IMAGE_CAP, TEXT_CAP};

/// Marks password managers set on what they copy. `secret` = never record.
const SECRET_HINTS: [&str; 2] = [
    "x-kde-passwordManagerHint",
    "application/x-kde-passwordManagerHint",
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

const fn limits(first_ms: u64, total_ms: u64, cap: usize) -> ReadLimits {
    ReadLimits {
        first: Duration::from_millis(first_ms),
        stall: Duration::from_millis(1500),
        total: Duration::from_millis(total_ms),
        cap,
    }
}

pub fn is_secret_value(raw: &[u8]) -> bool {
    String::from_utf8_lossy(raw)
        .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
        .eq_ignore_ascii_case("secret")
}

/// Read the current clipboard into the store. Returns true when an item was added or renewed.
pub fn capture(conn: &RustConnection, clip: &mut Selection, store: &mut ClipStore) -> bool {
    let targets_atom = clip.atom(conn, "TARGETS");
    let targets: Vec<Atom> = match clip.read(conn, targets_atom, ReadLimits::new(1000, 1500, 1 << 20)) {
        ReadOutcome::Data(b) => b
            .chunks_exact(4)
            .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
        // Very old clients know no TARGETS: they are asked directly below.
        ReadOutcome::Refused => Vec::new(),
        _ => return false,
    };
    let legacy = targets.is_empty();

    // Password managers: cannot be turned off, and an unanswered hint counts as a secret.
    for name in SECRET_HINTS {
        let hint = clip.atom(conn, name);
        if !legacy && !targets.contains(&hint) {
            continue;
        }
        match clip.read(conn, hint, ReadLimits::new(500, 1000, 4096)) {
            ReadOutcome::Data(v) if !is_secret_value(&v) => {}
            ReadOutcome::Refused => {}
            _ => return false,
        }
    }

    let mut fetch = |name: &str, lim: ReadLimits| -> ReadOutcome {
        let atom = clip.atom(conn, name);
        if !legacy && !targets.contains(&atom) {
            return ReadOutcome::Refused;
        }
        clip.read(conn, atom, lim)
    };
    // `Superseded` ends the reading; what is complete by then is still worth keeping.
    let mut over = false;
    let mut take = |name: &str, lim: ReadLimits| -> Option<Vec<u8>> {
        if over {
            return None;
        }
        let res = fetch(name, lim);
        over = res == ReadOutcome::Superseded;
        res.data().filter(|d| !d.is_empty())
    };

    let mut extras: Vec<(String, Vec<u8>)> = Vec::new();
    let mut uris = None;
    let mut gnome = None;
    let mut kde = None;
    if !legacy {
        uris = take(M_URIS, SHORT);
        gnome = take(M_GNOME, SHORT);
        kde = take(M_KDE_CUT, SHORT);
    }
    if uris.is_none() {
        uris = gnome.as_deref().and_then(uris_from_gnome);
    }
    let is_files = uris.as_deref().and_then(parse_file_urls).is_some();
    let cut = gnome.as_deref().is_some_and(|g| g.starts_with(b"cut"))
        || kde.as_deref().is_some_and(|k| decode_text(k).trim() == "1");

    let mut text = None;
    for name in TEXT_SOURCES {
        text = take(name, SHORT);
        if text.is_some() {
            break;
        }
    }
    let html = if legacy { None } else { take(M_HTML, SHORT) };

    if let Some(list) = uris.as_ref().filter(|_| is_files) {
        for (mime, data) in [(M_KDE_CUT, kde), (M_GNOME, gnome), (M_TEXT, text), (M_HTML, html)] {
            if let Some(d) = data {
                extras.push((mime.to_string(), d));
            }
        }
        return store.add_files(list, cut, extras);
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
                .find_map(|n| take(n, lim).map(|d| (*n, d)))
            {
                extras.push((name.to_string(), d));
            }
        }
        return store.add_text_with(&txt, extras);
    }
    if legacy {
        return false;
    }

    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    let mut room = IMAGE_CAP;
    let mut extra_until: Option<Instant> = None;
    for name in IMAGE_SOURCES {
        let lim = match extra_until {
            None => IMAGE,
            Some(until) => {
                let left = until.saturating_duration_since(Instant::now());
                ReadLimits { first: left, total: left, stall: left, cap: room }
            }
        };
        if lim.total.is_zero() || room == 0 {
            break;
        }
        if let Some(d) = take(name, lim) {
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
                store.add_text_with(&plain, extras)
            }
            None => false,
        };
    }
    store.add_image(images, extras)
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
        for v in [&b"secret"[..], b"SECRET", b" secret\n", b"secret\0"] {
            assert!(is_secret_value(v), "{v:?}");
        }
        for v in [&b""[..], b"0", b"public", b"not secret"] {
            assert!(!is_secret_value(v), "{v:?}");
        }
    }
}
