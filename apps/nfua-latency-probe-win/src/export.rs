//! The 1200×630 proof card as a lossless PNG.

use std::path::PathBuf;
use std::ptr::null_mut;

use nfua_probe_core::card::{self, PALETTE};
use nfua_probe_core::summary::ProbeSummary;

use crate::ffi::*;
use crate::gdi::Surface;
use crate::pixels;

/// PNG bytes of the card at `s`, and the number of pixels outside the card palette.
pub fn card_png(sum: &ProbeSummary, s: f32, lang: &str) -> Result<(Vec<u8>, usize), String> {
    let (w, h) = card::card_size(s);
    let mut surf = Surface::new(w as i32, h as i32).ok_or("cannot create the card bitmap")?;
    card::render(&mut surf, s, sum, lang);
    let px = surf.pixels();
    let odd = pixels::off_palette(px, &PALETTE);
    Ok((pixels::encode_png(w, h, &pixels::to_rgba(px))?, odd))
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut p: *mut u16 = null_mut();
    // SAFETY: the returned string is freed with CoTaskMemFree.
    unsafe {
        let r = SHGetKnownFolderPath(id, 0, null_mut(), &mut p);
        if r < 0 || p.is_null() {
            if !p.is_null() {
                CoTaskMemFree(p.cast());
            }
            return None;
        }
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        CoTaskMemFree(p.cast());
        Some(PathBuf::from(s))
    }
}

/// `Pictures\NFUA Latency Probe`, else the Desktop, else the profile.
pub fn out_dir() -> PathBuf {
    let base = known_folder(&FOLDERID_PICTURES)
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Pictures")))
        .or_else(|| known_folder(&FOLDERID_DESKTOP))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("NFUA Latency Probe")
}

pub fn save(sum: &ProbeSummary, s: f32, lang: &str) -> Result<PathBuf, String> {
    let (png, _) = card_png(sum, s, lang)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let name = format!("nfua-latency-probe-{stamp}.png");
    let mut dir = out_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        dir = known_folder(&FOLDERID_DESKTOP).ok_or("no folder to save into")?;
    }
    let path = dir.join(name);
    std::fs::write(&path, png).map_err(|e| e.to_string())?;
    Ok(path)
}
