//! Whether a kernel image carries an Authenticode signature (needed to start with Secure Boot on).
//!
//! Only the PE headers and the certificate table header are read: DOS header -> `PE\0\0` -> COFF
//! header -> optional header (all of it, as declared, inside the bytes read) -> data directory 4
//! (`IMAGE_DIRECTORY_ENTRY_SECURITY`): a file offset and a size. The table must lie inside the file
//! (checked arithmetic), start 8-byte aligned, and begin with a sane `WIN_CERTIFICATE` header
//! (length within the table, revision 1.0 or 2.0, type PKCS#7 signed data). Anything that does not
//! parse is "unsigned", never a guess in the other direction.
//!
//! "Signed" here means the image carries a well-formed signature. Whether the firmware trusts the
//! key that made it is not checked (that needs the firmware's key databases): a signed image may
//! still be refused by Secure Boot.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const SECURITY_DIR: usize = 4;
/// The data directory has at most 16 entries.
const MAX_DIRS: usize = 16;
/// Bytes of the head that are read: every kernel's headers fit (the header size is far below this).
const HEAD: usize = 4096;
const WIN_CERT_REVISION_1_0: u16 = 0x0100;
const WIN_CERT_REVISION_2_0: u16 = 0x0200;
const WIN_CERT_TYPE_PKCS_SIGNED_DATA: u16 = 0x0002;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}

/// The certificate table entry of the headers: `(file offset, size)`; `None` when the bytes are not a
/// PE image whose whole declared optional header is present.
pub fn security_dir(b: &[u8]) -> Option<(u32, u32)> {
    if b.get(..2)? != b"MZ" {
        return None;
    }
    let pe = u32_at(b, 0x3c)? as usize;
    if b.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let coff = pe.checked_add(4)?;
    let opt_size = u16_at(b, coff.checked_add(16)?)? as usize;
    let opt = coff.checked_add(20)?;
    let opt_end = opt.checked_add(opt_size)?;
    // The whole optional header, as declared, must be there.
    if opt_end > b.len() {
        return None;
    }
    let (count_at, dirs_at) = match u16_at(b, opt)? {
        0x10b => (opt + 92, opt + 96),
        0x20b => (opt + 108, opt + 112),
        _ => return None,
    };
    let count = u32_at(b, count_at)? as usize;
    if count <= SECURITY_DIR || count > MAX_DIRS || dirs_at.checked_add(count.checked_mul(8)?)? > opt_end {
        return None;
    }
    let at = dirs_at + SECURITY_DIR * 8;
    Some((u32_at(b, at)?, u32_at(b, at + 4)?))
}

/// Whether the table `(offset, size)` lies in a file of `file_len` bytes and starts with a sane
/// `WIN_CERTIFICATE` header (`cert` = its first 8 bytes).
pub fn certificate_ok(offset: u32, size: u32, file_len: u64, cert: &[u8]) -> bool {
    let (offset, size) = (u64::from(offset), u64::from(size));
    if size < 8 || offset == 0 || offset % 8 != 0 || offset.checked_add(size).is_none_or(|end| end > file_len) {
        return false;
    }
    let (Some(len), Some(rev), Some(kind)) = (u32_at(cert, 0), u16_at(cert, 4), u16_at(cert, 6)) else { return false };
    let len = u64::from(len);
    len > 8 && len <= size && matches!(rev, WIN_CERT_REVISION_1_0 | WIN_CERT_REVISION_2_0) && kind == WIN_CERT_TYPE_PKCS_SIGNED_DATA
}

/// Whether an image in memory (all of it) carries a well-formed signature.
pub fn signed(image: &[u8]) -> bool {
    let Some((off, size)) = security_dir(&image[..image.len().min(HEAD)]) else { return false };
    let cert = image.get(off as usize..).unwrap_or_default();
    certificate_ok(off, size, image.len() as u64, &cert[..cert.len().min(8)])
}

