//! Gzip in-process: flate2 on zlib-rs for reading and single-threaded writing, and a parallel
//! writer that deflates 128 KiB blocks on worker threads into one standard gzip member.

use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::sync::Arc;

use flate2::{Compress, Compression, FlushCompress, Status};

use super::pool::{Job, Pool};
use super::stream::{damaged, BUF};
use super::FinishWrite;

/// Uncompressed bytes per parallel block.
pub(super) const BLOCK: usize = 128 * 1024;
/// Deflate window: each block may refer back this far into the previous one.
const WINDOW: usize = 32 * 1024;

/// An error of the source reader, kept apart from errors in the gzip data.
#[derive(Debug)]
struct SourceError(io::Error);

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for SourceError {}

struct Source<'a> {
    inner: Box<dyn Read + Send + 'a>,
    seen: u64,
}

impl Read for Source<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                self.seen += n as u64;
                Ok(n)
            }
            Err(e) => Err(io::Error::new(e.kind(), SourceError(e))),
        }
    }
}

pub(super) struct GzReader<'a> {
    dec: flate2::bufread::MultiGzDecoder<BufReader<Source<'a>>>,
    failed: Option<String>,
}

pub(super) fn decoder<'a>(inner: Box<dyn Read + Send + 'a>) -> GzReader<'a> {
    let src = BufReader::with_capacity(BUF, Source { inner, seen: 0 });
    GzReader { dec: flate2::bufread::MultiGzDecoder::new(src), failed: None }
}

impl Read for GzReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(m) = &self.failed {
            return Err(damaged(m.clone()));
        }
        match self.dec.read(out) {
            Ok(0) if !out.is_empty() && self.dec.get_ref().get_ref().seen == 0 => {
                Err(damaged("gzip: the data is empty"))
            }
            Ok(n) => Ok(n),
            Err(e) => {
                if e.get_ref().is_some_and(|r| r.is::<SourceError>()) {
                    // Hand the source's own error back unchanged.
                    let kind = e.kind();
                    return Err(match e.into_inner().map(|b| b.downcast::<SourceError>()) {
                        Some(Ok(se)) => se.0,
                        _ => io::Error::new(kind, "read error"),
                    });
                }
                let msg = format!("gzip: {e}");
                self.failed = Some(msg.clone());
                Err(damaged(msg))
            }
        }
    }
}

/// Plain single-threaded gzip writer.
pub(super) struct GzSingle<'a>(flate2::write::GzEncoder<Box<dyn Write + Send + 'a>>);

pub(super) fn single<'a>(inner: Box<dyn Write + Send + 'a>, level: u32) -> GzSingle<'a> {
    GzSingle(flate2::write::GzEncoder::new(inner, Compression::new(level.min(9))))
}

impl Write for GzSingle<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl FinishWrite for GzSingle<'_> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        let mut inner = self.0.finish()?;
        inner.flush()
    }
}

/// Parallel gzip writer: one member, blocks deflated on worker threads.
pub(super) struct GzParallel<'a> {
    inner: Box<dyn Write + Send + 'a>,
    pool: Pool,
    /// Context from the previous block followed by the block being filled.
    block: Vec<u8>,
    dict: usize,
    crc: crc32fast::Hasher,
    size: u64,
}

pub(super) fn parallel<'a>(mut inner: Box<dyn Write + Send + 'a>, level: u32, threads: usize) -> io::Result<GzParallel<'a>> {
    let level = level.clamp(1, 9);
    let xfl = match level {
        9 => 2,
        1 => 4,
        _ => 0,
    };
    // Magic, deflate, no flags, no time stamp, extra flags, OS = Unix.
    inner.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 3])?;
    let pool = Pool::new(threads, Arc::new(move |job: &Job| deflate_block(job, level)))?;
    Ok(GzParallel {
        inner,
        pool,
        block: Vec::with_capacity(WINDOW + BLOCK),
        dict: 0,
        crc: crc32fast::Hasher::new(),
        size: 0,
    })
}

impl GzParallel<'_> {
    fn submit(&mut self, last: bool) -> io::Result<()> {
        let mut next = Vec::with_capacity(WINDOW + BLOCK);
        let tail = self.block.len().saturating_sub(WINDOW);
        next.extend_from_slice(&self.block[tail..]);
        let dict = next.len();
        let data = std::mem::replace(&mut self.block, next);
        let used = std::mem::replace(&mut self.dict, dict);
        self.pool.submit(data, used, last, &mut *self.inner)
    }
}

impl Write for GzParallel<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        while !rest.is_empty() {
            let room = BLOCK - (self.block.len() - self.dict);
            let take = room.min(rest.len());
            self.block.extend_from_slice(&rest[..take]);
            self.crc.update(&rest[..take]);
            self.size += take as u64;
            rest = &rest[take..];
            if self.block.len() - self.dict == BLOCK {
                self.submit(false)?;
            }
        }
        Ok(buf.len())
    }

    /// Passes the flush on; queued blocks are written as they finish and by `finish`.
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl FinishWrite for GzParallel<'_> {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.submit(true)?;
        self.pool.finish(&mut *self.inner)?;
        let crc = self.crc.clone().finalize();
        let mut trailer = [0u8; 8];
        trailer[..4].copy_from_slice(&crc.to_le_bytes());
        trailer[4..].copy_from_slice(&(self.size as u32).to_le_bytes());
        self.inner.write_all(&trailer)?;
        self.inner.flush()
    }
}

/// Raw deflate of one block, primed with the previous 32 KiB. Every block but the last ends
/// with a sync flush (byte aligned, not final), so the outputs can simply be concatenated.
fn deflate_block(job: &Job, level: u32) -> io::Result<Vec<u8>> {
    let dict = job.dict.min(job.data.len());
    let input = &job.data[dict..];
    let mut c = Compress::new(Compression::new(level), false);
    if dict > 0 {
        c.set_dictionary(&job.data[..dict]).map_err(io::Error::other)?;
    }
    let flush = if job.last { FlushCompress::Finish } else { FlushCompress::Sync };
    let mut out = Vec::with_capacity(input.len() + input.len() / 16 + 1024);
    let mut used = 0usize;
    loop {
        if out.len() == out.capacity() {
            out.reserve(64 * 1024);
        }
        let (in0, out0) = (c.total_in(), c.total_out());
        let st = c.compress_vec(&input[used..], &mut out, flush).map_err(io::Error::other)?;
        used += (c.total_in() - in0) as usize;
        let moved = c.total_out() != out0 || c.total_in() != in0;
        if st == Status::StreamEnd {
            break;
        }
        // A flush is complete once all input is in and the output was not filled up.
        if !job.last && used >= input.len() && out.len() < out.capacity() {
            break;
        }
        if !moved && out.len() < out.capacity() {
            return Err(io::Error::other("deflate made no progress"));
        }
    }
    Ok(out)
}
