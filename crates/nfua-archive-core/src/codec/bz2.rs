//! bzip2 through `libbz2.so.1.0`, loaded at run time. The parallel writer compresses chunks as
//! independent streams on worker threads (a multi-stream file, as pbzip2 makes).

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

use super::dl::{sym, Lib};
use super::pool::{Job, Pool};
use super::stream::{damaged, DecodeStep, EncodeStep, Step};
use super::FinishWrite;

pub(super) const SONAME: &str = "libbz2.so.1.0";

/// `bz_stream` from bzlib.h (zeroed = default allocator).
#[repr(C)]
pub(super) struct BzStream {
    pub next_in: *mut c_char,
    pub avail_in: c_uint,
    pub total_in_lo32: c_uint,
    pub total_in_hi32: c_uint,
    pub next_out: *mut c_char,
    pub avail_out: c_uint,
    pub total_out_lo32: c_uint,
    pub total_out_hi32: c_uint,
    pub state: *mut c_void,
    pub bzalloc: *mut c_void,
    pub bzfree: *mut c_void,
    pub opaque: *mut c_void,
}

const BZ_RUN: c_int = 0;
const BZ_FINISH: c_int = 2;
const BZ_OK: c_int = 0;
const BZ_RUN_OK: c_int = 1;
const BZ_FINISH_OK: c_int = 3;
const BZ_STREAM_END: c_int = 4;
const BZ_MEM_ERROR: c_int = -3;
const BZ_DATA_ERROR: c_int = -4;
const BZ_DATA_ERROR_MAGIC: c_int = -5;
const BZ_OUTBUFF_FULL: c_int = -8;

type Strm = *mut BzStream;

pub(super) struct Api {
    compress_init: unsafe extern "C" fn(Strm, c_int, c_int, c_int) -> c_int,
    compress: unsafe extern "C" fn(Strm, c_int) -> c_int,
    compress_end: unsafe extern "C" fn(Strm) -> c_int,
    decompress_init: unsafe extern "C" fn(Strm, c_int, c_int) -> c_int,
    decompress: unsafe extern "C" fn(Strm) -> c_int,
    decompress_end: unsafe extern "C" fn(Strm) -> c_int,
    buff_compress: unsafe extern "C" fn(*mut c_char, *mut c_uint, *mut c_char, c_uint, c_int, c_int, c_int) -> c_int,
}

fn load() -> Option<Api> {
    let lib = Lib::open(c"libbz2.so.1.0")?;
    Some(Api {
        compress_init: sym!(lib, c"BZ2_bzCompressInit", unsafe extern "C" fn(Strm, c_int, c_int, c_int) -> c_int)?,
        compress: sym!(lib, c"BZ2_bzCompress", unsafe extern "C" fn(Strm, c_int) -> c_int)?,
        compress_end: sym!(lib, c"BZ2_bzCompressEnd", unsafe extern "C" fn(Strm) -> c_int)?,
        decompress_init: sym!(lib, c"BZ2_bzDecompressInit", unsafe extern "C" fn(Strm, c_int, c_int) -> c_int)?,
        decompress: sym!(lib, c"BZ2_bzDecompress", unsafe extern "C" fn(Strm) -> c_int)?,
        decompress_end: sym!(lib, c"BZ2_bzDecompressEnd", unsafe extern "C" fn(Strm) -> c_int)?,
        buff_compress: sym!(
            lib,
            c"BZ2_bzBuffToBuffCompress",
            unsafe extern "C" fn(*mut c_char, *mut c_uint, *mut c_char, c_uint, c_int, c_int, c_int) -> c_int
        )?,
    })
}

/// The library, when it is installed.
pub(super) fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

fn blank() -> BzStream {
    // SAFETY: every field is an integer or a raw pointer; all zeros is the documented start
    // state (default allocator).
    unsafe { std::mem::zeroed() }
}

fn zeroed() -> Box<BzStream> {
    Box::new(blank())
}

