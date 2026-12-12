//! Reading: end record, ZIP64 records, central directory, local headers, member streams.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use flate2::read::DeflateDecoder;

use super::aes::{self, AesReader, Keys};
use super::zipcrypto::{ZipCrypto, ZipCryptoReader};
use super::{names, ZipEntry};
use crate::codec::{self, Codec};
use crate::{Error, Result};

/// Largest central directory read into memory.
const MAX_DIRECTORY: u64 = 64 << 20;
/// Most members in one archive.
const MAX_ENTRIES: u64 = 1_000_000;

const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;

fn le16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

fn le32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

fn damaged(msg: &str) -> Error {
    Error::Damaged(msg.to_string())
}

/// Find `id` in an extra field block.
pub(super) fn extra_field(extra: &[u8], id: u16) -> Option<&[u8]> {
    let mut at = 0usize;
    while at + 4 <= extra.len() {
        let len = usize::from(le16(extra, at + 2));
        let body = extra.get(at + 4..at + 4 + len)?;
        if le16(extra, at) == id {
            return Some(body);
        }
        at += 4 + len;
    }
    None
}

fn read_exact_at(file: &File, buf: &mut [u8], at: u64) -> Result<()> {
    file.read_exact_at(buf, at).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => damaged("the archive is cut short"),
        _ => Error::Io(e),
    })
}

/// DOS date and time (local time) as seconds since the epoch.
pub(super) fn dos_to_unix(date: u16, time: u16) -> i64 {
    let (month, day) = (i32::from(date >> 5 & 0x0f), i32::from(date & 0x1f));
    if !(1..=12).contains(&month) || day == 0 {
        return 0;
    }
    // SAFETY: an all-zero `tm` is a valid value; mktime only reads and normalises it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = i32::from(date >> 9) + 80;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = i32::from(time >> 11).clamp(0, 23);
    tm.tm_min = i32::from(time >> 5 & 0x3f).clamp(0, 59);
    tm.tm_sec = (i32::from(time & 0x1f) * 2).clamp(0, 59);
    tm.tm_isdst = -1;
    // SAFETY: `tm` is a valid, exclusively borrowed struct.
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 {
        0
    } else {
        t
    }
}

/// WinZip AES parameters from extra field 0x9901.
#[derive(Debug, Clone, Copy)]
pub(super) struct AesInfo {
    pub version: u16,
    pub strength: u8,
    pub method: u16,
}

/// What the reader needs beyond the public entry.
#[derive(Debug, Clone)]
pub(super) struct Hidden {
    flags: u16,
    dos_time: u16,
    aes: Option<AesInfo>,
    /// Start of the data, or why the local header is unusable.
    data: std::result::Result<u64, String>,
}

pub(super) struct Parsed {
    pub entries: Vec<ZipEntry>,
    pub hidden: Vec<Hidden>,
    pub overlapping: bool,
}

/// The central directory: where it is and how many members it lists.
struct Directory {
    start: u64,
    size: u64,
    count: u64,
    /// Bytes of other data in front of the archive; every recorded offset moves by it.
    shift: u64,
}

