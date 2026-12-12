//! TAR reading and writing (ustar with PAX and GNU long-name extensions).
//!
//! The reader streams: compressed tars are read straight through the codec, one pass. PAX
//! `path`, `linkpath`, `size` and `mtime` are honoured; extended attributes, capabilities and
//! ACLs are ignored. The writer emits ustar headers and a PAX record whenever a name, link or
//! size does not fit, never xattrs and never special files.

use std::io::{self, Read, Write};

use crate::path_guard::MAX_PATH;
use crate::sink::Special;
use crate::{Error, Result};

const BLOCK: usize = 512;
/// Most PAX / GNU long-name bytes accepted for one entry, all its extension headers together.
pub const MAX_META: u64 = 64 * 1024;
/// Most extension headers in front of one entry.
const MAX_META_HEADERS: u32 = 64;

/// What a tar entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink(String),
    Hardlink(String),
    Special(Special),
    /// Volume headers and other types with no content worth writing.
    Other,
}

/// One entry header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub size: u64,
    pub mode: u32,
    pub mtime: i64,
    pub kind: Kind,
}

fn text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Octal (or GNU base-256) number field.
fn number(b: &[u8]) -> Result<u64> {
    if b.first().is_some_and(|&c| c & 0x80 != 0) {
        let mut v: u64 = (b[0] & 0x7f) as u64;
        for &c in &b[1..] {
            v = v.checked_mul(256).and_then(|v| v.checked_add(c as u64)).ok_or_else(|| Error::Damaged("number too large".into()))?;
        }
        return Ok(v);
    }
    let s: String = b.iter().take_while(|&&c| c != 0).map(|&c| c as char).collect();
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| Error::Damaged(format!("bad number field {s:?}")))
}

fn checksum_ok(h: &[u8]) -> bool {
    let Ok(stored) = number(&h[148..156]) else { return false };
    let sum: u64 = h.iter().enumerate().map(|(i, &x)| if (148..156).contains(&i) { 32 } else { x as u64 }).sum();
    stored == sum
}

/// Parse PAX records (`<len> key=value\n`).
pub fn parse_pax(mut b: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let Some(sp) = b.iter().position(|&c| c == b' ') else { break };
        let Some(len) = std::str::from_utf8(&b[..sp]).ok().and_then(|s| s.parse::<usize>().ok()) else { break };
        if len <= sp + 1 || len > b.len() {
            break;
        }
        let rec = &b[sp + 1..len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&c| c == b'=') {
            out.push((String::from_utf8_lossy(&rec[..eq]).into_owned(), String::from_utf8_lossy(&rec[eq + 1..]).into_owned()));
        }
        b = &b[len..];
    }
    out
}

/// Streams entries out of a tar.
pub struct TarReader<R: Read> {
    inner: R,
    /// Data bytes of the current entry not read yet, plus its padding.
    left: u64,
    pad: u64,
    done: bool,
}

