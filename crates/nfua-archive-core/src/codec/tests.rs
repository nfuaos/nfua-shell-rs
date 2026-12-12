use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use super::*;

const ALL: [Codec; 4] = [Codec::Gzip, Codec::Zstd, Codec::Xz, Codec::Bz2];
const MIB: usize = 1024 * 1024;

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Deterministic mix of text, random bytes, runs and long repeats.
fn sample(len: usize, seed: u64) -> Vec<u8> {
    const WORDS: [&[u8]; 10] =
        [b"archive ", b"the ", b"window ", b"data ", b"block ", b"frame ", b"stream ", b"level ", b"\n", b"0123456789 "];
    let mut rng = XorShift(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut v = Vec::with_capacity(len + 32 * 1024);
    while v.len() < len {
        let n = (rng.next() % 24_000) as usize + 1;
        match rng.next() % 5 {
            0 | 1 => {
                let end = v.len() + n;
                while v.len() < end {
                    v.extend_from_slice(WORDS[(rng.next() % WORDS.len() as u64) as usize]);
                }
            }
            2 => v.extend((0..n).map(|_| rng.next() as u8)),
            3 => {
                let b = rng.next() as u8;
                v.extend(std::iter::repeat_n(b, n));
            }
            _ if v.len() > n => {
                let from = (rng.next() as usize) % (v.len() - n);
                v.extend_from_within(from..from + n);
            }
            _ => v.extend((0..n).map(|_| rng.next() as u8)),
        }
    }
    v.truncate(len);
    v
}

fn opts(level: Level, threads: usize) -> EncodeOptions {
    EncodeOptions { level, threads }
}

/// Compress with odd write sizes so block edges land everywhere.
fn compress(codec: Codec, o: EncodeOptions, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut w = encoder(codec, Box::new(&mut out), o).expect("encoder");
    let sizes = [1usize, 7, 4096, 65_537, 300_001, 13];
    let (mut pos, mut i) = (0, 0);
    while pos < data.len() {
        let n = sizes[i % sizes.len()].min(data.len() - pos);
        w.write_all(&data[pos..pos + n]).expect("write");
        pos += n;
        i += 1;
    }
    w.finish().expect("finish");
    out
}

fn decompress(codec: Codec, data: &[u8]) -> io::Result<Vec<u8>> {
    let mut r = decoder(codec, Box::new(data))?;
    let mut out = Vec::new();
    r.read_to_end(&mut out)?;
    Ok(out)
}

fn expect_damaged(codec: Codec, data: &[u8], what: &str) {
    match decompress(codec, data) {
        Ok(v) => panic!("{} {what}: decoded {} bytes instead of failing", codec.name(), v.len()),
        Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{} {what}: {e}", codec.name()),
    }
}

fn round_trip(codec: Codec) {
    let inputs = [Vec::new(), vec![0x42], sample(3 * MIB, 1)];
    for threads in [1, 4] {
        for level in [Level::Fastest, Level::Normal, Level::Maximum] {
            for input in &inputs {
                let packed = compress(codec, opts(level, threads), input);
                assert_eq!(Codec::from_magic(&packed), Some(codec), "{} magic", codec.name());
                let back = decompress(codec, &packed)
                    .unwrap_or_else(|e| panic!("{} {level:?} t{threads} {}: {e}", codec.name(), input.len()));
                assert!(back == *input, "{} {level:?} t{threads} {} bytes differ", codec.name(), input.len());
            }
        }
    }
}

#[test]
fn codec_round_trip_gzip() {
    round_trip(Codec::Gzip);
}

#[test]
fn codec_round_trip_zstd() {
    round_trip(Codec::Zstd);
}

#[test]
fn codec_round_trip_xz() {
    round_trip(Codec::Xz);
}

#[test]
fn codec_round_trip_bz2() {
    round_trip(Codec::Bz2);
}

#[test]
fn codec_round_trip_store_and_ultra() {
    let input = sample(700 * 1024, 2);
    for codec in ALL {
        for level in [Level::Store, Level::Ultra] {
            let packed = compress(codec, opts(level, 3), &input);
            assert!(decompress(codec, &packed).unwrap() == input, "{} {level:?}", codec.name());
        }
    }
}

#[test]
fn codec_struct_layouts_match_headers() {
    use std::mem::{offset_of, size_of};
    assert_eq!(size_of::<zstd::InBuffer>(), 24);
    assert_eq!(size_of::<zstd::OutBuffer>(), 24);
    assert_eq!(size_of::<xz::LzmaStream>(), 136);
    assert_eq!(offset_of!(xz::LzmaStream, internal), 56);
    assert_eq!(offset_of!(xz::LzmaStream, seek_pos), 96);
    assert_eq!(offset_of!(xz::LzmaStream, reserved_enum1), 128);
    assert_eq!(size_of::<xz::LzmaMt>(), 128);
    assert_eq!(offset_of!(xz::LzmaMt, filters), 24);
    assert_eq!(offset_of!(xz::LzmaMt, check), 32);
    assert_eq!(offset_of!(xz::LzmaMt, memlimit_threading), 64);
    assert_eq!(offset_of!(xz::LzmaMt, memlimit_stop), 72);
    assert_eq!(offset_of!(xz::LzmaMt, reserved_ptr1), 96);
    assert_eq!(size_of::<bz2::BzStream>(), 80);
    assert_eq!(offset_of!(bz2::BzStream, next_out), 24);
    assert_eq!(offset_of!(bz2::BzStream, state), 48);
    assert_eq!(offset_of!(bz2::BzStream, opaque), 72);
}

#[test]
fn codec_backends() {
    assert_eq!(backend(Codec::Gzip), "zlib-rs");
    for (codec, have, soname) in [
        (Codec::Zstd, zstd::api().is_some(), zstd::SONAME),
        (Codec::Xz, xz::api().is_some(), xz::SONAME),
        (Codec::Bz2, bz2::api().is_some(), bz2::SONAME),
    ] {
        if have {
            assert_eq!(backend(codec), soname);
        } else {
            assert_ne!(backend(codec), soname);
        }
        eprintln!("{}: {}", codec.name(), backend(codec));
    }
}

#[test]
fn codec_parallel_gzip_is_one_member() {
    let input = sample(3 * MIB + 12_345, 3);
    for level in [Level::Fastest, Level::Normal, Level::Maximum] {
        let packed = compress(Codec::Gzip, opts(level, 4), &input);
        let mut dec = flate2::bufread::GzDecoder::new(&packed[..]);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert!(out == input, "{level:?}");
        assert!(dec.into_inner().is_empty(), "{level:?}: data after the first member");
    }
}

/// A per-test directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("nfua-codec-{tag}-{}", std::process::id()));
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

fn tool(prog: &str, args: &[&str], file: &Path) -> Option<Output> {
    if !cli::have(prog) {
        eprintln!("{prog} is not installed, skipped");
        return None;
    }
    Some(
        Command::new(prog)
            .args(args)
            .arg(file)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .unwrap(),
    )
}

fn tool_name(codec: Codec) -> &'static str {
    match codec {
        Codec::Gzip => "gzip",
        Codec::Zstd => "zstd",
        Codec::Xz => "xz",
        Codec::Bz2 => "bzip2",
    }
}

