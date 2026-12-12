//! A reader and a writer around a step-by-step codec (the shape every C streaming API has:
//! some input in, some output out, per call).

use std::io::{self, Read, Write};

use super::FinishWrite;

/// Buffer size for compressed input and output.
pub(super) const BUF: usize = 128 * 1024;

/// What one call to a codec did.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Step {
    pub consumed: usize,
    pub produced: usize,
    /// The whole stream is done (decoders: all data read; encoders: trailer written).
    pub end: bool,
}

pub(super) fn damaged(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// A decompressor driven one call at a time.
pub(super) trait DecodeStep: Send {
    /// Decode from `input` into `out`. `last` says no input follows `input`.
    fn step(&mut self, input: &[u8], out: &mut [u8], last: bool) -> io::Result<Step>;
}

/// A compressor driven one call at a time.
pub(super) trait EncodeStep: Send {
    /// Compress `input` into `out`; with `finish` the input is empty and the codec writes
    /// what it holds plus its trailer, reporting `end` once everything is out.
    fn step(&mut self, input: &[u8], out: &mut [u8], finish: bool) -> io::Result<Step>;
}

/// Calls in a row without progress before the data counts as broken.
const MAX_IDLE: u32 = 4;

pub(super) struct DecodeReader<'a, D> {
    inner: Box<dyn Read + Send + 'a>,
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    eof: bool,
    done: bool,
    failed: Option<(io::ErrorKind, String)>,
    dec: D,
    name: &'static str,
}

impl<'a, D: DecodeStep> DecodeReader<'a, D> {
    pub(super) fn new(inner: Box<dyn Read + Send + 'a>, dec: D, name: &'static str) -> Self {
        Self {
            inner,
            buf: vec![0; BUF].into_boxed_slice(),
            pos: 0,
            len: 0,
            eof: false,
            done: false,
            failed: None,
            dec,
            name,
        }
    }

    fn read_inner(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut idle = 0;
        loop {
            if self.pos == self.len && !self.eof {
                let n = self.inner.read(&mut self.buf)?;
                self.pos = 0;
                self.len = n;
                self.eof = n == 0;
            }
            let st = self.dec.step(&self.buf[self.pos..self.len], out, self.eof)?;
            self.pos += st.consumed.min(self.len - self.pos);
            if st.end {
                self.done = true;
                return Ok(st.produced);
            }
            if st.produced > 0 {
                return Ok(st.produced);
            }
            if st.consumed > 0 {
                idle = 0;
                continue;
            }
            if self.pos == self.len && !self.eof {
                continue;
            }
            idle += 1;
            if idle >= MAX_IDLE {
                let what = if self.eof { "the data ends too early" } else { "the data is damaged" };
                return Err(damaged(format!("{}: {what}", self.name)));
            }
        }
    }
}

impl<D: DecodeStep> Read for DecodeReader<'_, D> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some((kind, msg)) = &self.failed {
            return Err(io::Error::new(*kind, msg.clone()));
        }
        if out.is_empty() || self.done {
            return Ok(0);
        }
        match self.read_inner(out) {
            Ok(n) => Ok(n),
            Err(e) => {
                // Errors of the source (cancel, I/O) may be retried; codec errors stick.
                if !matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                    self.failed = Some((e.kind(), e.to_string()));
                }
                Err(e)
            }
        }
    }
}

pub(super) struct EncodeWriter<'a, E> {
    inner: Box<dyn Write + Send + 'a>,
    out: Box<[u8]>,
    enc: E,
}

impl<'a, E: EncodeStep> EncodeWriter<'a, E> {
    pub(super) fn new(inner: Box<dyn Write + Send + 'a>, enc: E) -> Self {
        Self { inner, out: vec![0; BUF].into_boxed_slice(), enc }
    }
}

impl<E: EncodeStep> Write for EncodeWriter<'_, E> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut idle = 0;
        loop {
            let st = self.enc.step(buf, &mut self.out, false)?;
            self.inner.write_all(&self.out[..st.produced.min(self.out.len())])?;
            if st.consumed > 0 {
                return Ok(st.consumed.min(buf.len()));
            }
            if st.produced == 0 {
                idle += 1;
                if idle >= MAX_IDLE {
                    return Err(io::Error::other("the compressor made no progress"));
                }
            }
        }
    }

    /// Passes the flush on; data the codec still holds is written by `finish`.
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<E: EncodeStep> FinishWrite for EncodeWriter<'_, E> {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        let mut idle = 0;
        loop {
            let st = self.enc.step(&[], &mut self.out, true)?;
            self.inner.write_all(&self.out[..st.produced.min(self.out.len())])?;
            if st.end {
                break;
            }
            if st.produced == 0 {
                idle += 1;
                if idle >= MAX_IDLE {
                    return Err(io::Error::other("the compressor did not finish"));
                }
            }
        }
        self.inner.flush()
    }
}
