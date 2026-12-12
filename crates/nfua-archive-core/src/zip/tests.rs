//! Round trips, encryption, ZIP64, interop with the system tools, and hostile input.

use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::write::{AesField, RawMember};
use super::zipcrypto::ZipCrypto;
use super::*;

/// A per-test directory under the system temp dir, removed at the end.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("nfua-zip-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Half text-like (compresses), half noise (does not).
fn mixed(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = XorShift(seed);
    let text = "Звіт про їжака, ґанок і є. The quick brown fox jumps over the lazy dog. ".as_bytes();
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        if (v.len() / 4096) % 2 == 0 {
            let take = (len - v.len()).min(text.len());
            v.extend_from_slice(&text[..take]);
        } else {
            v.push(rng.next() as u8);
        }
    }
    v
}

fn meta(mode: u32) -> EntryMeta {
    EntryMeta { mode, mtime: 1_765_000_000 }
}

fn read_member(ar: &ZipArchive, i: usize, pw: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut r = ar.reader(i, pw)?;
    let mut out = Vec::new();
    r.read_to_end(&mut out).map_err(error_from_io)?;
    Ok(out)
}

fn find(ar: &ZipArchive, name: &str) -> usize {
    ar.entries().iter().position(|e| e.name == name).unwrap_or_else(|| panic!("no member {name}"))
}

fn add_file(w: &mut ZipWriter<File>, name: &str, data: &[u8], mode: u32, pw: Option<&[u8]>) {
    let p = prepare(&mut Cursor::new(data), 6, pw).unwrap();
    w.add_prepared(name, meta(mode), p).unwrap();
}

