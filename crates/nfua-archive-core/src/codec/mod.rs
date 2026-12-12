//! Stream codecs: gzip in-process (flate2 on zlib-rs), zstd / xz / bzip2 through the system
//! libraries loaded at run time (`libzstd.so.1`, `liblzma.so.5`, `libbz2.so.1.0`), each with
//! its multithreaded mode, falling back to the command-line tools when a library is missing.

use std::io::{self, Read, Write};

use crate::Level;

mod bz2;
mod cli;
mod dl;
mod gz;
mod pool;
mod stream;
mod xz;
mod zstd;
#[cfg(test)]
mod tests;

use stream::{DecodeReader, EncodeWriter};

/// Upper bound for worker threads, whatever the caller asks for.
const MAX_THREADS: usize = 256;

/// A stream compression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Gzip,
    Zstd,
    Xz,
    Bz2,
}

impl Codec {
    /// The codec whose magic bytes start `head` (at least 6 bytes for xz).
    pub fn from_magic(head: &[u8]) -> Option<Self> {
        if head.starts_with(&[0x1f, 0x8b]) {
            Some(Self::Gzip)
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            Some(Self::Zstd)
        } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
            Some(Self::Xz)
        } else if head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) {
            Some(Self::Bz2)
        } else {
            None
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Zstd => "zstd",
            Self::Xz => "xz",
            Self::Bz2 => "bzip2",
        }
    }
}

/// How to compress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    pub level: Level,
    /// Worker threads (at least 1).
    pub threads: usize,
}

/// A compressing writer that must be finished to write its trailer.
pub trait FinishWrite: Write + Send {
    /// Flush the last block and the trailer; the inner writer is flushed too.
    fn finish(self: Box<Self>) -> io::Result<()>;
}

/// A decompressing reader for `codec` around `inner`. It reads every member / frame / stream
/// that follows (concatenated gzip members, zstd frames, xz streams, bzip2 streams) and fails
/// with `InvalidData` when the data is damaged or a checksum does not match.
pub fn decoder<'a>(codec: Codec, inner: Box<dyn Read + Send + 'a>) -> io::Result<Box<dyn Read + Send + 'a>> {
    Ok(match codec {
        Codec::Gzip => Box::new(gz::decoder(inner)),
        Codec::Zstd => match zstd::api() {
            Some(api) => Box::new(DecodeReader::new(inner, zstd::Decoder::new(api)?, "zstd")),
            None => cli_decoder(codec, inner)?,
        },
        Codec::Xz => match xz::api() {
            Some(api) => Box::new(DecodeReader::new(inner, xz::Decoder::new(api)?, "xz")),
            None => cli_decoder(codec, inner)?,
        },
        Codec::Bz2 => match bz2::api() {
            Some(api) => Box::new(DecodeReader::new(inner, bz2::Decoder::new(api), "bzip2")),
            None => cli_decoder(codec, inner)?,
        },
    })
}

/// A compressing writer for `codec` around `inner`, using `opts.threads` threads.
pub fn encoder<'a>(
    codec: Codec,
    inner: Box<dyn Write + Send + 'a>,
    opts: EncodeOptions,
) -> io::Result<Box<dyn FinishWrite + 'a>> {
    let threads = opts.threads.clamp(1, MAX_THREADS);
    Ok(match codec {
        Codec::Gzip => {
            let level = opts.level.deflate();
            if threads > 1 && level > 0 {
                Box::new(gz::parallel(inner, level, threads)?)
            } else {
                Box::new(gz::single(inner, level))
            }
        }
        Codec::Zstd => match zstd::api() {
            Some(api) => Box::new(EncodeWriter::new(inner, zstd::Encoder::new(api, opts.level.zstd(), threads)?)),
            None => cli_encoder(codec, inner, opts)?,
        },
        Codec::Xz => match xz::api() {
            Some(api) => {
                let (preset, extreme) = opts.level.xz();
                Box::new(EncodeWriter::new(inner, xz::Encoder::new(api, preset, extreme, threads)?))
            }
            None => cli_encoder(codec, inner, opts)?,
        },
        Codec::Bz2 => match bz2::api() {
            Some(api) if threads > 1 => Box::new(bz2::parallel(api, inner, opts.level.bz2(), threads)?),
            Some(api) => Box::new(EncodeWriter::new(inner, bz2::Encoder::new(api, opts.level.bz2())?)),
            None => cli_encoder(codec, inner, opts)?,
        },
    })
}