impl<R: Read> TarReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, left: 0, pad: 0, done: false }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    fn skip(&mut self, mut n: u64) -> Result<()> {
        // Wrap the inner reader in `Checked` so long skips stop on cancel.
        let mut buf = [0u8; 16 * 1024];
        while n > 0 {
            let want = buf.len().min(n as usize);
            let got = self.inner.read(&mut buf[..want]).map_err(damaged)?;
            if got == 0 {
                return Err(Error::Damaged("the archive ends early".into()));
            }
            n -= got as u64;
        }
        Ok(())
    }

    fn block(&mut self) -> Result<Option<[u8; BLOCK]>> {
        let mut h = [0u8; BLOCK];
        let mut n = 0;
        while n < BLOCK {
            let got = self.inner.read(&mut h[n..]).map_err(damaged)?;
            if got == 0 {
                return if n == 0 { Ok(None) } else { Err(Error::Damaged("the archive ends inside a header".into())) };
            }
            n += got;
        }
        Ok(Some(h))
    }

    /// One extension record; `used` counts the bytes of every record of this entry so far.
    fn read_meta(&mut self, size: u64, used: &mut u64) -> Result<Vec<u8>> {
        *used = used.checked_add(size).filter(|&u| u <= MAX_META).ok_or_else(|| Error::Damaged("header records too large".into()))?;
        let mut v = vec![0u8; size as usize];
        self.inner.read_exact(&mut v).map_err(damaged)?;
        self.skip(padding(size))?;
        Ok(v)
    }

    /// The next entry (skipping what was not read of the previous one); `None` at the end.
    pub fn next_entry(&mut self) -> Result<Option<Header>> {
        if self.done {
            return Ok(None);
        }
        let (left, pad) = (self.left, self.pad);
        self.left = 0;
        self.pad = 0;
        self.skip(left)?;
        self.skip(pad)?;
        let mut long_name: Option<String> = None;
        let mut long_link: Option<String> = None;
        let mut pax: Vec<(String, String)> = Vec::new();
        let mut meta_used = 0u64;
        let mut meta_headers = 0u32;
        loop {
            let Some(h) = self.block()? else {
                self.done = true;
                return Ok(None);
            };
            if h.iter().all(|&c| c == 0) {
                // End marker (two zero blocks; one is enough to stop).
                self.done = true;
                return Ok(None);
            }
            if !checksum_ok(&h) {
                return Err(Error::Damaged("bad header checksum".into()));
            }
            let size = number(&h[124..136])?;
            let typ = h[156];
            if matches!(typ, b'L' | b'K' | b'x' | b'g') {
                meta_headers += 1;
                if meta_headers > MAX_META_HEADERS {
                    return Err(Error::Damaged("too many extension headers".into()));
                }
            }
            match typ {
                b'L' => {
                    long_name = Some(text(&self.read_meta(size, &mut meta_used)?));
                    continue;
                }
                b'K' => {
                    long_link = Some(text(&self.read_meta(size, &mut meta_used)?));
                    continue;
                }
                b'x' => {
                    pax.extend(parse_pax(&self.read_meta(size, &mut meta_used)?));
                    continue;
                }
                b'g' => {
                    // Global PAX header: nothing in it matters for writing files.
                    self.read_meta(size, &mut meta_used)?;
                    continue;
                }
                _ => {}
            }
            let mut name = text(&h[0..100]);
            if &h[257..262] == b"ustar" {
                let prefix = text(&h[345..500]);
                if !prefix.is_empty() {
                    name = format!("{prefix}/{name}");
                }
            }
            let mut link = text(&h[157..257]);
            let mut size = size;
            let mut mtime = number(&h[136..148]).unwrap_or(0) as i64;
            if let Some(n) = long_name.take() {
                name = n;
            }
            if let Some(l) = long_link.take() {
                link = l;
            }
            for (k, v) in &pax {
                match k.as_str() {
                    "path" => name = v.clone(),
                    "linkpath" => link = v.clone(),
                    "size" => size = v.parse().map_err(|_| Error::Damaged("bad PAX size".into()))?,
                    "mtime" => mtime = v.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(mtime),
                    _ => {}
                }
            }
            if name.len() > MAX_PATH || link.len() > MAX_PATH {
                return Err(Error::Damaged("a member name is too long".into()));
            }
            let mode = number(&h[100..108]).unwrap_or(0o644) as u32;
            let kind = match typ {
                b'0' | 0 | b'7' => {
                    if name.ends_with('/') && size == 0 {
                        Kind::Dir
                    } else {
                        Kind::File
                    }
                }
                b'5' => Kind::Dir,
                b'2' => Kind::Symlink(link),
                b'1' => Kind::Hardlink(link),
                b'3' | b'4' => Kind::Special(Special::Device),
                b'6' => Kind::Special(Special::Fifo),
                _ => Kind::Other,
            };
            // Only regular files carry data; GNU sparse and others are skipped whole.
            let data = match kind {
                Kind::File | Kind::Other => size,
                _ => 0,
            };
            self.left = data;
            self.pad = padding(data);
            if kind == Kind::Other && typ == b'S' {
                return Err(Error::Unsupported("GNU sparse files".into()));
            }
            return Ok(Some(Header { name, size: data, mode, mtime, kind }));
        }
    }

    /// The data of the current entry, exactly its size.
    pub fn data(&mut self) -> EntryData<'_, R> {
        EntryData { r: self }
    }
}

/// Zero bytes after `n` data bytes up to the next block.
fn padding(n: u64) -> u64 {
    (BLOCK as u64 - n % BLOCK as u64) % BLOCK as u64
}

fn damaged(e: io::Error) -> Error {
    if crate::is_cancel(&e) {
        Error::Cancelled
    } else if e.kind() == io::ErrorKind::InvalidData || e.kind() == io::ErrorKind::UnexpectedEof {
        Error::Damaged(e.to_string())
    } else {
        Error::Io(e)
    }
}

/// Reader over one entry's data.
pub struct EntryData<'a, R: Read> {
    r: &'a mut TarReader<R>,
}