fn find_directory(file: &File, len: u64) -> Result<Directory> {
    if len < 22 {
        return Err(damaged("it is too short to be a ZIP archive"));
    }
    // End record, up to 64 KiB of comment, and the ZIP64 locator in front of it.
    let tail_len = len.min(65_535 + 22 + 20);
    let tail_start = len - tail_len;
    let mut tail = vec![0u8; tail_len as usize];
    read_exact_at(file, &mut tail, tail_start)?;
    let is_end = |i: usize| tail[i..].starts_with(b"PK\x05\x06");
    let comment_end = |i: usize| i + 22 + usize::from(le16(&tail, i + 20));
    let last = tail.len() - 22;
    // Prefer a record whose comment runs exactly to the end of the file.
    let end = (0..=last)
        .rev()
        .find(|&i| is_end(i) && comment_end(i) == tail.len())
        .or_else(|| (0..=last).rev().find(|&i| is_end(i) && comment_end(i) <= tail.len()))
        .ok_or_else(|| damaged("the end of the central directory is missing"))?;

    let mut disk = u32::from(le16(&tail, end + 4));
    let mut cd_disk = u32::from(le16(&tail, end + 6));
    let mut count = u64::from(le16(&tail, end + 10));
    let mut size = u64::from(le32(&tail, end + 12));
    let mut offset = u64::from(le32(&tail, end + 16));
    let mut dir_end = tail_start + end as u64;

    if end >= 20 && tail[end - 20..].starts_with(b"PK\x06\x07") {
        let loc = end - 20;
        let loc_abs = tail_start + loc as u64;
        let mut rec = [0u8; 56];
        let mut found = None;
        // The locator's offset, or right in front of the locator (data in front of the archive).
        let candidates = [Some(le64(&tail, loc + 8)), loc_abs.checked_sub(56)];
        for at in candidates.into_iter().flatten() {
            if at.checked_add(56).is_some_and(|e| e <= loc_abs) && read_exact_at(file, &mut rec, at).is_ok() && rec.starts_with(b"PK\x06\x06") {
                found = Some(at);
                break;
            }
        }
        let at = found.ok_or_else(|| damaged("the ZIP64 end record is missing"))?;
        disk = le32(&rec, 16);
        cd_disk = le32(&rec, 20);
        count = le64(&rec, 32);
        size = le64(&rec, 40);
        offset = le64(&rec, 48);
        dir_end = at;
    }
    if disk != 0 || cd_disk != 0 {
        return Err(Error::Unsupported("split (multi-part) ZIP archives".into()));
    }
    if size > MAX_DIRECTORY {
        return Err(Error::Refused("the archive's list of files is too large".into()));
    }
    if count > MAX_ENTRIES {
        return Err(Error::Refused("the archive has too many files".into()));
    }
    let start = dir_end.checked_sub(size).ok_or_else(|| damaged("the central directory is out of place"))?;
    // Data in front of the archive (a self-extractor) shifts every offset by the same amount.
    let shift = start.checked_sub(offset).ok_or_else(|| damaged("the central directory is out of place"))?;
    Ok(Directory { start, size, count, shift })
}

