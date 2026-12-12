//! Writing: member preparation (deflate, AES-256 AE-2), local headers, central directory, ZIP64.

use std::io::{self, Read, Seek, SeekFrom, Write};

use flate2::write::DeflateEncoder;
use flate2::Compression;

use super::aes::{self, AesStream, Keys};
use super::{names, EntryMeta, PreparedEntry};
use crate::{Error, Result};

const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;
/// Unix host, ZIP specification 6.3.
const MADE_BY: u16 = 3 << 8 | 63;
const FLAG_UTF8: u16 = 0x0800;
const FLAG_ENCRYPTED: u16 = 0x0001;
const MAX32: u64 = 0xffff_ffff;
/// AES-256 key strength code.
const AES256: u8 = 3;
const AES_SALT: usize = 16;

/// WinZip AES fields for extra 0x9901.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AesField {
    pub version: u16,
    pub strength: u8,
    pub method: u16,
}

pub(super) fn deflate_level(level: u32) -> Compression {
    Compression::new(level.min(9))
}

/// Compress (and encrypt) one member in memory.
pub(super) fn prepare(data: &mut dyn Read, level: u32, password: Option<&[u8]>) -> Result<PreparedEntry> {
    let mut raw = Vec::new();
    data.read_to_end(&mut raw)?;
    let crc = crc32fast::hash(&raw);
    let size = raw.len() as u64;
    let (mut body, method) = if level == 0 || raw.is_empty() {
        (raw, 0)
    } else {
        let mut enc = DeflateEncoder::new(Vec::with_capacity(raw.len() / 2), deflate_level(level));
        enc.write_all(&raw)?;
        let packed = enc.finish()?;
        if packed.len() < raw.len() {
            (packed, 8)
        } else {
            (raw, 0)
        }
    };
    let (data, aes) = match password {
        Some(pw) => {
            let mut salt = [0u8; AES_SALT];
            aes::random_bytes(&mut salt)?;
            (aes::seal(&mut body, pw, &salt, AES256)?, true)
        }
        None => (body, false),
    };
    Ok(PreparedEntry { data, crc, size, method, aes })
}

/// DOS date and time (local time), clamped to 1980..=2107.
fn dos_datetime(mtime: i64) -> (u16, u16) {
    let t = libc::time_t::try_from(mtime).unwrap_or(0);
    // SAFETY: an all-zero `tm` is valid; localtime_r fills it from `t`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return (0x21, 0);
    }
    let year = tm.tm_year + 1900;
    if year < 1980 {
        return (0x21, 0);
    }
    if year > 2107 {
        return ((127 << 9) | (12 << 5) | 31, (23 << 11) | (59 << 5) | 29);
    }
    let date = ((year - 1980) << 9) | ((tm.tm_mon + 1) << 5) | tm.tm_mday;
    let time = (tm.tm_hour << 11) | (tm.tm_min << 5) | (tm.tm_sec / 2);
    (date as u16, time as u16)
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn clamp32(x: u64) -> u32 {
    u32::try_from(x).unwrap_or(u32::MAX)
}

/// One member as the central directory will list it.
struct Record {
    name: Vec<u8>,
    flags: u16,
    /// Method in the headers (99 for AES).
    method: u16,
    date: u16,
    time: u16,
    /// CRC as written (0 for AE-2).
    crc: u32,
    packed: u64,
    size: u64,
    offset: u64,
    external: u32,
    mtime: i64,
    aes: Option<AesField>,
    /// The local header carries a ZIP64 field.
    local64: bool,
}

impl Record {
    fn needed(&self, zip64: bool) -> u16 {
        let mut v = if self.method == 0 { 10 } else { 20 };
        if zip64 {
            v = v.max(45);
        }
        if self.aes.is_some() {
            v = v.max(51);
        }
        v
    }

    fn extras(&self, zip64: Option<Vec<u8>>) -> Vec<u8> {
        let mut x = Vec::new();
        if let Some(z) = zip64 {
            put16(&mut x, 0x0001);
            put16(&mut x, z.len() as u16);
            x.extend_from_slice(&z);
        }
        // Extended timestamp: modification time only.
        put16(&mut x, 0x5455);
        put16(&mut x, 5);
        x.push(1);
        let t = i32::try_from(self.mtime).unwrap_or(if self.mtime < 0 { i32::MIN } else { i32::MAX });
        x.extend_from_slice(&t.to_le_bytes());
        if let Some(a) = self.aes {
            put16(&mut x, 0x9901);
            put16(&mut x, 7);
            put16(&mut x, a.version);
            x.extend_from_slice(b"AE");
            x.push(a.strength);
            put16(&mut x, a.method);
        }
        x
    }