/// The program runs here; tests that need it are skipped quietly otherwise.
fn have(tool: &str) -> bool {
    Command::new(tool).arg("-h").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

fn run(cmd: &mut Command, stdin: Option<&str>) -> (bool, String) {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    {
        let mut input = child.stdin.take().unwrap();
        if let Some(s) = stdin {
            let _ = input.write_all(s.as_bytes());
        }
    }
    let out = child.wait_with_output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn unzip_ok(path: &Path) {
    if have("unzip") {
        let (ok, text) = run(Command::new("unzip").arg("-tq").arg(path), None);
        assert!(ok, "unzip -tq failed: {text}");
    }
}

fn sevenz_ok(path: &Path, password: Option<&str>) {
    if have("7z") {
        let stdin = password.map(|p| format!("{p}\n"));
        let (ok, text) = run(Command::new("7z").arg("t").arg("-bd").arg(path), stdin.as_deref());
        assert!(ok && text.contains("Everything is Ok"), "7z t failed: {text}");
    }
}

const UKR: &str = "Звіт_2026/їжак ґанок є.txt";
const EMOJI: &str = "🦔🇺🇦 нотатки 📦.txt";

fn long_name() -> String {
    // 127 two-byte letters and one ASCII byte: 255 bytes.
    let n = format!("{}a", "ї".repeat(127));
    assert_eq!(n.len(), 255);
    n
}

#[test]
fn round_trip_plain() {
    let dir = TempDir::new("plain");
    let path = dir.path("a.zip");
    let big = mixed(2 * 1024 * 1024 + 123, 7);
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    add_file(&mut w, "empty.txt", b"", 0o644, None);
    add_file(&mut w, "one.bin", b"x", 0o600, None);
    add_file(&mut w, "big.bin", &big, 0o644, None);
    w.add_dir("Звіт_2026", meta(0o755)).unwrap();
    add_file(&mut w, UKR, "привіт".as_bytes(), 0o644, None);
    add_file(&mut w, EMOJI, b"emoji", 0o644, None);
    add_file(&mut w, &long_name(), b"long", 0o644, None);
    add_file(&mut w, "suid", b"#!/bin/sh\n", 0o4755, None);
    w.add_symlink("link", UKR, meta(0o777)).unwrap();
    w.add_stream("streamed.bin", meta(0o640), &mut Cursor::new(&big), 6, None).unwrap();
    w.add_stream("streamed-stored.bin", meta(0o640), &mut Cursor::new(b"abc"), 0, None).unwrap();
    w.finish().unwrap();

    let ar = ZipArchive::open(&path).unwrap();
    assert_eq!(ar.entries().len(), 11);
    assert!(!ar.overlapping());
    for (name, want) in [
        ("empty.txt", &b""[..]),
        ("one.bin", b"x"),
        ("big.bin", &big),
        (UKR, "привіт".as_bytes()),
        (EMOJI, b"emoji"),
        (&long_name(), b"long"),
        ("streamed.bin", &big),
        ("streamed-stored.bin", b"abc"),
    ] {
        let i = find(&ar, name);
        assert_eq!(read_member(&ar, i, None).unwrap(), want, "{name}");
        assert_eq!(ar.entries()[i].mtime, 1_765_000_000);
        assert!(!ar.entries()[i].encrypted);
    }
    let big_e = &ar.entries()[find(&ar, "big.bin")];
    assert_eq!(big_e.method, 8);
    assert!(big_e.packed < big_e.size);
    assert_eq!(ar.entries()[find(&ar, "one.bin")].mode, Some(0o100_600));
    assert_eq!(ar.entries()[find(&ar, "suid")].mode, Some(0o100_755));
    let d = &ar.entries()[find(&ar, "Звіт_2026/")];
    assert!(d.is_dir && !d.is_symlink);
    assert_eq!(d.mode, Some(0o040_755));
    let l = find(&ar, "link");
    assert!(ar.entries()[l].is_symlink);
    assert_eq!(read_member(&ar, l, None).unwrap(), UKR.as_bytes());
    assert!(matches!(ar.reader(99, None), Err(Error::Refused(_))));

    unzip_ok(&path);
    sevenz_ok(&path, None);
}

#[test]
fn readers_run_on_threads() {
    let dir = TempDir::new("threads");
    let path = dir.path("t.zip");
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    let parts: Vec<Vec<u8>> = (0..8).map(|k| mixed(100_000 + k * 777, k as u64 + 1)).collect();
    for (k, p) in parts.iter().enumerate() {
        add_file(&mut w, &format!("f{k}"), p, 0o644, None);
    }
    w.finish().unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    std::thread::scope(|s| {
        for (k, p) in parts.iter().enumerate() {
            let ar = &ar;
            s.spawn(move || assert_eq!(&read_member(ar, k, None).unwrap(), p));
        }
    });
}

#[test]
fn aes_round_trip_and_failures() {
    let dir = TempDir::new("aes");
    let path = dir.path("aes.zip");
    let data = mixed(300_000, 3);
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    add_file(&mut w, "secret.bin", &data, 0o644, Some(b"pass"));
    add_file(&mut w, "tiny.txt", b"x", 0o644, Some(b"pass"));
    w.add_stream("streamed.bin", meta(0o644), &mut Cursor::new(&data), 6, Some(b"pass")).unwrap();
    w.finish().unwrap();

    let ar = ZipArchive::open(&path).unwrap();
    for e in ar.entries() {
        assert!(e.encrypted);
        assert_eq!(e.method, 99);
        assert_eq!(e.crc, 0);
    }
    assert_eq!(ar.entries()[0].aes_method, Some(8));
    assert_eq!(ar.entries()[1].aes_method, Some(0));
    assert_eq!(read_member(&ar, 0, Some(b"pass")).unwrap(), data);
    assert_eq!(read_member(&ar, 1, Some(b"pass")).unwrap(), b"x");
    assert_eq!(read_member(&ar, 2, Some(b"pass")).unwrap(), data);
    for i in 0..3 {
        assert!(matches!(ar.reader(i, Some(b"wrong")), Err(Error::WrongPassword)));
        assert!(matches!(ar.reader(i, None), Err(Error::WrongPassword)));
    }
    sevenz_ok(&path, Some("pass"));

    // One flipped ciphertext byte: the tag check fails.
    let mut bytes = fs::read(&path).unwrap();
    let e = &ar.entries()[0];
    let at = (e.header_offset + 30 + "secret.bin".len() as u64 + 11 + 9 + 18 + 5000) as usize;
    bytes[at] ^= 0x01;
    let bad = dir.path("bad.zip");
    fs::write(&bad, &bytes).unwrap();
    let ar = ZipArchive::open(&bad).unwrap();
    assert!(matches!(read_member(&ar, 0, Some(b"pass")), Err(Error::Damaged(_))));
}

#[test]
fn aes_128_and_192_are_read() {
    let dir = TempDir::new("aes-small");
    let path = dir.path("aes.zip");
    let data = mixed(50_000, 11);
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    for (strength, version, name) in [(1u8, 1u16, "a128.bin"), (2, 2, "a192.bin")] {
        let mut deflated = Vec::new();
        let mut enc = flate2::write::DeflateEncoder::new(&mut deflated, flate2::Compression::new(6));
        enc.write_all(&data).unwrap();
        enc.finish().unwrap();
        let salt = vec![strength; aes::salt_len(strength).unwrap()];
        let framed = aes::seal(&mut deflated, b"pw", &salt, strength).unwrap();
        let m = RawMember {
            external: 0o100_644 << 16,
            data: &framed,
            crc: crc32fast::hash(&data),
            size: data.len() as u64,
            method: 8,
            aes: Some(AesField { version, strength, method: 8 }),
        };
        w.inner.add_raw(name, meta(0o644), m).unwrap();
    }
    w.finish().unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    assert_eq!(ar.entries()[0].crc, crc32fast::hash(&data));
    assert_eq!(read_member(&ar, 0, Some(b"pw")).unwrap(), data);
    assert_eq!(read_member(&ar, 1, Some(b"pw")).unwrap(), data);
    assert!(matches!(ar.reader(0, Some(b"pW")), Err(Error::WrongPassword)));
    sevenz_ok(&path, Some("pw"));
}

// --- Raw archives built byte by byte -------------------------------------------------------

struct RawEntry<'a> {
    name: &'a [u8],
    flags: u16,
    method: u16,
    crc: u32,
    packed: u32,
    size: u32,
    time: u16,
}

fn raw_local(e: &RawEntry<'_>) -> Vec<u8> {
    let mut h = b"PK\x03\x04".to_vec();
    for v in [20u16, e.flags, e.method, e.time, 0x5b21] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    for v in [e.crc, e.packed, e.size] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes());
    h.extend_from_slice(e.name);
    h
}