pub(super) fn parse(file: &File) -> Result<Parsed> {
    let len = file.metadata()?.len();
    let dir = find_directory(file, len)?;
    let mut cd = vec![0u8; dir.size as usize];
    read_exact_at(file, &mut cd, dir.start)?;
    let mut entries = Vec::with_capacity(dir.count.min(65_536) as usize);
    let mut hidden = Vec::with_capacity(entries.capacity());
    let mut raw_names: Vec<(usize, usize)> = Vec::with_capacity(entries.capacity());
    let mut at = 0usize;
    while at < cd.len() {
        let h = &cd[at..];
        if h.starts_with(b"PK\x05\x05") {
            // Digital signature of the directory.
            break;
        }
        if h.len() < 46 || !h.starts_with(b"PK\x01\x02") {
            return Err(damaged("the central directory is broken"));
        }
        if entries.len() as u64 >= MAX_ENTRIES {
            return Err(Error::Refused("the archive has too many files".into()));
        }
        let name_len = usize::from(le16(h, 28));
        let extra_len = usize::from(le16(h, 30));
        let comment_len = usize::from(le16(h, 32));
        let total = 46 + name_len + extra_len + comment_len;
        if h.len() < total {
            return Err(damaged("the central directory is broken"));
        }
        let raw = &h[46..46 + name_len];
        let extra = &h[46 + name_len..46 + name_len + extra_len];
        let made_by = le16(h, 4);
        let flags = le16(h, 8);
        let method = le16(h, 10);
        let dos_time = le16(h, 12);
        let dos_date = le16(h, 14);
        let crc = le32(h, 16);
        let mut packed = u64::from(le32(h, 20));
        let mut size = u64::from(le32(h, 24));
        let external = le32(h, 38);
        let mut offset = u64::from(le32(h, 42));

        if let Some(big) = extra_field(extra, 0x0001) {
            let mut pos = 0;
            for field in [&mut size, &mut packed, &mut offset] {
                if *field == 0xffff_ffff && pos + 8 <= big.len() {
                    *field = le64(big, pos);
                    pos += 8;
                }
            }
        }
        let name = names::decode(raw, flags & 0x0800 != 0, extra_field(extra, 0x7075));
        let mtime = match extra_field(extra, 0x5455) {
            Some(t) if t.len() >= 5 && t[0] & 1 == 1 => i64::from(le32(t, 1) as i32),
            _ => dos_to_unix(dos_date, dos_time),
        };
        let mode = if made_by >> 8 == 3 && external >> 16 != 0 { Some(external >> 16) } else { None };
        let kind = mode.unwrap_or(0) & S_IFMT;
        let aes = match extra_field(extra, 0x9901) {
            Some(a) if method == 99 && a.len() >= 7 && &a[2..4] == b"AE" => {
                Some(AesInfo { version: le16(a, 0), strength: a[4], method: le16(a, 5) })
            }
            _ => None,
        };
        entries.push(ZipEntry {
            is_dir: name.ends_with(['/', '\\']) || kind == S_IFDIR,
            is_symlink: kind == S_IFLNK,
            name,
            size,
            packed,
            method,
            crc,
            mode,
            mtime,
            encrypted: flags & 1 != 0 || method == 99,
            aes_method: aes.map(|a| a.method),
            header_offset: offset,
        });
        hidden.push(Hidden { flags, dos_time, aes, data: Err(String::new()) });
        raw_names.push((at + 46, name_len));
        at += total;
    }

    let shift = dir.shift;

    let mut buf = Vec::new();
    let mut ranges = Vec::with_capacity(entries.len());
    for (k, e) in entries.iter_mut().enumerate() {
        let (name_at, name_len) = raw_names[k];
        let raw = &cd[name_at..name_at + name_len];
        let Some(header) = e.header_offset.checked_add(shift) else {
            hidden[k].data = Err("the member's offset is out of range".into());
            continue;
        };
        e.header_offset = header;
        hidden[k].data = local_header(file, len, header, raw, e.packed, &mut buf);
        if let Ok(start) = hidden[k].data {
            ranges.push((header, start.saturating_add(e.packed)));
        }
    }
    ranges.sort_unstable();
    let mut overlapping = false;
    let mut reach = 0u64;
    for (i, &(start, end)) in ranges.iter().enumerate() {
        if i > 0 && start < reach {
            overlapping = true;
            break;
        }
        reach = reach.max(end);
    }
    Ok(Parsed { entries, hidden, overlapping })
}

/// Check the local header at `at` and return where the data starts.
fn local_header(
    file: &File,
    len: u64,
    at: u64,
    cd_name: &[u8],
    packed: u64,
    buf: &mut Vec<u8>,
) -> std::result::Result<u64, String> {
    buf.clear();
    buf.resize(30 + cd_name.len(), 0);
    let fits = at.checked_add(buf.len() as u64).is_some_and(|e| e <= len);
    if !fits || file.read_exact_at(buf, at).is_err() || !buf.starts_with(b"PK\x03\x04") {
        return Err("the member's local header is missing".into());
    }
    let name_len = usize::from(le16(buf, 26));
    let extra_len = u64::from(le16(buf, 28));
    if name_len != cd_name.len() || buf[30..] != *cd_name {
        return Err("the member's local name does not match the directory".into());
    }
    let start = at + 30 + name_len as u64 + extra_len;
    if start.checked_add(packed).is_none_or(|e| e > len) {
        return Err("the member's data runs past the end of the archive".into());
    }
    Ok(start)
}

/// Exactly `left` bytes of the file from `pos`, by positioned reads.
pub(super) struct PosReader<'a> {
    file: &'a File,
    pos: u64,
    left: u64,
}

impl Read for PosReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.file.read_at(&mut buf[..want], self.pos)?;
        if n == 0 {
            return Err(io_damaged("the member data is cut short"));
        }
        self.pos += n as u64;
        self.left -= n as u64;
        Ok(n)
    }
}

/// An I/O error that carries [`Error::Damaged`].
fn io_damaged(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Error::Damaged(msg.to_string()))
}

/// Compressed bytes of one member, decrypted when needed.
enum Source<'a> {
    Plain(PosReader<'a>),
    Aes(Box<AesReader<PosReader<'a>>>),
    Crypto(ZipCryptoReader<PosReader<'a>>),
}

impl Read for Source<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(r) => r.read(buf),
            Self::Aes(r) => r.read(buf),
            Self::Crypto(r) => r.read(buf),
        }
    }
}