#[test]
fn codec_output_passes_system_tools() {
    let dir = TempDir::new("tools-test");
    let input = sample(2 * MIB, 4);
    for codec in ALL {
        for threads in [1, 4] {
            for (i, data) in [&input[..], &[][..]].into_iter().enumerate() {
                let f = dir.path(&format!("t{threads}-{i}.{}", codec.name()));
                fs::write(&f, compress(codec, opts(Level::Normal, threads), data)).unwrap();
                let Some(o) = tool(tool_name(codec), &["-t"], &f) else { continue };
                assert!(o.status.success(), "{} t{threads}: {}", codec.name(), String::from_utf8_lossy(&o.stderr));
                let o = tool(tool_name(codec), &["-dc"], &f).unwrap();
                assert!(o.status.success() && o.stdout == data, "{} t{threads}: tool output differs", codec.name());
            }
        }
    }
}

#[test]
fn codec_reads_system_tool_output() {
    let dir = TempDir::new("tools-read");
    let input = sample(2 * MIB, 5);
    let f = dir.path("input.bin");
    fs::write(&f, &input).unwrap();
    let runs: [(Codec, &[&str]); 7] = [
        (Codec::Gzip, &["-c", "-6"]),
        (Codec::Gzip, &["-c", "-1"]),
        (Codec::Zstd, &["-c", "-q", "-3", "-T4"]),
        (Codec::Zstd, &["-c", "-q", "-19", "--long=30"]),
        (Codec::Xz, &["-c", "-T4", "--block-size=300KiB"]),
        (Codec::Xz, &["-c", "-T1", "-0"]),
        (Codec::Bz2, &["-c", "-9"]),
    ];
    for (codec, args) in runs {
        let Some(o) = tool(tool_name(codec), args, &f) else { continue };
        assert!(o.status.success(), "{} {args:?}", codec.name());
        let back = decompress(codec, &o.stdout).unwrap_or_else(|e| panic!("{} {args:?}: {e}", codec.name()));
        assert!(back == input, "{} {args:?} differs", codec.name());
    }
}