fn raw_central(e: &RawEntry<'_>, offset: u32) -> Vec<u8> {
    let mut h = b"PK\x01\x02".to_vec();
    for v in [20u16, 20, e.flags, e.method, e.time, 0x5b21] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    for v in [e.crc, e.packed, e.size] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    for v in [e.name.len() as u16, 0, 0, 0, 0] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(&offset.to_le_bytes());
    h.extend_from_slice(e.name);
    h
}

fn raw_end(count: u16, cd_size: u32, cd_off: u32) -> Vec<u8> {
    let mut h = b"PK\x05\x06".to_vec();
    for v in [0u16, 0, count, count] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&cd_size.to_le_bytes());
    h.extend_from_slice(&cd_off.to_le_bytes());
    h.extend_from_slice(&0u16.to_le_bytes());
    h
}

fn stored(name: &[u8], data: &[u8]) -> RawEntry<'static> {
    let name: &'static [u8] = Box::leak(name.to_vec().into_boxed_slice());
    RawEntry {
        name,
        flags: 0,
        method: 0,
        crc: crc32fast::hash(data),
        packed: data.len() as u32,
        size: data.len() as u32,
        time: 0x6000,
    }
}

#[test]
fn zipcrypto_is_read() {
    let dir = TempDir::new("zipcrypto");
    let plain = b"traditional encryption, read only";
    let crc = crc32fast::hash(plain);
    let mut body = [9u8, 8, 7, 6, 5, 4, 3, 2, 1, 0, 0, (crc >> 24) as u8].to_vec();
    body.extend_from_slice(plain);
    ZipCrypto::new(b"old").encrypt(&mut body);
    let mut e = stored(b"old.txt", plain);
    e.flags = 1;
    e.packed = body.len() as u32;
    let mut file = raw_local(&e);
    file.extend_from_slice(&body);
    let cd = raw_central(&e, 0);
    let cd_off = file.len() as u32;
    file.extend_from_slice(&cd);
    file.extend_from_slice(&raw_end(1, cd.len() as u32, cd_off));
    let path = dir.path("zc.zip");
    fs::write(&path, &file).unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    assert!(ar.entries()[0].encrypted);
    assert_eq!(read_member(&ar, 0, Some(b"old")).unwrap(), plain);
    assert!(matches!(ar.reader(0, Some(b"new")), Err(Error::WrongPassword)));
    assert!(matches!(ar.reader(0, None), Err(Error::WrongPassword)));
}