impl<R: Read> Read for EntryData<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.r.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.r.left.min(usize::MAX as u64) as usize);
        let n = self.r.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the archive ends inside a file"));
        }
        self.r.left -= n as u64;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Writes a tar stream.
pub struct TarWriter<W: Write> {
    out: W,
}

fn put_str(h: &mut [u8], at: usize, len: usize, s: &[u8]) {
    let n = s.len().min(len);
    h[at..at + n].copy_from_slice(&s[..n]);
}

fn put_octal(h: &mut [u8], at: usize, len: usize, v: u64) {
    let s = format!("{v:0width$o}", width = len - 1);
    put_str(h, at, len - 1, s.as_bytes());
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    // The length counts itself; find the fixed point.
    let base = key.len() + value.len() + 3;
    let mut len = base + 1;
    while len != base + len.to_string().len() {
        len = base + len.to_string().len();
    }
    format!("{len} {key}={value}\n").into_bytes()
}

impl<W: Write> TarWriter<W> {
    pub fn new(out: W) -> Self {
        Self { out }
    }

    fn header(&mut self, name: &str, typ: u8, size: u64, mode: u32, mtime: i64, link: &str) -> Result<()> {
        let mut pax = Vec::new();
        let ascii = |s: &str| s.is_ascii();
        if name.len() > 100 || !ascii(name) {
            pax.extend(pax_record("path", name));
        }
        if link.len() > 100 || !ascii(link) {
            pax.extend(pax_record("linkpath", link));
        }
        if size > 0o77777777777 {
            pax.extend(pax_record("size", &size.to_string()));
        }
        if !pax.is_empty() {
            let pname = format!("PaxHeaders/{}", name.rsplit('/').next().unwrap_or(name));
            let short: String = pname.chars().filter(char::is_ascii).take(99).collect();
            self.raw_header(&short, b'x', pax.len() as u64, 0o644, mtime, "")?;
            self.out.write_all(&pax)?;
            self.pad(pax.len() as u64)?;
        }
        let short_name: String = name.chars().filter(char::is_ascii).collect::<String>();
        let short_link: String = link.chars().filter(char::is_ascii).collect::<String>();
        self.raw_header(&short_name, typ, size.min(0o77777777777), mode, mtime, &short_link)
    }