    /// Local header; with `local64` the sizes live in a ZIP64 field (patched later for streams).
    fn local(&self) -> Vec<u8> {
        let zip64 = self.local64.then(|| {
            let mut z = Vec::with_capacity(16);
            put64(&mut z, self.size);
            put64(&mut z, self.packed);
            z
        });
        let extra = self.extras(zip64);
        let mut h = Vec::with_capacity(30 + self.name.len() + extra.len());
        put32(&mut h, 0x0403_4b50);
        put16(&mut h, self.needed(self.local64));
        put16(&mut h, self.flags);
        put16(&mut h, self.method);
        put16(&mut h, self.time);
        put16(&mut h, self.date);
        put32(&mut h, self.crc);
        if self.local64 {
            put32(&mut h, u32::MAX);
            put32(&mut h, u32::MAX);
        } else {
            put32(&mut h, clamp32(self.packed));
            put32(&mut h, clamp32(self.size));
        }
        put16(&mut h, self.name.len() as u16);
        put16(&mut h, extra.len() as u16);
        h.extend_from_slice(&self.name);
        h.extend_from_slice(&extra);
        h
    }

    fn central(&self, force64: bool) -> Vec<u8> {
        let big = |x: u64| force64 || x >= MAX32;
        let mut z = Vec::new();
        for x in [self.size, self.packed, self.offset] {
            if big(x) {
                put64(&mut z, x);
            }
        }
        let zip64 = !z.is_empty();
        let extra = self.extras(zip64.then_some(z));
        let field = |x: u64| if big(x) { u32::MAX } else { clamp32(x) };
        let mut h = Vec::with_capacity(46 + self.name.len() + extra.len());
        put32(&mut h, 0x0201_4b50);
        put16(&mut h, MADE_BY);
        put16(&mut h, self.needed(zip64 || self.local64));
        put16(&mut h, self.flags);
        put16(&mut h, self.method);
        put16(&mut h, self.time);
        put16(&mut h, self.date);
        put32(&mut h, self.crc);
        put32(&mut h, field(self.packed));
        put32(&mut h, field(self.size));
        put16(&mut h, self.name.len() as u16);
        put16(&mut h, extra.len() as u16);
        put16(&mut h, 0); // comment
        put16(&mut h, 0); // disk
        put16(&mut h, 0); // internal attributes
        put32(&mut h, self.external);
        put32(&mut h, field(self.offset));
        h.extend_from_slice(&self.name);
        h.extend_from_slice(&extra);
        h
    }
}

/// Counts what goes to the output and encrypts it on the way when AES is on.
struct Sink<'w, W: Write> {
    out: &'w mut W,
    written: u64,
    aes: Option<AesStream>,
    scratch: Vec<u8>,
}

impl<W: Write> Write for Sink<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(1 << 16);
        match self.aes.as_mut() {
            Some(stream) => {
                self.scratch.clear();
                self.scratch.extend_from_slice(&buf[..n]);
                stream.encrypt(&mut self.scratch);
                self.out.write_all(&self.scratch)?;
            }
            None => self.out.write_all(&buf[..n])?,
        }
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// A member ready to write as is.
pub(super) struct RawMember<'d> {
    /// External attributes (unix mode in the high half).
    pub external: u32,
    pub data: &'d [u8],
    pub crc: u32,
    pub size: u64,
    pub method: u16,
    pub aes: Option<AesField>,
}

/// Writes a ZIP archive front to back.
pub struct Writer<W: Write + Seek> {
    out: W,
    pos: u64,
    records: Vec<Record>,
    force_zip64: bool,
    /// A write failed half way; the output no longer matches the records.
    broken: bool,
}

impl<W: Write + Seek> Writer<W> {
    pub fn new(mut out: W) -> Self {
        // Offsets are absolute positions in `out`, so readers need no shift.
        let pos = out.stream_position().unwrap_or(0);
        Self { out, pos, records: Vec::new(), force_zip64: false, broken: false }
    }