#[test]
fn dos_names_and_prefix() {
    let dir = TempDir::new("dos");
    // "Їжак.txt" in CP866, no UTF-8 flag; a stub of junk in front of the archive.
    let name = [0xf4, 0xa6, 0xa0, 0xaa, b'.', b't', b'x', b't'];
    let data = b"cyrillic dos name";
    let e = stored(&name, data);
    let prefix = vec![0x90u8; 1000];
    let mut file = prefix.clone();
    file.extend_from_slice(&raw_local(&e));
    file.extend_from_slice(data);
    let cd = raw_central(&e, 0);
    let cd_off = (file.len() - prefix.len()) as u32;
    file.extend_from_slice(&cd);
    file.extend_from_slice(&raw_end(1, cd.len() as u32, cd_off));
    let path = dir.path("dos.zip");
    fs::write(&path, &file).unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    assert_eq!(ar.entries()[0].name, "Їжак.txt");
    assert_eq!(ar.entries()[0].header_offset, 1000);
    assert_eq!(read_member(&ar, 0, None).unwrap(), data);
}

#[test]
fn overlapping_members_are_flagged() {
    let dir = TempDir::new("overlap");
    // The outer member's stored data holds the inner member, header and all.
    let inner_data = b"kernel kernel kernel";
    let inner = stored(b"k2", inner_data);
    let mut outer_data = raw_local(&inner);
    outer_data.extend_from_slice(inner_data);
    let outer = stored(b"k", &outer_data);
    let mut file = raw_local(&outer);
    let inner_off = file.len() as u32;
    file.extend_from_slice(&outer_data);
    let mut cd = raw_central(&outer, 0);
    cd.extend_from_slice(&raw_central(&inner, inner_off));
    let cd_off = file.len() as u32;
    file.extend_from_slice(&cd);
    file.extend_from_slice(&raw_end(2, cd.len() as u32, cd_off));
    let path = dir.path("overlap.zip");
    fs::write(&path, &file).unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    assert!(ar.overlapping());
    assert_eq!(read_member(&ar, 1, None).unwrap(), inner_data);
    assert_eq!(read_member(&ar, 0, None).unwrap(), outer_data);
}

#[test]
fn local_name_mismatch_is_damaged() {
    let dir = TempDir::new("mismatch");
    let data = b"data";
    let local = stored(b"a.txt", data);
    let central = stored(b"b.txt", data);
    let mut file = raw_local(&local);
    file.extend_from_slice(data);
    let cd = raw_central(&central, 0);
    let cd_off = file.len() as u32;
    file.extend_from_slice(&cd);
    file.extend_from_slice(&raw_end(1, cd.len() as u32, cd_off));
    let path = dir.path("m.zip");
    fs::write(&path, &file).unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    assert!(!ar.overlapping());
    assert!(matches!(ar.reader(0, None), Err(Error::Damaged(_))));
}