    fn raw_header(&mut self, name: &str, typ: u8, size: u64, mode: u32, mtime: i64, link: &str) -> Result<()> {
        let mut h = [0u8; BLOCK];
        put_str(&mut h, 0, 100, name.as_bytes());
        put_octal(&mut h, 100, 8, (mode & 0o777) as u64);
        put_octal(&mut h, 108, 8, 0);
        put_octal(&mut h, 116, 8, 0);
        put_octal(&mut h, 124, 12, size);
        put_octal(&mut h, 136, 12, mtime.max(0) as u64);
        h[148..156].copy_from_slice(b"        ");
        h[156] = typ;
        put_str(&mut h, 157, 100, link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u64 = h.iter().map(|&c| c as u64).sum();
        let s = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(s.as_bytes());
        self.out.write_all(&h)?;
        Ok(())
    }

    fn pad(&mut self, n: u64) -> Result<()> {
        let p = (BLOCK as u64 - n % BLOCK as u64) % BLOCK as u64;
        self.out.write_all(&vec![0u8; p as usize])?;
        Ok(())
    }

    /// A regular file of exactly `size` bytes from `data`.
    pub fn append_file(&mut self, name: &str, mode: u32, mtime: i64, size: u64, data: &mut dyn Read) -> Result<()> {
        self.header(name, b'0', size, mode, mtime, "")?;
        let n = io::copy(&mut data.take(size), &mut self.out)?;
        if n != size {
            return Err(Error::Refused(format!("{name} changed while it was being packed")));
        }
        self.pad(size)
    }

    pub fn append_dir(&mut self, name: &str, mode: u32, mtime: i64) -> Result<()> {
        let n = if name.ends_with('/') { name.to_string() } else { format!("{name}/") };
        self.header(&n, b'5', 0, mode, mtime, "")
    }

    pub fn append_symlink(&mut self, name: &str, target: &str, mtime: i64) -> Result<()> {
        self.header(name, b'2', 0, 0o777, mtime, target)
    }

    /// A hardlink to an earlier member.
    pub fn append_hardlink(&mut self, name: &str, target: &str, mtime: i64) -> Result<()> {
        self.header(name, b'1', 0, 0o644, mtime, target)
    }

    /// The end marker; returns the inner writer.
    pub fn finish(mut self) -> Result<W> {
        self.out.write_all(&[0u8; BLOCK * 2])?;
        self.out.flush()?;
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let mut w = TarWriter::new(Vec::new());
        w.append_dir("Звіт_2026", 0o755, 1_700_000_000).unwrap();
        w.append_file("Звіт_2026/їжак ґанок є.txt", 0o644, 1_700_000_001, 5, &mut &b"hello"[..]).unwrap();
        let long = format!("{}/deep.txt", "d".repeat(150));
        w.append_file(&long, 0o4755, 5, 3, &mut &b"abc"[..]).unwrap();
        w.append_symlink("link", "Звіт_2026/їжак ґанок є.txt", 7).unwrap();
        w.append_file("empty", 0o600, 0, 0, &mut &b""[..]).unwrap();
        w.finish().unwrap()
    }

    #[test]
    fn round_trip_with_pax_names_links_and_modes() {
        let bytes = sample();
        assert_eq!(bytes.len() % 512, 0);
        let mut r = TarReader::new(&bytes[..]);
        let mut seen = Vec::new();
        while let Some(h) = r.next_entry().unwrap() {
            let mut data = Vec::new();
            r.data().read_to_end(&mut data).unwrap();
            seen.push((h, data));
        }
        assert_eq!(seen.len(), 5);
        assert_eq!(seen[0].0.kind, Kind::Dir);
        assert_eq!(seen[1].0.name, "Звіт_2026/їжак ґанок є.txt");
        assert_eq!((seen[1].0.mtime, seen[1].1.as_slice()), (1_700_000_001, &b"hello"[..]));
        assert!(seen[2].0.name.ends_with("/deep.txt") && seen[2].0.name.len() > 150);
        assert_eq!(seen[2].0.mode, 0o755, "setuid not written");
        assert_eq!(seen[3].0.kind, Kind::Symlink("Звіт_2026/їжак ґанок є.txt".into()));
        assert_eq!(seen[4].0.size, 0);
    }

    #[test]
    fn interop_with_system_tar() {
        let dir = std::env::temp_dir().join(format!("nfua-arc-tar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.tar");
        std::fs::write(&f, sample()).unwrap();
        let out = std::process::Command::new("tar").arg("-tf").arg(&f).env("LC_ALL", "C.UTF-8").output();
        if let Ok(out) = out {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let list = String::from_utf8_lossy(&out.stdout);
            assert!(list.contains("Звіт_2026/їжак ґанок є.txt"), "{list}");
            assert!(list.contains("/deep.txt"));
            // And the other way: a GNU tar made by the system tool reads back.
            let src = dir.join("src");
            std::fs::create_dir_all(src.join("ї")).unwrap();
            std::fs::write(src.join("ї").join("f.txt"), "data").unwrap();
            std::fs::write(src.join("x".repeat(120)), "long").unwrap();
            let g = dir.join("g.tar");
            let st = std::process::Command::new("tar").args(["--format=gnu", "-cf"]).arg(&g).arg("-C").arg(&src).arg(".").status().unwrap();
            assert!(st.success());
            let bytes = std::fs::read(&g).unwrap();
            let mut r = TarReader::new(&bytes[..]);
            let mut names = Vec::new();
            while let Some(h) = r.next_entry().unwrap() {
                names.push(h.name);
            }
            assert!(names.iter().any(|n| n.ends_with(&"x".repeat(120))), "{names:?}");
            assert!(names.iter().any(|n| n.ends_with("ї/f.txt")), "{names:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A raw extension record (`typ` = `x`, `L`, ...) with its data and padding.
    fn meta_record(w: &mut TarWriter<Vec<u8>>, typ: u8, data: &[u8]) {
        w.raw_header("ext", typ, data.len() as u64, 0o644, 0, "").unwrap();
        w.out.extend_from_slice(data);
        w.pad(data.len() as u64).unwrap();
    }

    fn first_entry(bytes: Vec<u8>) -> Result<Option<Header>> {
        TarReader::new(&bytes[..]).next_entry()
    }

    #[test]
    fn extension_headers_are_bounded_per_entry() {
        // Two 40 KiB PAX records in front of one entry: over the 64 KiB budget.
        let mut w = TarWriter::new(Vec::new());
        let big = pax_record("comment", &"c".repeat(40 * 1024));
        meta_record(&mut w, b'x', &big);
        meta_record(&mut w, b'x', &big);
        w.append_file("f", 0o644, 0, 1, &mut &b"x"[..]).unwrap();
        assert!(matches!(first_entry(w.finish().unwrap()), Err(Error::Damaged(_))));
        // One record over the budget on its own.
        let mut w = TarWriter::new(Vec::new());
        meta_record(&mut w, b'g', &vec![b'g'; MAX_META as usize + 1]);
        assert!(matches!(first_entry(w.finish().unwrap()), Err(Error::Damaged(_))));
        // An endless chain of empty records.
        let mut w = TarWriter::new(Vec::new());
        for _ in 0..=MAX_META_HEADERS {
            meta_record(&mut w, b'x', b"");
        }
        assert!(matches!(first_entry(w.finish().unwrap()), Err(Error::Damaged(_))));
        // Just under the budget is fine.
        let mut w = TarWriter::new(Vec::new());
        meta_record(&mut w, b'x', &pax_record("comment", &"c".repeat(60 * 1024)));
        w.append_file("f", 0o644, 0, 1, &mut &b"x"[..]).unwrap();
        assert_eq!(first_entry(w.finish().unwrap()).unwrap().unwrap().name, "f");
    }

    #[test]
    fn names_over_the_path_limit_are_refused_while_parsing() {
        let mut w = TarWriter::new(Vec::new());
        meta_record(&mut w, b'L', "n".repeat(MAX_PATH + 1).as_bytes());
        w.append_file("f", 0o644, 0, 1, &mut &b"x"[..]).unwrap();
        assert!(matches!(first_entry(w.finish().unwrap()), Err(Error::Damaged(_))));
        let mut w = TarWriter::new(Vec::new());
        w.append_symlink("l", &"t".repeat(MAX_PATH + 1), 0).unwrap();
        assert!(matches!(first_entry(w.finish().unwrap()), Err(Error::Damaged(_))));
        let mut w = TarWriter::new(Vec::new());
        w.append_file(&"d/".repeat(MAX_PATH / 2 - 1), 0o644, 0, 0, &mut &b""[..]).unwrap();
        assert!(first_entry(w.finish().unwrap()).is_ok(), "4094 bytes still fit");
    }

    #[test]
    fn huge_declared_sizes_do_not_overflow() {
        let mut w = TarWriter::new(Vec::new());
        meta_record(&mut w, b'x', &pax_record("size", &u64::MAX.to_string()));
        w.raw_header("f", b'0', 0, 0o644, 0, "").unwrap();
        let bytes = w.finish().unwrap();
        let mut r = TarReader::new(&bytes[..]);
        let h = r.next_entry().unwrap().unwrap();
        assert_eq!(h.size, u64::MAX);
        assert!(matches!(r.next_entry(), Err(Error::Damaged(_))), "skipping it runs out of archive");
        assert_eq!(padding(u64::MAX), 1);
    }

    #[test]
    fn damaged_and_hostile_input_never_panics() {
        let good = sample();
        assert!(TarReader::new(&good[..1536]).next_entry().is_ok(), "PAX record + header fit");
        let mut r = TarReader::new(&good[..1200]);
        let mut err = false;
        for _ in 0..5 {
            match r.next_entry() {
                Ok(Some(_)) => {
                    let mut v = Vec::new();
                    if r.data().read_to_end(&mut v).is_err() {
                        err = true;
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    err = true;
                    break;
                }
            }
        }
        assert!(err, "a cut archive is reported");
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        for i in 0..2000 {
            let mut b = good.clone();
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x as usize) % b.len();
                b[at] ^= (x >> 32) as u8 | 1;
            }
            let mut r = TarReader::new(&b[..]);
            for _ in 0..20 {
                match r.next_entry() {
                    Ok(Some(_)) => {
                        let _ = r.data().read_to_end(&mut Vec::new());
                    }
                    _ => break,
                }
            }
            let _ = i;
        }
        // Bad checksum.
        let mut b = good.clone();
        b[0] ^= 1;
        assert!(matches!(TarReader::new(&b[..]).next_entry(), Err(Error::Damaged(_))));
        assert_eq!(parse_pax(b"30 path=a\n"), vec![]);
        assert_eq!(parse_pax(b"10 path=a\n"), vec![("path".into(), "a".into())]);
        assert_eq!(pax_record("path", "a"), b"9 path=a\n");
        assert_eq!(pax_record("path", &"x".repeat(95)).len(), 105, "3-digit length counts itself");
    }
}