/// What does the work for `codec` here: `"zlib-rs"`, `"libzstd.so.1"`, `"zstd (program)"`, ...
/// `"missing"` when neither the library nor the program is installed.
pub fn backend(codec: Codec) -> &'static str {
    let lib = match codec {
        Codec::Gzip => return "zlib-rs",
        Codec::Zstd => zstd::api().map(|_| zstd::SONAME),
        Codec::Xz => xz::api().map(|_| xz::SONAME),
        Codec::Bz2 => bz2::api().map(|_| bz2::SONAME),
    };
    if let Some(l) = lib {
        return l;
    }
    let (prog, label) = match codec {
        Codec::Zstd => ("zstd", "zstd (program)"),
        Codec::Xz => ("xz", "xz (program)"),
        _ => ("bzip2", "bzip2 (program)"),
    };
    if cli::have(prog) {
        label
    } else {
        "missing"
    }
}

/// Most memory a decoder may take (window, dictionary, thread buffers): a quarter of the RAM,
/// at least 128 MiB (every standard preset) and at most 2 GiB. A stream that needs more is
/// refused instead of running the machine out of memory.
pub fn decoder_memory_budget() -> u64 {
    // SAFETY: `sysconf` only reads system configuration.
    let (pages, size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    let quarter = if pages > 0 && size > 0 { (pages as u64).saturating_mul(size as u64) / 4 } else { 1 << 30 };
    quarter.clamp(128 << 20, 2 << 30)
}

/// The largest zstd window (as a power of two) the budget allows: 27 (128 MiB, `--long`'s
/// default) to 31 (2 GiB).
pub fn zstd_window_log_max() -> u32 {
    (63 - decoder_memory_budget().leading_zeros()).clamp(27, 31)
}

/// The command-line tool and its arguments for decompressing `codec` to stdout.
fn cli_decode_args(codec: Codec) -> (&'static str, Vec<String>) {
    match codec {
        Codec::Zstd => ("zstd", vec!["-dc".into(), format!("--memory={}", 1u64 << zstd_window_log_max())]),
        Codec::Xz => ("xz", vec!["-dc".into(), "-T0".into(), format!("--memlimit={}", decoder_memory_budget())]),
        Codec::Bz2 => ("bzip2", vec!["-dc".into()]),
        Codec::Gzip => ("gzip", vec!["-dc".into()]),
    }
}

/// The command-line tool and its arguments for compressing to stdout.
fn cli_encode_args(codec: Codec, opts: EncodeOptions) -> (&'static str, Vec<String>) {
    let threads = opts.threads.clamp(1, MAX_THREADS);
    match codec {
        Codec::Zstd => {
            let level = opts.level.zstd();
            let mut a = vec!["-c".into(), "-q".into(), format!("-T{threads}")];
            if level > 19 {
                a.push("--ultra".into());
            }
            a.push(format!("-{level}"));
            if level >= 19 {
                a.push("--long".into());
            }
            ("zstd", a)
        }
        Codec::Xz => {
            let (preset, extreme) = opts.level.xz();
            let e = if extreme { "e" } else { "" };
            ("xz", vec!["-c".into(), format!("-T{threads}"), format!("-{preset}{e}")])
        }
        Codec::Bz2 => ("bzip2", vec!["-c".into(), format!("-{}", opts.level.bz2().clamp(1, 9))]),
        Codec::Gzip => ("gzip", vec!["-c".into(), format!("-{}", opts.level.deflate().clamp(1, 9))]),
    }
}

fn cli_decoder<'a>(codec: Codec, inner: Box<dyn Read + Send + 'a>) -> io::Result<Box<dyn Read + Send + 'a>> {
    let (prog, args) = cli_decode_args(codec);
    Ok(Box::new(cli::decoder(prog, &args, inner)?))
}

fn cli_encoder<'a>(
    codec: Codec,
    inner: Box<dyn Write + Send + 'a>,
    opts: EncodeOptions,
) -> io::Result<Box<dyn FinishWrite + 'a>> {
    let (prog, args) = cli_encode_args(codec, opts);
    Ok(Box::new(cli::encoder(prog, &args, inner)?))
}