#[test]
fn wrong_sizes_and_crc_are_damaged() {
    let dir = TempDir::new("sizes");
    let data = b"0123456789";
    let mut cases = Vec::new();
    // Declared smaller than the data, a bad CRC.
    let mut short = stored(b"s", data);
    short.size = 5;
    cases.push(short);
    let mut bad_crc = stored(b"c", data);
    bad_crc.crc ^= 1;
    cases.push(bad_crc);
    for (k, e) in cases.iter().enumerate() {
        let mut file = raw_local(e);
        file.extend_from_slice(data);
        let cd = raw_central(e, 0);
        let cd_off = file.len() as u32;
        file.extend_from_slice(&cd);
        file.extend_from_slice(&raw_end(1, cd.len() as u32, cd_off));
        let path = dir.path(&format!("{k}.zip"));
        fs::write(&path, &file).unwrap();
        let ar = ZipArchive::open(&path).unwrap();
        assert!(matches!(read_member(&ar, 0, None), Err(Error::Damaged(_))), "case {k}");
    }
}

#[test]
fn limits_are_refused() {
    let dir = TempDir::new("limits");
    // A directory claimed to be 100 MiB.
    let path = dir.path("big-cd.zip");
    fs::write(&path, raw_end(1, 100 << 20, 0)).unwrap();
    assert!(matches!(ZipArchive::open(&path), Err(Error::Refused(_))));
    // A ZIP64 end record claiming two million members.
    let mut file = b"PK\x06\x06".to_vec();
    file.extend_from_slice(&44u64.to_le_bytes());
    file.extend_from_slice(&[45, 3, 45, 0]);
    file.extend_from_slice(&[0; 8]);
    file.extend_from_slice(&2_000_000u64.to_le_bytes());
    file.extend_from_slice(&2_000_000u64.to_le_bytes());
    file.extend_from_slice(&0u64.to_le_bytes());
    file.extend_from_slice(&0u64.to_le_bytes());
    file.extend_from_slice(b"PK\x06\x07\0\0\0\0");
    file.extend_from_slice(&0u64.to_le_bytes());
    file.extend_from_slice(&1u32.to_le_bytes());
    file.extend_from_slice(&raw_end(0xffff, u32::MAX, u32::MAX));
    let path = dir.path("many.zip");
    fs::write(&path, &file).unwrap();
    assert!(matches!(ZipArchive::open(&path), Err(Error::Refused(_))));
    // Not an archive at all.
    let path = dir.path("junk.zip");
    fs::write(&path, b"hello").unwrap();
    assert!(matches!(ZipArchive::open(&path), Err(Error::Damaged(_))));
}

#[test]
fn names_are_refused_when_unsafe() {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for bad in ["/abs", "a/../b", "..", "a\0b", ""] {
        let p = prepare(&mut Cursor::new(b"x"), 6, None).unwrap();
        assert!(matches!(w.add_prepared(bad, meta(0o644), p), Err(Error::Refused(_))), "{bad:?}");
        assert!(matches!(w.add_dir(bad, meta(0o755)), Err(Error::Refused(_))), "{bad:?}");
        assert!(matches!(w.add_symlink(bad, "t", meta(0o777)), Err(Error::Refused(_))), "{bad:?}");
    }
}

struct Failing(usize);

impl Read for Failing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0 == 0 {
            return Err(io::Error::other("disk went away"));
        }
        self.0 -= 1;
        buf[0] = b'x';
        Ok(1)
    }
}

#[test]
fn failed_stream_stops_the_writer() {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    assert!(matches!(w.add_stream("a", meta(0o644), &mut Failing(3), 6, None), Err(Error::Io(_))));
    assert!(matches!(w.add_dir("d", meta(0o755)), Err(Error::Refused(_))));
    assert!(matches!(w.finish(), Err(Error::Refused(_))));
}

#[test]
fn prepare_stores_what_does_not_shrink() {
    let noise: Vec<u8> = {
        let mut r = XorShift(99);
        (0..10_000).map(|_| r.next() as u8).collect()
    };
    let p = prepare(&mut Cursor::new(&noise), 9, None).unwrap();
    assert_eq!(p.method, 0);
    assert_eq!(p.data, noise);
    let p = prepare(&mut Cursor::new(vec![b'a'; 10_000]), 9, None).unwrap();
    assert_eq!(p.method, 8);
    let p = prepare(&mut Cursor::new(vec![b'a'; 10_000]), 0, None).unwrap();
    assert_eq!(p.method, 0);
    assert_eq!(p.crc, crc32fast::hash(&[b'a'; 10_000]));
}