/// Read the head of a kernel file and its certificate table header, and tell.
pub fn file_signed(path: &Path) -> io::Result<bool> {
    let mut f = std::fs::File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut head = Vec::with_capacity(HEAD);
    (&mut f).take(HEAD as u64).read_to_end(&mut head)?;
    let Some((off, size)) = security_dir(&head) else { return Ok(false) };
    if size == 0 || u64::from(off) >= file_len {
        return Ok(false);
    }
    f.seek(SeekFrom::Start(u64::from(off)))?;
    let mut cert = Vec::with_capacity(8);
    f.take(8).read_to_end(&mut cert)?;
    Ok(certificate_ok(off, size, file_len, &cert))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal PE32 or PE32+ image with a certificate table of `sig` bytes at its end (0 = none).
    pub(crate) fn fixture(sig: u32, magic: u16) -> Vec<u8> {
        let mut b = vec![0u8; 1024];
        b[..2].copy_from_slice(b"MZ");
        let pe = 0x80usize;
        b[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        b[pe..pe + 4].copy_from_slice(b"PE\0\0");
        let coff = pe + 4;
        b[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        let (count_at, dirs_at, opt_size) = if magic == 0x20b { (108, 112, 240u16) } else { (92, 96, 224u16) };
        b[coff + 16..coff + 18].copy_from_slice(&opt_size.to_le_bytes());
        let opt = coff + 20;
        b[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
        b[opt + count_at..opt + count_at + 4].copy_from_slice(&16u32.to_le_bytes());
        let sec = opt + dirs_at + SECURITY_DIR * 8;
        let off = b.len() as u32;
        b[sec..sec + 4].copy_from_slice(&if sig > 0 { off } else { 0 }.to_le_bytes());
        b[sec + 4..sec + 8].copy_from_slice(&sig.to_le_bytes());
        if sig > 0 {
            let mut cert = vec![0u8; sig as usize];
            cert[..4].copy_from_slice(&sig.to_le_bytes());
            cert[4..6].copy_from_slice(&WIN_CERT_REVISION_2_0.to_le_bytes());
            cert[6..8].copy_from_slice(&WIN_CERT_TYPE_PKCS_SIGNED_DATA.to_le_bytes());
            b.extend(cert);
        }
        b
    }

    #[test]
    fn signed_and_unsigned_images() {
        assert!(signed(&fixture(0x2a8, 0x20b)));
        assert!(!signed(&fixture(0, 0x20b)));
        assert!(signed(&fixture(16, 0x10b)));
        let (off, size) = security_dir(&fixture(0x2a8, 0x20b)).unwrap();
        assert_eq!((off, size), (1024, 0x2a8));
    }

    #[test]
    fn garbage_is_unsigned() {
        assert!(!signed(b""));
        assert!(!signed(b"MZ"));
        assert!(!signed(&[0u8; 4096]));
        let mut b = fixture(16, 0x20b);
        b[0x80] = b'X';
        assert!(!signed(&b));
        let mut b = fixture(16, 0x20b);
        b[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!signed(&b));
        let b = fixture(16, 0x30b);
        assert!(!signed(&b));
        let b = fixture(16, 0x20b);
        assert!(!signed(&b[..0x100]), "cut short");
    }

    /// A certificate table that points past the end of the file (a truncated image), one whose
    /// offset plus size overflows, or one without a sane WIN_CERTIFICATE header: unsigned.
    #[test]
    fn a_truncated_or_malformed_security_directory_is_unsigned() {
        let good = fixture(0x40, 0x20b);
        assert!(signed(&good));
        // Truncated: the table's last bytes are gone.
        assert!(!signed(&good[..good.len() - 1]));
        assert!(!signed(&good[..1024]));
        // Offset + size overflow 32 bits / pass the end.
        let sec = 0x80 + 4 + 20 + 112 + SECURITY_DIR * 8;
        let mut wrap = good.clone();
        wrap[sec..sec + 4].copy_from_slice(&0xffff_fff8u32.to_le_bytes());
        assert!(!signed(&wrap));
        let mut big = good.clone();
        big[sec + 4..sec + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!signed(&big));
        // Not 8-byte aligned.
        let mut odd = good.clone();
        odd[sec..sec + 4].copy_from_slice(&1020u32.to_le_bytes());
        assert!(!signed(&odd));
        // A header that is not a PKCS#7 WIN_CERTIFICATE, or whose length leaves the table.
        for (at, val) in [(1024 + 4, 0x0300u16), (1024 + 6, 0x0001u16)] {
            let mut bad = good.clone();
            bad[at..at + 2].copy_from_slice(&val.to_le_bytes());
            assert!(!signed(&bad), "{at}");
        }
        let mut long = good.clone();
        long[1024..1028].copy_from_slice(&0x41u32.to_le_bytes());
        assert!(!signed(&long));
        // The declared optional header runs past the bytes read.
        let mut opt = good.clone();
        opt[0x80 + 4 + 16..0x80 + 4 + 18].copy_from_slice(&0xffffu16.to_le_bytes());
        assert!(!signed(&opt));
        // More than 16 data directories declared.
        let mut many = good;
        many[0x80 + 4 + 20 + 108..0x80 + 4 + 20 + 112].copy_from_slice(&17u32.to_le_bytes());
        assert!(!signed(&many));
    }

    #[test]
    fn files_are_checked_with_their_real_length() {
        let dir = std::env::temp_dir().join(format!("nfua-pe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("vmlinuz");
        let good = fixture(0x40, 0x20b);
        std::fs::write(&f, &good).unwrap();
        assert!(file_signed(&f).unwrap());
        std::fs::write(&f, &good[..good.len() - 8]).unwrap();
        assert!(!file_signed(&f).unwrap(), "truncated on disk");
        std::fs::write(&f, fixture(0, 0x20b)).unwrap();
        assert!(!file_signed(&f).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