#[test]
fn codec_damaged_data_fails() {
    let input = sample(3 * MIB, 6);
    for codec in ALL {
        for threads in [1, 4] {
            let packed = compress(codec, opts(Level::Normal, threads), &input);
            let mid = packed.len() / 2;

            let mut flipped = packed.clone();
            for b in &mut flipped[mid..mid + 4] {
                *b ^= 0x55;
            }
            expect_damaged(codec, &flipped, "flipped");
            expect_damaged(codec, &packed[..mid], "cut in half");
            expect_damaged(codec, &packed[..packed.len() - 1], "last byte cut");
            expect_damaged(codec, &packed[..6], "header only");
        }
        expect_damaged(codec, &[], "empty");
    }
}

#[test]
fn codec_every_prefix_fails() {
    for codec in ALL {
        let input = sample(3000, 7);
        let packed = compress(codec, opts(Level::Normal, 1), &input);
        for cut in 0..packed.len() {
            expect_damaged(codec, &packed[..cut], &format!("cut at {cut}"));
        }
        assert!(decompress(codec, &packed).unwrap() == input);
    }
}

#[test]
fn codec_garbage_never_panics() {
    let mut rng = XorShift(0x1234_5678_9abc_def1);
    for codec in ALL {
        let magic: &[u8] = match codec {
            Codec::Gzip => &[0x1f, 0x8b, 8],
            Codec::Zstd => &[0x28, 0xb5, 0x2f, 0xfd],
            Codec::Xz => &[0xfd, b'7', b'z', b'X', b'Z', 0],
            Codec::Bz2 => b"BZh9",
        };
        for round in 0..200 {
            let len = (rng.next() % 3000) as usize;
            let mut junk = magic.to_vec();
            junk.extend((0..len).map(|_| rng.next() as u8));
            if let Err(e) = decompress(codec, &junk) {
                assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{} round {round}: {e}", codec.name());
            }
        }
        // Valid data with junk after it.
        let mut tail = compress(codec, opts(Level::Fast, 1), b"hello");
        tail.extend_from_slice(b"not compressed");
        expect_damaged(codec, &tail, "trailing junk");
    }
}

#[test]
fn codec_concatenated_streams() {
    let a = sample(400_000, 8);
    let b = sample(900_000, 9);
    for codec in ALL {
        for (ta, tb) in [(1, 1), (4, 1), (1, 4), (4, 4)] {
            let mut both = compress(codec, opts(Level::Normal, ta), &a);
            both.extend(compress(codec, opts(Level::Fast, tb), &b));
            let back = decompress(codec, &both).unwrap_or_else(|e| panic!("{}: {e}", codec.name()));
            assert_eq!(back.len(), a.len() + b.len(), "{} t{ta}/t{tb}", codec.name());
            assert!(back[..a.len()] == a[..] && back[a.len()..] == b[..], "{}", codec.name());
        }
    }
}