#[test]
fn forced_zip64_round_trip() {
    let dir = TempDir::new("zip64");
    let path = dir.path("z64.zip");
    let data = mixed(70_000, 5);
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    w.force_zip64(true);
    add_file(&mut w, "a.bin", &data, 0o644, None);
    w.add_dir("d", meta(0o755)).unwrap();
    add_file(&mut w, "d/ї.txt", b"z", 0o644, None);
    add_file(&mut w, "aes.bin", &data, 0o644, Some(b"pass"));
    w.add_stream("s.bin", meta(0o644), &mut Cursor::new(&data), 6, None).unwrap();
    w.finish().unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.windows(4).any(|w| w == b"PK\x06\x06"));
    assert!(bytes.windows(4).any(|w| w == b"PK\x06\x07"));
    let ar = ZipArchive::open(&path).unwrap();
    assert_eq!(ar.entries().len(), 5);
    assert_eq!(read_member(&ar, 0, None).unwrap(), data);
    assert_eq!(read_member(&ar, 2, None).unwrap(), b"z");
    assert_eq!(read_member(&ar, 3, Some(b"pass")).unwrap(), data);
    assert_eq!(read_member(&ar, 4, None).unwrap(), data);
    // unzip cannot open AES members; test a copy without that one.
    let plain = dir.path("z64-plain.zip");
    let mut w = ZipWriter::new(File::create(&plain).unwrap());
    w.force_zip64(true);
    add_file(&mut w, "a.bin", &data, 0o644, None);
    w.add_dir("d", meta(0o755)).unwrap();
    w.add_stream("s.bin", meta(0o644), &mut Cursor::new(&data), 6, None).unwrap();
    w.finish().unwrap();
    unzip_ok(&plain);
    sevenz_ok(&plain, None);
    sevenz_ok(&path, Some("pass"));
}

#[test]
fn more_than_65535_members() {
    let dir = TempDir::new("many");
    let path = dir.path("many.zip");
    let n = 70_000usize;
    let mut w = ZipWriter::new(io::BufWriter::new(File::create(&path).unwrap()));
    for k in 0..n {
        let body = format!("{k}");
        let p = prepare(&mut Cursor::new(body.as_bytes()), 0, None).unwrap();
        w.add_prepared(&format!("f/{k}"), meta(0o644), p).unwrap();
    }
    w.finish().unwrap().flush().unwrap();
    let ar = ZipArchive::open(&path).unwrap();
    assert_eq!(ar.entries().len(), n);
    assert_eq!(read_member(&ar, 69_999, None).unwrap(), b"69999");
    unzip_ok(&path);
}

/// A synthetic data stream of a given length (same seed, same bytes).
struct Gen {
    left: u64,
    rng: XorShift,
}