/// The member's compressed bytes, shared by a codec decoder (which owns its reader) and the
/// final drain.
#[derive(Clone)]
struct Shared<'a>(Arc<Mutex<Source<'a>>>);

impl Read for Shared<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.lock().map_err(|_| io::Error::other("zip: reader poisoned"))?.read(buf)
    }
}

enum Decoder<'a> {
    Stored(Source<'a>),
    Deflate(Box<DeflateDecoder<Source<'a>>>),
    /// bzip2 / zstd / xz: the decoder, and its input to drain.
    Other(Box<dyn Read + Send + 'a>, Shared<'a>),
}

impl Decoder<'_> {
    /// Read whatever compressed input is left, so the AES tag gets checked even when the
    /// decoder stopped at its end marker before the end of the member.
    fn drain(&mut self) -> io::Result<()> {
        let src: &mut dyn Read = match self {
            Self::Stored(s) => s,
            Self::Deflate(d) => d.get_mut(),
            Self::Other(_, s) => s,
        };
        io::copy(src, &mut io::sink()).map(|_| ())
    }
}

impl Read for Decoder<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Stored(r) => r.read(buf),
            Self::Deflate(r) => r.read(buf),
            Self::Other(r, _) => r.read(buf),
        }
    }
}

/// Caps the output at the declared size and checks the CRC and the AES tag at the end.
struct Checked<'a> {
    dec: Decoder<'a>,
    hasher: crc32fast::Hasher,
    out: u64,
    size: u64,
    crc: Option<u32>,
    aes_state: Option<Arc<AtomicU8>>,
    done: bool,
    failed: Option<String>,
}

/// Turn decoder errors into [`Error::Damaged`] unless they already carry a crate error.
fn wrap(e: io::Error) -> io::Error {
    let carries = e.get_ref().is_some_and(|inner| inner.is::<Error>());
    match e.kind() {
        _ if carries => e,
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof => {
            io_damaged(&format!("the compressed data is broken ({e})"))
        }
        _ => e,
    }
}

impl Checked<'_> {
    fn fail(&mut self, msg: &str) -> io::Error {
        self.failed = Some(msg.to_string());
        io_damaged(msg)
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.out < self.size {
            return Err(self.fail("the member data is cut short"));
        }
        if let Some(state) = self.aes_state.clone() {
            if state.load(Ordering::SeqCst) == aes::PENDING {
                self.dec.drain().map_err(wrap)?;
            }
            if state.load(Ordering::SeqCst) != aes::GOOD {
                return Err(self.fail("the encrypted data does not match its authentication code"));
            }
        }
        if let Some(crc) = self.crc {
            let got = std::mem::take(&mut self.hasher).finalize();
            if got != crc {
                return Err(self.fail("the CRC does not match"));
            }
        }
        self.done = true;
        Ok(())
    }
}