    pub fn set_force_zip64(&mut self, on: bool) {
        self.force_zip64 = on;
    }

    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        if let Err(e) = self.out.write_all(bytes) {
            self.broken = true;
            return Err(e.into());
        }
        self.pos += bytes.len() as u64;
        Ok(())
    }

    fn usable(&self) -> Result<()> {
        if self.broken {
            return Err(Error::Refused("an earlier write to this archive failed".into()));
        }
        Ok(())
    }

    fn record(&self, name: &str, meta: EntryMeta, external: u32) -> Record {
        let (date, time) = dos_datetime(meta.mtime);
        Record {
            name: name.as_bytes().to_vec(),
            flags: FLAG_UTF8,
            method: 0,
            date,
            time,
            crc: 0,
            packed: 0,
            size: 0,
            offset: self.pos,
            external,
            mtime: meta.mtime,
            aes: None,
            local64: false,
        }
    }

    /// Write a member whose data is final: `m.data` is exactly what goes after the local header.
    pub(super) fn add_raw(&mut self, name: &str, meta: EntryMeta, m: RawMember<'_>) -> Result<()> {
        self.usable()?;
        names::check(name)?;
        let mut rec = self.record(name, meta, m.external);
        let (data, size) = (m.data, m.size);
        rec.size = size;
        rec.packed = data.len() as u64;
        rec.crc = m.crc;
        rec.method = m.method;
        if let Some(a) = m.aes {
            rec.flags |= FLAG_ENCRYPTED;
            rec.method = 99;
            rec.aes = Some(a);
            if a.version == 2 {
                rec.crc = 0;
            }
        }
        rec.local64 = self.force_zip64 || size >= MAX32 || rec.packed >= MAX32;
        let header = rec.local();
        self.put(&header)?;
        self.put(data)?;
        self.records.push(rec);
        Ok(())
    }

    pub fn add_prepared(&mut self, name: &str, meta: EntryMeta, entry: PreparedEntry) -> Result<()> {
        let external = (S_IFREG | meta.mode & 0o777) << 16;
        let aes = entry.aes.then_some(AesField { version: 2, strength: AES256, method: entry.method });
        let m = RawMember { external, data: &entry.data, crc: entry.crc, size: entry.size, method: entry.method, aes };
        self.add_raw(name, meta, m)
    }

    pub fn add_dir(&mut self, name: &str, meta: EntryMeta) -> Result<()> {
        let name = if name.ends_with('/') { name.to_string() } else { format!("{name}/") };
        let external = (S_IFDIR | meta.mode & 0o777) << 16 | 0x10;
        self.add_raw(&name, meta, RawMember { external, data: &[], crc: 0, size: 0, method: 0, aes: None })
    }

    pub fn add_symlink(&mut self, name: &str, target: &str, meta: EntryMeta, password: Option<&[u8]>) -> Result<()> {
        if target.is_empty() || target.contains('\0') {
            return Err(Error::Refused(format!("the link \"{}\" has no usable target", name.escape_debug())));
        }
        let mode = match meta.mode & 0o777 {
            0 => 0o777,
            m => m,
        };
        let external = (S_IFLNK | mode) << 16;
        if password.is_some() {
            let entry = prepare(&mut target.as_bytes(), 0, password)?;
            let aes = entry.aes.then_some(AesField { version: 2, strength: AES256, method: entry.method });
            let m = RawMember { external, data: &entry.data, crc: entry.crc, size: entry.size, method: entry.method, aes };
            return self.add_raw(name, meta, m);
        }
        let data = target.as_bytes();
        let crc = crc32fast::hash(data);
        self.add_raw(name, meta, RawMember { external, data, crc, size: data.len() as u64, method: 0, aes: None })
    }

    /// Compress (and encrypt) `data` straight into the output, then patch the local header.
    pub fn add_stream(
        &mut self,
        name: &str,
        meta: EntryMeta,
        data: &mut dyn Read,
        level: u32,
        password: Option<&[u8]>,
    ) -> Result<()> {
        self.usable()?;
        names::check(name)?;
        let result = self.stream_member(name, meta, data, level, password);
        if result.is_err() {
            self.broken = true;
        }
        result
    }

    fn stream_member(
        &mut self,
        name: &str,
        meta: EntryMeta,
        data: &mut dyn Read,
        level: u32,
        password: Option<&[u8]>,
    ) -> Result<()> {
        let external = (S_IFREG | meta.mode & 0o777) << 16;
        let mut rec = self.record(name, meta, external);
        rec.method = if level == 0 { 0 } else { 8 };
        // Sizes are not known yet: always reserve the ZIP64 field.
        rec.local64 = true;
        let mut keys = None;
        let mut salt = [0u8; AES_SALT];
        if let Some(pw) = password {
            aes::random_bytes(&mut salt)?;
            keys = Some(Keys::derive(pw, &salt, AES256));
            rec.flags |= FLAG_ENCRYPTED;
            rec.aes = Some(AesField { version: 2, strength: AES256, method: rec.method });
            rec.method = 99;
        }
        let header = rec.local();
        let header_at = self.pos;
        self.put(&header)?;
        if let Some(k) = &keys {
            self.put(&salt)?;
            self.put(&k.verifier())?;
        }

        let stream = keys.as_ref().map(Keys::stream).transpose()?;
        let mut sink = Sink { out: &mut self.out, written: 0, aes: stream, scratch: Vec::new() };
        let mut hasher = crc32fast::Hasher::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 1 << 16];
        let mut copy = |w: &mut dyn Write| -> Result<()> {
            loop {
                let n = match data.read(&mut buf) {
                    Ok(0) => return Ok(()),
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                };
                hasher.update(&buf[..n]);
                size += n as u64;
                w.write_all(&buf[..n])?;
            }
        };
        if level == 0 {
            copy(&mut sink)?;
        } else {
            let mut enc = DeflateEncoder::new(&mut sink, deflate_level(level));
            copy(&mut enc)?;
            enc.finish()?;
        }
        let Sink { written, aes: stream, .. } = sink;
        let mut packed = written;
        if let Some(stream) = stream {
            let tag = stream.tag();
            self.pos += written;
            self.put(&tag)?;
            packed += (AES_SALT + aes::VERIFIER_LEN + aes::TAG_LEN) as u64;
        } else {
            self.pos += written;
        }

        rec.size = size;
        rec.packed = packed;
        rec.crc = if rec.aes.is_some() { 0 } else { hasher.finalize() };
        // Patch the CRC and the ZIP64 sizes, then come back to the end.
        let patched = rec.local();
        debug_assert_eq!(patched.len(), header.len());
        self.out.seek(SeekFrom::Start(header_at))?;
        self.out.write_all(&patched)?;
        self.out.seek(SeekFrom::Start(self.pos))?;
        self.records.push(rec);
        Ok(())
    }

    /// Write the central directory and end records; returns the inner writer.
    pub fn finish(mut self) -> Result<W> {
        self.usable()?;
        let cd_start = self.pos;
        let records = std::mem::take(&mut self.records);
        for rec in &records {
            let h = rec.central(self.force_zip64);
            self.put(&h)?;
        }
        let cd_size = self.pos - cd_start;
        let count = records.len() as u64;
        let zip64 = self.force_zip64 || count >= 0xffff || cd_size >= MAX32 || cd_start >= MAX32;
        let mut tail = Vec::with_capacity(98);
        if zip64 {
            let rec_at = self.pos;
            put32(&mut tail, 0x0606_4b50);
            put64(&mut tail, 44);
            put16(&mut tail, MADE_BY);
            put16(&mut tail, 45);
            put32(&mut tail, 0);
            put32(&mut tail, 0);
            put64(&mut tail, count);
            put64(&mut tail, count);
            put64(&mut tail, cd_size);
            put64(&mut tail, cd_start);
            // Locator.
            put32(&mut tail, 0x0706_4b50);
            put32(&mut tail, 0);
            put64(&mut tail, rec_at);
            put32(&mut tail, 1);
        }
        let n16 = if zip64 && (self.force_zip64 || count >= 0xffff) { 0xffff } else { count as u16 };
        let n32 = |x: u64| if zip64 && (self.force_zip64 || x >= MAX32) { u32::MAX } else { clamp32(x) };
        put32(&mut tail, 0x0605_4b50);
        put16(&mut tail, 0);
        put16(&mut tail, 0);
        put16(&mut tail, n16);
        put16(&mut tail, n16);
        put32(&mut tail, n32(cd_size));
        put32(&mut tail, n32(cd_start));
        put16(&mut tail, 0);
        self.put(&tail)?;
        self.out.flush()?;
        Ok(self.out)
    }
}