impl Read for Gen {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.left as usize).min(8192);
        for (k, b) in buf[..n].iter_mut().enumerate() {
            // Mostly compressible with some noise.
            *b = if k % 16 == 0 { self.rng.next() as u8 } else { b'a' + (k % 23) as u8 };
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[test]
fn stream_70_mib_round_trip() {
    let dir = TempDir::new("stream");
    let path = dir.path("s.zip");
    let len = 70u64 << 20;
    let mut expect = crc32fast::Hasher::new();
    let mut probe = Gen { left: len, rng: XorShift(42) };
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = probe.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        expect.update(&buf[..n]);
    }
    let expect = expect.finalize();
    let mut w = ZipWriter::new(io::BufWriter::new(File::create(&path).unwrap()));
    w.add_stream("big.bin", meta(0o644), &mut Gen { left: len, rng: XorShift(42) }, 1, None).unwrap();
    w.add_stream("big-aes.bin", meta(0o644), &mut Gen { left: 4 << 20, rng: XorShift(43) }, 1, Some(b"pass"))
        .unwrap();
    w.finish().unwrap().flush().unwrap();

    let ar = ZipArchive::open(&path).unwrap();
    let e = &ar.entries()[0];
    assert_eq!((e.size, e.crc, e.method), (len, expect, 8));
    let mut r = ar.reader(0, None).unwrap();
    let mut got = crc32fast::Hasher::new();
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        total += n as u64;
        got.update(&buf[..n]);
    }
    assert_eq!((total, got.finalize()), (len, expect));
    let mut r = ar.reader(1, Some(b"pass")).unwrap();
    assert_eq!(io::copy(&mut r, &mut io::sink()).unwrap(), 4 << 20);

    // unzip cannot open AES members: check a plain copy of the big one.
    let plain = dir.path("plain.zip");
    let mut w = ZipWriter::new(io::BufWriter::new(File::create(&plain).unwrap()));
    w.add_stream("big.bin", meta(0o644), &mut Gen { left: len, rng: XorShift(42) }, 1, None).unwrap();
    w.finish().unwrap().flush().unwrap();
    unzip_ok(&plain);
    sevenz_ok(&path, Some("pass"));
}

/// A small tree to archive with the system tools.
fn make_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    let files = vec![
        ("plain.txt".to_string(), b"hello from the tools\n".to_vec()),
        (UKR.to_string(), "зміст".as_bytes().to_vec()),
        ("data/mixed.bin".to_string(), mixed(200_000, 21)),
        ("data/empty".to_string(), Vec::new()),
    ];
    for (name, body) in &files {
        let p = root.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
    }
    files
}

fn check_tree(zip: &Path, files: &[(String, Vec<u8>)], pw: Option<&[u8]>) {
    let ar = ZipArchive::open(zip).unwrap();
    for (name, body) in files {
        let name = name.strip_prefix("./").unwrap_or(name);
        let i = find(&ar, name);
        assert_eq!(&read_member(&ar, i, pw).unwrap(), body, "{name} in {}", zip.display());
    }
}

#[test]
fn archives_from_the_tools() {
    let dir = TempDir::new("tools");
    let src = dir.path("src");
    fs::create_dir_all(&src).unwrap();
    let files = make_tree(&src);
    std::os::unix::fs::symlink("plain.txt", src.join("link")).unwrap();

    if have("zip") {
        let out = dir.path("info.zip");
        let (ok, text) = run(Command::new("zip").arg("-r").arg("-q").arg("-y").arg(&out).arg(".").current_dir(&src), None);
        assert!(ok, "{text}");
        check_tree(&out, &files, None);
        let ar = ZipArchive::open(&out).unwrap();
        let l = find(&ar, "link");
        assert!(ar.entries()[l].is_symlink);
        assert_eq!(read_member(&ar, l, None).unwrap(), b"plain.txt");
    }
    if have("7z") {
        let out = dir.path("seven.zip");
        let (ok, text) = run(Command::new("7z").args(["a", "-tzip", "-bd", "-y"]).arg(&out).arg(".").current_dir(&src), None);
        assert!(ok, "{text}");
        check_tree(&out, &files, None);

        // Other methods go through the stream codecs (skipped when those are not available).
        for (mm, method) in [("-mm=BZip2", 12u16), ("-mm=XZ", 95)] {
            let out = dir.path(&format!("seven-{method}.zip"));
            let (ok, _) = run(Command::new("7z").args(["a", "-tzip", "-bd", "-y", mm]).arg(&out).arg(".").current_dir(&src), None);
            if !ok {
                continue;
            }
            let ar = ZipArchive::open(&out).unwrap();
            let i = find(&ar, "data/mixed.bin");
            assert_eq!(ar.entries()[i].method, method);
            match read_member(&ar, i, None) {
                Err(Error::Unsupported(_)) => {}
                got => assert_eq!(got.unwrap(), files[2].1, "{mm}"),
            }
        }

        for (mode, file) in [("-mem=AES256", "seven-aes.zip"), ("-mem=AES128", "seven-aes128.zip"), ("-mem=ZipCrypto", "seven-zc.zip")] {
            let out = dir.path(file);
            let (ok, text) = run(
                Command::new("7z").args(["a", "-tzip", "-bd", "-y", mode, "-p"]).arg(&out).arg(".").current_dir(&src),
                Some("pass\npass\n"),
            );
            assert!(ok, "{text}");
            let ar = ZipArchive::open(&out).unwrap();
            assert!(ar.entries().iter().filter(|e| !e.is_dir).all(|e| e.encrypted), "{file}");
            check_tree(&out, &files, Some(b"pass"));
            let i = find(&ar, "data/mixed.bin");
            assert!(matches!(ar.reader(i, Some(b"nope")), Err(Error::WrongPassword)), "{file}");
        }
    }
}

