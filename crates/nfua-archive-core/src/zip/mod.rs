//! ZIP reading and writing: ZIP64, UTF-8 names (CP437 / CP866 for old archives), unix modes,
//! WinZip AES-256 (AE-2) encryption. Traditional ZipCrypto is never written.

mod aes;
mod names;
mod pbkdf2;
mod read;
mod write;
mod zipcrypto;

#[cfg(test)]
mod tests;

use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use crate::{Error, Result};

pub use names::decode_dos as decode_dos_name;

/// The crate error behind an I/O error from a member reader ([`Error::Damaged`] for a bad CRC,
/// a failed AES check or broken compressed data), else [`Error::Io`].
pub fn error_from_io(e: io::Error) -> Error {
    if e.get_ref().is_some_and(|inner| inner.is::<Error>()) {
        if let Some(inner) = e.into_inner() {
            if let Ok(err) = inner.downcast::<Error>() {
                return *err;
            }
        }
        return Error::Damaged("unknown".into());
    }
    Error::Io(e)
}

/// One member as the central directory describes it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ZipEntry {
    /// Decoded name as stored (not yet checked by `path_guard`).
    pub name: String,
    pub size: u64,
    pub packed: u64,
    /// Compression method (0 stored, 8 deflate, 12 bzip2, 93 zstd; 99 = AES, see `aes_method`).
    pub method: u16,
    pub crc: u32,
    /// Unix mode from the external attributes, when made on unix.
    pub mode: Option<u32>,
    /// Modification time, seconds since the epoch.
    pub mtime: i64,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub encrypted: bool,
    /// The real method behind AES encryption.
    pub aes_method: Option<u16>,
    /// Offset of the local header.
    pub header_offset: u64,
}

/// Metadata of a member to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EntryMeta {
    /// Unix permission bits (`0o644`, ...); setuid/setgid/sticky are dropped.
    pub mode: u32,
    pub mtime: i64,
}

/// An opened ZIP archive. Readers use positioned reads, so several can run on threads at once.
pub struct ZipArchive {
    file: File,
    entries: Vec<ZipEntry>,
    overlapping: bool,
    hidden: Vec<read::Hidden>,
}

impl ZipArchive {
    pub fn open(path: &Path) -> Result<Self> {
        let file = crate::open_regular(path)?;
        let parsed = read::parse(&file)?;
        Ok(Self { file, entries: parsed.entries, overlapping: parsed.overlapping, hidden: parsed.hidden })
    }

    pub fn entries(&self) -> &[ZipEntry] {
        &self.entries
    }

    /// Members whose data ranges overlap (a sign of a zip bomb).
    pub fn overlapping(&self) -> bool {
        self.overlapping
    }

    /// The uncompressed data of member `i`, checked (CRC, or HMAC for AES) when the reader
    /// reaches the end. A wrong password fails before any data is returned.
    ///
    /// Errors met while reading are `io::Error`s that carry the crate [`Error`]; see
    /// [`error_from_io`].
    pub fn reader(&self, i: usize, password: Option<&[u8]>) -> Result<Box<dyn Read + Send + '_>> {
        let (Some(e), Some(h)) = (self.entries.get(i), self.hidden.get(i)) else {
            return Err(Error::Refused(format!("the archive has no member number {i}")));
        };
        read::open_member(&self.file, e, h, password)
    }
}

/// A member compressed (and encrypted) ahead of writing, so many can be prepared on threads.
/// `method` is the compression (0 stored, 8 deflate) also when `aes` is set; the writer then
/// records method 99 with the real one in the AES field, and `crc` is not written (AE-2).
pub struct PreparedEntry {
    pub data: Vec<u8>,
    pub crc: u32,
    pub size: u64,
    pub method: u16,
    pub aes: bool,
}

/// Compress (and with a password encrypt, AES-256) one member's data.
/// `level` is the deflate level 0–9 (0 stores); data that does not shrink is stored.
pub fn prepare(data: &mut dyn Read, level: u32, password: Option<&[u8]>) -> Result<PreparedEntry> {
    write::prepare(data, level, password)
}

/// Writes a ZIP archive front to back. Names must be relative and `/`-separated.
pub struct ZipWriter<W: Write + Seek> {
    inner: write::Writer<W>,
}

impl<W: Write + Seek> ZipWriter<W> {
    pub fn new(out: W) -> Self {
        Self { inner: write::Writer::new(out) }
    }

    pub fn add_prepared(&mut self, name: &str, meta: EntryMeta, entry: PreparedEntry) -> Result<()> {
        self.inner.add_prepared(name, meta, entry)
    }

    pub fn add_dir(&mut self, name: &str, meta: EntryMeta) -> Result<()> {
        self.inner.add_dir(name, meta)
    }

    /// A symbolic link, stored with its target as the data.
    pub fn add_symlink(&mut self, name: &str, target: &str, meta: EntryMeta) -> Result<()> {
        self.inner.add_symlink(name, target, meta, None)
    }

    /// A symbolic link whose target is encrypted (AES-256 AE-2) like the files of a
    /// password-protected archive.
    pub fn add_symlink_encrypted(&mut self, name: &str, target: &str, meta: EntryMeta, password: &[u8]) -> Result<()> {
        self.inner.add_symlink(name, target, meta, Some(password))
    }

    /// Compress (deflate `level` 0–9, 0 stores; with a password also AES-256 AE-2) while
    /// writing, with bounded memory, then seek back to fill in the local header. Large files go
    /// this way. The local header always carries a ZIP64 size field. If this fails half way the
    /// writer refuses any further member and `finish`.
    pub fn add_stream(
        &mut self,
        name: &str,
        meta: EntryMeta,
        data: &mut dyn Read,
        level: u32,
        password: Option<&[u8]>,
    ) -> Result<()> {
        self.inner.add_stream(name, meta, data, level, password)
    }

    /// Write ZIP64 records for every member and the end, even when nothing needs them.
    pub fn force_zip64(&mut self, on: bool) {
        self.inner.set_force_zip64(on);
    }

    /// Write the central directory; returns the inner writer.
    pub fn finish(self) -> Result<W> {
        self.inner.finish()
    }
}