impl Read for Checked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(msg) = &self.failed {
            return Err(io_damaged(msg));
        }
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let n = self.dec.read(buf).map_err(wrap)?;
        if n == 0 {
            self.finish()?;
            return Ok(0);
        }
        self.out = self.out.saturating_add(n as u64);
        if self.out > self.size {
            return Err(self.fail("the member holds more data than its header says"));
        }
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// A checked stream of member `e`'s data.
pub(super) fn open_member<'a>(
    file: &'a File,
    e: &ZipEntry,
    h: &Hidden,
    password: Option<&[u8]>,
) -> Result<Box<dyn Read + Send + 'a>> {
    let start = h.data.clone().map_err(Error::Damaged)?;
    let mut crc = Some(e.crc);
    let real_method = if e.method == 99 {
        h.aes.ok_or_else(|| damaged("an AES member has no AES parameters"))?.method
    } else {
        e.method
    };
    if !matches!(real_method, 0 | 8 | 12 | 93 | 95) {
        return Err(Error::Unsupported(format!("ZIP compression method {real_method}")));
    }
    let mut aes_state = None;
    let source = if e.method == 99 {
        let info = h.aes.ok_or_else(|| damaged("an AES member has no AES parameters"))?;
        let salt_len = aes::salt_len(info.strength)
            .ok_or_else(|| Error::Unsupported(format!("AES strength {}", info.strength)))?;
        let password = password.ok_or(Error::WrongPassword)?;
        let overhead = (salt_len + aes::VERIFIER_LEN + aes::TAG_LEN) as u64;
        let body = e.packed.checked_sub(overhead).ok_or_else(|| damaged("the encrypted member is too short"))?;
        let mut head = vec![0u8; salt_len + aes::VERIFIER_LEN];
        read_exact_at(file, &mut head, start)?;
        let keys = Keys::derive(password, &head[..salt_len], info.strength);
        if keys.verifier()[..] != head[salt_len..] {
            return Err(Error::WrongPassword);
        }
        let mut tag = [0u8; aes::TAG_LEN];
        read_exact_at(file, &mut tag, start + overhead - aes::TAG_LEN as u64 + body)?;
        // AE-2 leaves the CRC out (it would leak information about the plain text).
        if info.version == 2 {
            crc = None;
        }
        let state = Arc::new(AtomicU8::new(aes::PENDING));
        aes_state = Some(state.clone());
        let inner = PosReader { file, pos: start + head.len() as u64, left: body };
        Source::Aes(Box::new(AesReader::new(inner, keys.stream()?, tag, state)))
    } else if h.flags & 1 != 0 {
        if h.flags & 0x0040 != 0 {
            return Err(Error::Unsupported("PKWARE strong encryption".into()));
        }
        let password = password.ok_or(Error::WrongPassword)?;
        let body = e.packed.checked_sub(12).ok_or_else(|| damaged("the encrypted member is too short"))?;
        let mut head = [0u8; 12];
        read_exact_at(file, &mut head, start)?;
        let mut keys = ZipCrypto::new(password);
        keys.decrypt(&mut head);
        // The last header byte repeats the CRC's top byte, or the time's when sizes come later.
        let check = if h.flags & 0x0008 != 0 { (h.dos_time >> 8) as u8 } else { (e.crc >> 24) as u8 };
        if head[11] != check {
            return Err(Error::WrongPassword);
        }
        Source::Crypto(ZipCryptoReader { inner: PosReader { file, pos: start + 12, left: body }, keys })
    } else {
        Source::Plain(PosReader { file, pos: start, left: e.packed })
    };
    let codec_err = |err: io::Error| match err.kind() {
        io::ErrorKind::Unsupported => Error::Unsupported(err.to_string()),
        _ => Error::Io(err),
    };
    let dec = match real_method {
        0 => Decoder::Stored(source),
        8 => Decoder::Deflate(Box::new(DeflateDecoder::new(source))),
        m => {
            let codec = match m {
                12 => Codec::Bz2,
                93 => Codec::Zstd,
                _ => Codec::Xz,
            };
            let shared = Shared(Arc::new(Mutex::new(source)));
            Decoder::Other(codec::decoder(codec, Box::new(shared.clone())).map_err(codec_err)?, shared)
        }
    };
    Ok(Box::new(Checked {
        dec,
        hasher: crc32fast::Hasher::new(),
        out: 0,
        size: e.size,
        crc,
        aes_state,
        done: false,
        failed: None,
    }))
}

#[cfg(test)]
mod drain_tests {
    use super::*;

    #[test]
    fn codec_members_are_drained_to_their_end() {
        let p = std::env::temp_dir().join(format!("nfua-zip-drain-{}", std::process::id()));
        std::fs::write(&p, vec![7u8; 10_000]).unwrap();
        let f = File::open(&p).unwrap();
        let shared = Shared(Arc::new(Mutex::new(Source::Plain(PosReader { file: &f, pos: 0, left: 10_000 }))));
        // A decoder that stops early (as one does at its end marker).
        let mut d = Decoder::Other(Box::new(shared.clone().take(10)), shared.clone());
        let mut first = Vec::new();
        d.read_to_end(&mut first).unwrap();
        assert_eq!(first.len(), 10);
        d.drain().unwrap();
        let Source::Plain(r) = &*shared.0.lock().unwrap() else { unreachable!() };
        assert_eq!(r.left, 0, "the rest of the member was read, so its tag gets checked");
        let _ = std::fs::remove_file(&p);
    }
}