/// Open and read every member; any result is fine, a panic is not.
fn exercise(path: &Path, pw: Option<&[u8]>) {
    if let Ok(ar) = ZipArchive::open(path) {
        let _ = ar.overlapping();
        for i in 0..ar.entries().len() {
            if let Ok(mut r) = ar.reader(i, pw) {
                let _ = io::copy(&mut r.by_ref().take(16 << 20), &mut io::sink());
            }
        }
    }
}

fn small_archive(path: &Path, pw: Option<&[u8]>) -> Vec<u8> {
    let mut w = ZipWriter::new(File::create(path).unwrap());
    add_file(&mut w, "a.txt", &mixed(1500, 1), 0o644, pw);
    w.add_dir("d", meta(0o755)).unwrap();
    add_file(&mut w, "d/ї.bin", &[7u8; 900], 0o644, pw);
    add_file(&mut w, "s.bin", b"stored", 0o644, pw);
    w.add_symlink("l", "a.txt", meta(0o777)).unwrap();
    w.finish().unwrap();
    fs::read(path).unwrap()
}

#[test]
fn hostile_truncation_and_flips() {
    let dir = TempDir::new("hostile");
    let good = dir.path("good.zip");
    let bytes = small_archive(&good, None);
    let bad = dir.path("bad.zip");
    for cut in (0..bytes.len()).step_by(7).chain(bytes.len().saturating_sub(120)..bytes.len()) {
        fs::write(&bad, &bytes[..cut]).unwrap();
        exercise(&bad, None);
    }
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    for _ in 0..2000 {
        let mut b = bytes.clone();
        for _ in 0..1 + rng.next() % 3 {
            let at = (rng.next() % b.len() as u64) as usize;
            b[at] ^= 1 << (rng.next() % 8);
        }
        fs::write(&bad, &b).unwrap();
        exercise(&bad, None);
    }
    // Encrypted members cost a key derivation each, so fewer rounds.
    let aes_path = dir.path("aes.zip");
    let bytes = small_archive(&aes_path, Some(b"pw"));
    for _ in 0..150 {
        let mut b = bytes.clone();
        let at = (rng.next() % b.len() as u64) as usize;
        b[at] ^= 1 << (rng.next() % 8);
        fs::write(&bad, &b).unwrap();
        exercise(&bad, Some(b"pw"));
    }
}

#[test]
fn symlinks_in_password_archives_are_encrypted_too() {
    let dir = TempDir::new("enclink");
    let p = dir.path("l.zip");
    let mut w = ZipWriter::new(File::create(&p).unwrap());
    add_file(&mut w, "a.txt", b"data", 0o644, Some(b"pw"));
    w.add_symlink_encrypted("l", "secret-target-name.txt", meta(0o777), b"pw").unwrap();
    w.finish().unwrap();
    let bytes = fs::read(&p).unwrap();
    assert!(!bytes.windows(22).any(|x| x == b"secret-target-name.txt"), "the target is not stored in clear");
    let ar = ZipArchive::open(&p).unwrap();
    let i = find(&ar, "l");
    assert!(ar.entries()[i].is_symlink && ar.entries()[i].encrypted);
    assert_eq!(read_member(&ar, i, Some(b"pw")).unwrap(), b"secret-target-name.txt");
    assert!(read_member(&ar, i, Some(b"wrong")).is_err());
}