#[test]
fn codec_parallel_bz2_is_multi_stream() {
    let input = sample(2 * MIB, 10);
    let packed = compress(Codec::Bz2, opts(Level::Fastest, 4), &input);
    let streams = packed.windows(10).filter(|w| w[..4] == *b"BZh1" && w[4..] == [0x31, 0x41, 0x59, 0x26, 0x53, 0x59]).count();
    assert!(streams >= 2 * MIB / 100_000, "only {streams} streams");
}

#[test]
fn codec_command_line_fallback() {
    let input = sample(3 * MIB, 11);
    for codec in [Codec::Zstd, Codec::Xz, Codec::Bz2, Codec::Gzip] {
        let (prog, _) = cli_decode_args(codec);
        if !cli::have(prog) {
            eprintln!("{prog} is not installed, skipped");
            continue;
        }
        for threads in [1, 4] {
            let mut packed = Vec::new();
            let mut w = cli_encoder(codec, Box::new(&mut packed), opts(Level::Normal, threads)).unwrap();
            for part in input.chunks(100_003) {
                w.write_all(part).unwrap();
            }
            w.finish().unwrap();
            assert!(decompress(codec, &packed).unwrap() == input, "{prog} t{threads}: ours");

            let ours = compress(codec, opts(Level::Normal, threads), &input);
            let mut back = Vec::new();
            cli_decoder(codec, Box::new(&ours[..])).unwrap().read_to_end(&mut back).unwrap();
            assert!(back == input, "{prog} t{threads}: program");

            let mut cut = Vec::new();
            let e = cli_decoder(codec, Box::new(&ours[..ours.len() / 2]))
                .unwrap()
                .read_to_end(&mut cut)
                .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{prog}: {e}");
        }
        // Dropping a reader half way stops and reaps the program.
        let ours = compress(codec, opts(Level::Normal, 1), &input);
        let mut r = cli_decoder(codec, Box::new(&ours[..])).unwrap();
        let mut buf = [0u8; 1000];
        r.read_exact(&mut buf).unwrap();
        drop(r);
    }
}

#[test]
fn codec_missing_program_is_unsupported() {
    let e = cli::decoder("nfua-no-such-program", &[], Box::new(&b""[..])).err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
}

#[test]
fn codec_decoders_are_send() {
    fn is_send<T: Send>(_: &T) {}
    for codec in ALL {
        let r = decoder(codec, Box::new(&b""[..])).unwrap();
        is_send(&r);
    }
}

/// Throughput on 64 MiB: `cargo test --release -p nfua-archive-core codec -- --ignored --nocapture`.
#[test]
#[ignore]
fn codec_bench_threads() {
    let input = sample(64 * MIB, 12);
    let all = std::thread::available_parallelism().map_or(1, |n| n.get());
    eprintln!("64 MiB mixed data, level Normal, {all} CPUs");
    for codec in ALL {
        eprintln!("{}: {}", codec.name(), backend(codec));
        for threads in [1, all] {
            let t = Instant::now();
            let packed = compress(codec, opts(Level::Normal, threads), &input);
            let ct = t.elapsed().as_secs_f64();
            let t = Instant::now();
            let back = decompress(codec, &packed).unwrap();
            let dt = t.elapsed().as_secs_f64();
            assert!(back == input);
            let mb = input.len() as f64 / MIB as f64;
            eprintln!(
                "  {:>2} threads: compress {:>7.1} MiB/s  decompress {:>7.1} MiB/s  ratio {:.3}",
                threads,
                mb / ct,
                mb / dt,
                packed.len() as f64 / input.len() as f64
            );
        }
    }
}

#[test]
fn codec_decoder_memory_is_bounded() {
    let b = super::decoder_memory_budget();
    assert!((128 << 20..=2 << 30).contains(&b), "{b}");
    assert!((27..=31).contains(&super::zstd_window_log_max()));
    // A zstd frame asking for a 2 TiB window is refused up front, not allocated.
    let frame = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0xf8, 0x01, 0x00, 0x00];
    let t = std::time::Instant::now();
    assert!(decompress(Codec::Zstd, &frame).is_err());
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
}
