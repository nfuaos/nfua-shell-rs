//! Member names: decoding old DOS code pages and checking names before they are written.

use crate::{Error, Result};

/// Code page 437 (Western DOS), bytes 0x80..=0xFF.
const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// Code page 866 (Cyrillic DOS, with the Ukrainian letters), bytes 0x80..=0xFF.
const CP866: &str = "АБВГДЕЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдежзийклмноп░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀рстуфхцчшщъыьэюяЁёЄєЇїЎў°∙·√№¤■\u{a0}";

/// A name with no encoding mark that is not UTF-8: CP437, or CP866 when it looks Cyrillic.
/// Latin words have a few accents between plain letters; Cyrillic ones have no plain letters.
pub fn decode_dos(bytes: &[u8]) -> String {
    let stem = &bytes[..bytes.iter().rposition(|&b| b == b'.').unwrap_or(bytes.len())];
    let high = stem.iter().filter(|b| **b >= 0x80).count();
    let plain = stem.iter().filter(|b| b.is_ascii_alphabetic()).count();
    let page = if high > plain { CP866 } else { CP437 };
    let table: Vec<char> = page.chars().collect();
    bytes
        .iter()
        .map(|&b| if b < 0x80 { b as char } else { table.get(usize::from(b - 0x80)).copied().unwrap_or('_') })
        .collect()
}

/// Decode a stored name. `unicode` is the body of an Info-ZIP unicode path field (0x7075).
pub fn decode(raw: &[u8], utf8_flag: bool, unicode: Option<&[u8]>) -> String {
    if utf8_flag {
        return String::from_utf8_lossy(raw).into_owned();
    }
    if let Some(u) = unicode {
        // Version 1, CRC32 of the plain name, then the UTF-8 name; ignored when stale.
        if u.len() > 5 && u[0] == 1 && u32::from_le_bytes([u[1], u[2], u[3], u[4]]) == crc32fast::hash(raw) {
            if let Ok(s) = std::str::from_utf8(&u[5..]) {
                return s.to_string();
            }
        }
    }
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => decode_dos(raw),
    }
}

/// A name may be written when it is relative, `/`-separated, without `..` and without NUL.
pub fn check(name: &str) -> Result<()> {
    let refuse = |why: &str| Err(Error::Refused(format!("the name \"{}\" cannot be stored: {why}", name.escape_debug())));
    if name.is_empty() || name == "/" {
        return refuse("it is empty");
    }
    if name.starts_with('/') {
        return refuse("it is an absolute path");
    }
    if name.contains('\0') {
        return refuse("it holds a NUL byte");
    }
    if name.split('/').any(|seg| seg == "..") {
        return refuse("it climbs out with \"..\"");
    }
    if name.len() > 0xfff0 {
        return refuse("it is too long");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_names_pick_the_page() {
        // "Звіт.txt" in CP866 (і is not in CP866, so use "Звет").
        let cyr = [0x87, 0xa2, 0xa5, 0xe2, b'.', b't', b'x', b't'];
        assert_eq!(decode_dos(&cyr), "Звет.txt");
        let ukr = [0xf4, 0xa6, 0xa0, 0xaa];
        assert_eq!(decode_dos(&ukr), "Їжак");
        // "Café.txt" in CP437.
        let lat = [b'C', b'a', b'f', 0x82, b'.', b't', b'x', b't'];
        assert_eq!(decode_dos(&lat), "Café.txt");
    }

    #[test]
    fn unicode_field_wins_when_fresh() {
        let raw = b"old name";
        let mut field = vec![1];
        field.extend_from_slice(&crc32fast::hash(raw).to_le_bytes());
        field.extend_from_slice("їжак".as_bytes());
        assert_eq!(decode(raw, false, Some(&field)), "їжак");
        field[1] ^= 1;
        assert_eq!(decode(raw, false, Some(&field)), "old name");
        assert_eq!(decode("ґанок".as_bytes(), true, None), "ґанок");
    }

    #[test]
    fn names_are_checked() {
        assert!(check("a/b.txt").is_ok());
        assert!(check("dir/").is_ok());
        assert!(check("..a/b..").is_ok());
        for bad in ["", "/etc/passwd", "a/../b", "..", "a\0b", "../x"] {
            assert!(matches!(check(bad), Err(Error::Refused(_))), "{bad:?}");
        }
    }
}