/// Point the stream at `input` / `out` (at most 4 GiB each, the API counts in `unsigned`).
fn attach(s: &mut BzStream, input: &[u8], out: &mut [u8]) -> (c_uint, c_uint) {
    let inl = input.len().min(c_uint::MAX as usize) as c_uint;
    let outl = out.len().min(c_uint::MAX as usize) as c_uint;
    // libbz2 never writes through `next_in`; the type just lacks `const`.
    s.next_in = input.as_ptr().cast_mut().cast();
    s.avail_in = inl;
    s.next_out = out.as_mut_ptr().cast();
    s.avail_out = outl;
    (inl, outl)
}

fn detach(s: &mut BzStream, (inl, outl): (c_uint, c_uint)) -> (usize, usize) {
    let consumed = inl.saturating_sub(s.avail_in) as usize;
    let produced = outl.saturating_sub(s.avail_out) as usize;
    s.next_in = std::ptr::null_mut();
    s.avail_in = 0;
    s.next_out = std::ptr::null_mut();
    s.avail_out = 0;
    (consumed, produced)
}

/// Reads one bzip2 stream after another until the input ends.
pub(super) struct Decoder {
    api: &'static Api,
    /// Boxed: libbz2 keeps a pointer back to the stream and checks it on every call.
    s: Box<BzStream>,
    active: bool,
    streams: u64,
}

// SAFETY: a bzip2 stream is not tied to a thread; this one is only used through `&mut self`.
unsafe impl Send for Decoder {}

impl Decoder {
    pub(super) fn new(api: &'static Api) -> Self {
        Self { api, s: zeroed(), active: false, streams: 0 }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: the stream was set up by `BZ2_bzDecompressInit` and not ended yet.
            unsafe { (self.api.decompress_end)(&mut *self.s) };
        }
    }
}

impl DecodeStep for Decoder {
    fn step(&mut self, input: &[u8], out: &mut [u8], last: bool) -> io::Result<Step> {
        if !self.active {
            if input.is_empty() {
                // Between streams: done if at least one stream was read and nothing follows.
                return Ok(Step { end: last && self.streams > 0, ..Step::default() });
            }
            *self.s = blank();
            // SAFETY: the stream is zeroed and boxed (its address does not change).
            let r = unsafe { (self.api.decompress_init)(&mut *self.s, 0, 0) };
            if r != BZ_OK {
                return Err(if r == BZ_MEM_ERROR {
                    io::Error::new(io::ErrorKind::OutOfMemory, "bzip2: not enough memory")
                } else {
                    io::Error::other(format!("bzip2: setup failed ({r})"))
                });
            }
            self.active = true;
        }
        let lens = attach(&mut self.s, input, out);
        // SAFETY: the stream is initialised; its pointers describe live slices for this call.
        let r = unsafe { (self.api.decompress)(&mut *self.s) };
        let (consumed, produced) = detach(&mut self.s, lens);
        match r {
            BZ_OK => {}
            BZ_STREAM_END => {
                // SAFETY: initialised above and ended once here.
                unsafe { (self.api.decompress_end)(&mut *self.s) };
                self.active = false;
                self.streams += 1;
            }
            BZ_DATA_ERROR => return Err(damaged("bzip2: the data is damaged")),
            BZ_DATA_ERROR_MAGIC => return Err(damaged("bzip2: not bzip2 data")),
            BZ_MEM_ERROR => return Err(io::Error::new(io::ErrorKind::OutOfMemory, "bzip2: not enough memory")),
            _ => return Err(damaged(format!("bzip2: decoding failed ({r})"))),
        }
        Ok(Step { consumed, produced, end: false })
    }
}

/// One bzip2 stream, single-threaded.
pub(super) struct Encoder {
    api: &'static Api,
    s: Box<BzStream>,
}

// SAFETY: see `Decoder`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub(super) fn new(api: &'static Api, block: u32) -> io::Result<Self> {
        let mut s = zeroed();
        // SAFETY: the stream is zeroed and boxed; the block size is clamped to 1..=9.
        let r = unsafe { (api.compress_init)(&mut *s, block.clamp(1, 9) as c_int, 0, 0) };
        if r != BZ_OK {
            return Err(io::Error::new(io::ErrorKind::OutOfMemory, format!("bzip2: setup failed ({r})")));
        }
        Ok(Self { api, s })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the stream was set up by `BZ2_bzCompressInit` and is ended once.
        unsafe { (self.api.compress_end)(&mut *self.s) };
    }
}

