//! The real format of a file from its first bytes; the extension is only a hint.

use std::io::{self, Read};
use std::path::Path;

use crate::codec::{self, Codec};
use crate::ArchiveFormat;

/// Format from the leading bytes of a file (`head` should hold at least 512 + 6 bytes for tar).
pub fn sniff(head: &[u8]) -> Option<ArchiveFormat> {
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") || head.starts_with(b"PK\x07\x08") {
        return Some(ArchiveFormat::Zip);
    }
    if head.starts_with(&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c]) {
        return Some(ArchiveFormat::SevenZ);
    }
    if head.starts_with(b"Rar!\x1a\x07") {
        return Some(ArchiveFormat::Rar);
    }
    if is_tar_header(head) {
        return Some(ArchiveFormat::Tar);
    }
    Codec::from_magic(head).map(|c| match c {
        Codec::Gzip => ArchiveFormat::Gz,
        Codec::Zstd => ArchiveFormat::Zst,
        Codec::Xz => ArchiveFormat::Xz,
        Codec::Bz2 => ArchiveFormat::Bz2,
    })
}

/// A ustar / GNU tar header block (magic at 257, or a valid old-style checksum).
pub fn is_tar_header(b: &[u8]) -> bool {
    if b.len() < 512 {
        return false;
    }
    if &b[257..262] == b"ustar" {
        return true;
    }
    // Old v7 tar: no magic, but the checksum field must match.
    let field = std::str::from_utf8(&b[148..156]).unwrap_or("");
    let digits: String = field.chars().filter(|c| ('0'..='7').contains(c)).collect();
    let Ok(stored) = u32::from_str_radix(&digits, 8) else { return false };
    let sum: u32 = b[..512]
        .iter()
        .enumerate()
        .map(|(i, &x)| if (148..156).contains(&i) { 32 } else { x as u32 })
        .sum();
    stored == sum && b[..100].iter().any(|&c| c != 0)
}

/// Format of the file at `path`. A compressed file whose content starts with a tar header is a
/// compressed tar; otherwise a single compressed file.
pub fn detect(path: &Path) -> io::Result<Option<ArchiveFormat>> {
    let mut f = crate::open_regular(path)?;
    let mut head = vec![0u8; 520];
    let n = read_up_to(&mut f, &mut head)?;
    head.truncate(n);
    let Some(fmt) = sniff(&head) else { return Ok(None) };
    let Some(c) = fmt.codec() else { return Ok(Some(fmt)) };
    // Look at the first decompressed block.
    let f = crate::open_regular(path)?;
    let inner = match codec::decoder(c, Box::new(f)) {
        Ok(d) => d,
        Err(_) => return Ok(Some(fmt)),
    };
    let mut first = vec![0u8; 512];
    let got = read_up_to(&mut inner.take(512), &mut first).unwrap_or(0);
    Ok(Some(if got == 512 && is_tar_header(&first) {
        match c {
            Codec::Gzip => ArchiveFormat::TarGz,
            Codec::Zstd => ArchiveFormat::TarZst,
            Codec::Xz => ArchiveFormat::TarXz,
            Codec::Bz2 => ArchiveFormat::TarBz2,
        }
    } else {
        fmt
    }))
}

/// What the extension claims (used only as a hint and for naming).
pub fn by_extension(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    for (suffix, f) in [
        (".tar.gz", ArchiveFormat::TarGz),
        (".tgz", ArchiveFormat::TarGz),
        (".tar.zst", ArchiveFormat::TarZst),
        (".tzst", ArchiveFormat::TarZst),
        (".tar.xz", ArchiveFormat::TarXz),
        (".txz", ArchiveFormat::TarXz),
        (".tar.bz2", ArchiveFormat::TarBz2),
        (".tbz2", ArchiveFormat::TarBz2),
        (".tar", ArchiveFormat::Tar),
        (".zip", ArchiveFormat::Zip),
        (".7z", ArchiveFormat::SevenZ),
        (".rar", ArchiveFormat::Rar),
        (".gz", ArchiveFormat::Gz),
        (".zst", ArchiveFormat::Zst),
        (".xz", ArchiveFormat::Xz),
        (".bz2", ArchiveFormat::Bz2),
    ] {
        if name.ends_with(suffix) {
            return Some(f);
        }
    }
    None
}

fn read_up_to(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_bytes() {
        assert_eq!(sniff(b"PK\x03\x04rest"), Some(ArchiveFormat::Zip));
        assert_eq!(sniff(b"PK\x05\x06"), Some(ArchiveFormat::Zip), "empty zip");
        assert_eq!(sniff(&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c, 0]), Some(ArchiveFormat::SevenZ));
        assert_eq!(sniff(b"Rar!\x1a\x07\x01\x00"), Some(ArchiveFormat::Rar));
        assert_eq!(sniff(&[0x1f, 0x8b, 8]), Some(ArchiveFormat::Gz));
        assert_eq!(sniff(&[0x28, 0xb5, 0x2f, 0xfd]), Some(ArchiveFormat::Zst));
        assert_eq!(sniff(&[0xfd, b'7', b'z', b'X', b'Z', 0]), Some(ArchiveFormat::Xz));
        assert_eq!(sniff(b"BZh9"), Some(ArchiveFormat::Bz2));
        assert_eq!(sniff(b"BZhx"), None);
        let mut tar = vec![0u8; 512];
        tar[..5].copy_from_slice(b"a.txt");
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(sniff(&tar), Some(ArchiveFormat::Tar));
        assert_eq!(sniff(b"just text"), None);
        assert_eq!(by_extension(Path::new("x.TAR.ZST")), Some(ArchiveFormat::TarZst));
        assert_eq!(by_extension(Path::new("notes.txt.gz")), Some(ArchiveFormat::Gz));
    }
}