impl EncodeStep for Encoder {
    fn step(&mut self, input: &[u8], out: &mut [u8], finish: bool) -> io::Result<Step> {
        let lens = attach(&mut self.s, input, out);
        let action = if finish { BZ_FINISH } else { BZ_RUN };
        // SAFETY: the stream is initialised; its pointers describe live slices for this call.
        let r = unsafe { (self.api.compress)(&mut *self.s, action) };
        let (consumed, produced) = detach(&mut self.s, lens);
        match r {
            BZ_RUN_OK | BZ_FINISH_OK => Ok(Step { consumed, produced, end: false }),
            BZ_STREAM_END => Ok(Step { consumed, produced, end: true }),
            _ => Err(io::Error::other(format!("bzip2: compression failed ({r})"))),
        }
    }
}

/// Compress `data` as one complete bzip2 stream.
fn compress_chunk(api: &'static Api, data: &[u8], block: u32) -> io::Result<Vec<u8>> {
    let src_len = c_uint::try_from(data.len()).map_err(|_| io::Error::other("bzip2: chunk too large"))?;
    // bzlib.h: the output is at most 1% larger plus 600 bytes.
    let mut cap = data.len() + data.len() / 100 + 600;
    loop {
        let mut out = vec![0u8; cap];
        let mut out_len = c_uint::try_from(cap).map_err(|_| io::Error::other("bzip2: chunk too large"))?;
        // SAFETY: `out` has `out_len` writable bytes; libbz2 only reads the source even though
        // the prototype lacks `const`; the block size is clamped to 1..=9.
        let r = unsafe {
            (api.buff_compress)(
                out.as_mut_ptr().cast(),
                &mut out_len,
                data.as_ptr().cast_mut().cast(),
                src_len,
                block.clamp(1, 9) as c_int,
                0,
                0,
            )
        };
        match r {
            BZ_OK => {
                out.truncate((out_len as usize).min(cap));
                return Ok(out);
            }
            BZ_OUTBUFF_FULL if cap < data.len() * 2 + 4096 => cap = data.len() * 2 + 4096,
            BZ_MEM_ERROR => return Err(io::Error::new(io::ErrorKind::OutOfMemory, "bzip2: not enough memory")),
            _ => return Err(io::Error::other(format!("bzip2: compression failed ({r})"))),
        }
    }
}

/// Parallel writer: chunks of one block size each become independent streams.
pub(super) struct Parallel<'a> {
    inner: Box<dyn Write + Send + 'a>,
    pool: Pool,
    chunk: Vec<u8>,
    size: usize,
    any: bool,
}

pub(super) fn parallel<'a>(
    api: &'static Api,
    inner: Box<dyn Write + Send + 'a>,
    block: u32,
    threads: usize,
) -> io::Result<Parallel<'a>> {
    let block = block.clamp(1, 9);
    // The largest block libbz2 makes holds 100k * level - 19 bytes; keep one block per stream.
    let size = block as usize * 100_000 - 19;
    let pool = Pool::new(threads, Arc::new(move |job: &Job| compress_chunk(api, &job.data[job.dict..], block)))?;
    Ok(Parallel { inner, pool, chunk: Vec::with_capacity(size), size, any: false })
}

impl Parallel<'_> {
    fn submit(&mut self) -> io::Result<()> {
        let data = std::mem::replace(&mut self.chunk, Vec::with_capacity(self.size));
        self.any = true;
        self.pool.submit(data, 0, false, &mut *self.inner)
    }
}

impl Write for Parallel<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        while !rest.is_empty() {
            let take = (self.size - self.chunk.len()).min(rest.len());
            self.chunk.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.chunk.len() == self.size {
                self.submit()?;
            }
        }
        Ok(buf.len())
    }

    /// Passes the flush on; queued chunks are written as they finish and by `finish`.
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl FinishWrite for Parallel<'_> {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        // Empty input still gets one (empty) stream.
        if !self.chunk.is_empty() || !self.any {
            self.submit()?;
        }
        self.pool.finish(&mut *self.inner)?;
        self.inner.flush()
    }
}
