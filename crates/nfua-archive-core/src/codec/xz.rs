//! xz through `liblzma.so.5`, loaded at run time.

use std::ffi::{c_int, c_void};
use std::io;
use std::sync::OnceLock;

use super::dl::{sym, Lib};
use super::stream::{damaged, DecodeStep, EncodeStep, Step};

pub(super) const SONAME: &str = "liblzma.so.5";

/// `lzma_stream` from lzma/base.h (`LZMA_STREAM_INIT` is all zeros).
#[repr(C)]
pub(super) struct LzmaStream {
    pub next_in: *const u8,
    pub avail_in: usize,
    pub total_in: u64,
    pub next_out: *mut u8,
    pub avail_out: usize,
    pub total_out: u64,
    pub allocator: *const c_void,
    pub internal: *mut c_void,
    pub reserved_ptr1: *mut c_void,
    pub reserved_ptr2: *mut c_void,
    pub reserved_ptr3: *mut c_void,
    pub reserved_ptr4: *mut c_void,
    pub seek_pos: u64,
    pub reserved_int2: u64,
    pub reserved_int3: usize,
    pub reserved_int4: usize,
    pub reserved_enum1: c_int,
    pub reserved_enum2: c_int,
}

/// `lzma_mt` from lzma/container.h.
#[repr(C)]
pub(super) struct LzmaMt {
    pub flags: u32,
    pub threads: u32,
    pub block_size: u64,
    pub timeout: u32,
    pub preset: u32,
    pub filters: *const c_void,
    pub check: c_int,
    pub reserved_enum1: c_int,
    pub reserved_enum2: c_int,
    pub reserved_enum3: c_int,
    pub reserved_int1: u32,
    pub reserved_int2: u32,
    pub reserved_int3: u32,
    pub reserved_int4: u32,
    pub memlimit_threading: u64,
    pub memlimit_stop: u64,
    pub reserved_int7: u64,
    pub reserved_int8: u64,
    pub reserved_ptr1: *mut c_void,
    pub reserved_ptr2: *mut c_void,
    pub reserved_ptr3: *mut c_void,
    pub reserved_ptr4: *mut c_void,
}

impl LzmaMt {
    fn zeroed() -> Self {
        // SAFETY: every field is an integer or a raw pointer, for which all zeros is valid.
        unsafe { std::mem::zeroed() }
    }
}

// lzma_ret
const OK: c_int = 0;
const STREAM_END: c_int = 1;
const MEM_ERROR: c_int = 5;
const MEMLIMIT_ERROR: c_int = 6;
const FORMAT_ERROR: c_int = 7;
const OPTIONS_ERROR: c_int = 8;
const DATA_ERROR: c_int = 9;
const BUF_ERROR: c_int = 10;
// lzma_action
const RUN: c_int = 0;
const FINISH: c_int = 3;
// lzma_check
const CHECK_CRC64: c_int = 4;
const CONCATENATED: u32 = 0x08;
const PRESET_EXTREME: u32 = 1 << 31;

type Strm = *mut LzmaStream;

pub(super) struct Api {
    code: unsafe extern "C" fn(Strm, c_int) -> c_int,
    end: unsafe extern "C" fn(Strm),
    stream_decoder: unsafe extern "C" fn(Strm, u64, u32) -> c_int,
    stream_decoder_mt: Option<unsafe extern "C" fn(Strm, *const LzmaMt) -> c_int>,
    easy_encoder: unsafe extern "C" fn(Strm, u32, c_int) -> c_int,
    stream_encoder_mt: Option<unsafe extern "C" fn(Strm, *const LzmaMt) -> c_int>,
    stream_encoder_mt_memusage: Option<unsafe extern "C" fn(*const LzmaMt) -> u64>,
}

fn load() -> Option<Api> {
    let lib = Lib::open(c"liblzma.so.5")?;
    Some(Api {
        code: sym!(lib, c"lzma_code", unsafe extern "C" fn(Strm, c_int) -> c_int)?,
        end: sym!(lib, c"lzma_end", unsafe extern "C" fn(Strm))?,
        stream_decoder: sym!(lib, c"lzma_stream_decoder", unsafe extern "C" fn(Strm, u64, u32) -> c_int)?,
        stream_decoder_mt: sym!(lib, c"lzma_stream_decoder_mt", unsafe extern "C" fn(Strm, *const LzmaMt) -> c_int),
        easy_encoder: sym!(lib, c"lzma_easy_encoder", unsafe extern "C" fn(Strm, u32, c_int) -> c_int)?,
        stream_encoder_mt: sym!(lib, c"lzma_stream_encoder_mt", unsafe extern "C" fn(Strm, *const LzmaMt) -> c_int),
        stream_encoder_mt_memusage: sym!(
            lib,
            c"lzma_stream_encoder_mt_memusage",
            unsafe extern "C" fn(*const LzmaMt) -> u64
        ),
    })
}

/// The library, when it is installed.
pub(super) fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

/// A quarter of the RAM: the memory the threaded modes may use (what xz itself picks).
fn quarter_ram() -> u64 {
    // SAFETY: `sysconf` only reads system configuration.
    let (pages, size) = unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
    if pages > 0 && size > 0 {
        (pages as u64).saturating_mul(size as u64) / 4
    } else {
        1 << 30
    }
}

fn init_error(r: c_int) -> io::Error {
    match r {
        MEM_ERROR | MEMLIMIT_ERROR => io::Error::new(io::ErrorKind::OutOfMemory, "xz: not enough memory"),
        OPTIONS_ERROR => io::Error::new(io::ErrorKind::Unsupported, "xz: unsupported options"),
        _ => io::Error::other(format!("xz: setup failed ({r})")),
    }
}

/// One `lzma_stream`, boxed so its address stays put while liblzma holds on to it.
struct Stream {
    api: &'static Api,
    s: Box<LzmaStream>,
}

// SAFETY: liblzma streams are not tied to a thread; this one is only used through `&mut self`.
unsafe impl Send for Stream {}

impl Stream {
    fn new(api: &'static Api) -> Self {
        // SAFETY: all zeros is `LZMA_STREAM_INIT`; every field is an integer or a raw pointer.
        Self { api, s: Box::new(unsafe { std::mem::zeroed() }) }
    }

    fn code(&mut self, input: &[u8], out: &mut [u8], action: c_int) -> (c_int, Step) {
        self.s.next_in = input.as_ptr();
        self.s.avail_in = input.len();
        self.s.next_out = out.as_mut_ptr();
        self.s.avail_out = out.len();
        // SAFETY: the stream was set up by an init call; the pointers describe live slices
        // for this call only (liblzma copies the input it keeps).
        let r = unsafe { (self.api.code)(&mut *self.s, action) };
        let consumed = input.len() - self.s.avail_in.min(input.len());
        let produced = out.len() - self.s.avail_out.min(out.len());
        self.s.next_in = std::ptr::null();
        self.s.avail_in = 0;
        self.s.next_out = std::ptr::null_mut();
        self.s.avail_out = 0;
        (r, Step { consumed, produced, end: r == STREAM_END })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: `lzma_end` is fine on an initialised stream and on a zeroed one.
        unsafe { (self.api.end)(&mut *self.s) };
    }
}

pub(super) struct Decoder(Stream);

impl Decoder {
    /// Multithreaded when liblzma has it (5.4 and newer), reading every concatenated stream.
    pub(super) fn new(api: &'static Api) -> io::Result<Self> {
        let mut st = Stream::new(api);
        let r = match api.stream_decoder_mt {
            Some(mt) => {
                let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
                let mut opts = LzmaMt::zeroed();
                opts.flags = CONCATENATED;
                opts.threads = threads.clamp(1, 256) as u32;
                // Threads are dropped before the budget is passed; past it the stream is refused.
                let budget = super::decoder_memory_budget();
                opts.memlimit_threading = budget;
                opts.memlimit_stop = budget;
                // SAFETY: `st.s` is a zeroed stream and `opts` a fully initialised `lzma_mt`.
                unsafe { mt(&mut *st.s, &opts) }
            }
            // SAFETY: `st.s` is a zeroed stream.
            None => unsafe { (api.stream_decoder)(&mut *st.s, super::decoder_memory_budget(), CONCATENATED) },
        };
        if r != OK {
            return Err(init_error(r));
        }
        Ok(Self(st))
    }
}

impl DecodeStep for Decoder {
    fn step(&mut self, input: &[u8], out: &mut [u8], last: bool) -> io::Result<Step> {
        let (r, st) = self.0.code(input, out, if last { FINISH } else { RUN });
        match r {
            OK | STREAM_END => Ok(st),
            DATA_ERROR => Err(damaged("xz: the data is damaged")),
            FORMAT_ERROR => Err(damaged("xz: not xz data")),
            BUF_ERROR => Err(damaged("xz: the data ends too early")),
            OPTIONS_ERROR => Err(damaged("xz: unsupported options in the data")),
            MEM_ERROR | MEMLIMIT_ERROR => Err(io::Error::new(io::ErrorKind::OutOfMemory, "xz: not enough memory")),
            _ => Err(damaged(format!("xz: decoding failed ({r})"))),
        }
    }
}

pub(super) struct Encoder(Stream);

impl Encoder {
    pub(super) fn new(api: &'static Api, preset: u32, extreme: bool, threads: usize) -> io::Result<Self> {
        let preset = preset.min(9) | if extreme { PRESET_EXTREME } else { 0 };
        let mut st = Stream::new(api);
        let r = match api.stream_encoder_mt {
            Some(mt) if threads > 1 => {
                let mut opts = LzmaMt::zeroed();
                opts.threads = threads.clamp(1, 256) as u32;
                opts.preset = preset;
                opts.check = CHECK_CRC64;
                // Use fewer threads when all of them would not fit in a quarter of the RAM.
                if let Some(usage) = api.stream_encoder_mt_memusage {
                    let budget = quarter_ram();
                    // SAFETY: `opts` is a fully initialised `lzma_mt`; the call only reads it.
                    while opts.threads > 1 && unsafe { usage(&opts) } > budget {
                        opts.threads -= 1;
                    }
                }
                // SAFETY: `st.s` is a zeroed stream and `opts` a fully initialised `lzma_mt`.
                unsafe { mt(&mut *st.s, &opts) }
            }
            // SAFETY: `st.s` is a zeroed stream.
            _ => unsafe { (api.easy_encoder)(&mut *st.s, preset, CHECK_CRC64) },
        };
        if r != OK {
            return Err(init_error(r));
        }
        Ok(Self(st))
    }
}

impl EncodeStep for Encoder {
    fn step(&mut self, input: &[u8], out: &mut [u8], finish: bool) -> io::Result<Step> {
        let (r, st) = self.0.code(input, out, if finish { FINISH } else { RUN });
        match r {
            OK | STREAM_END => Ok(st),
            MEM_ERROR | MEMLIMIT_ERROR => Err(io::Error::new(io::ErrorKind::OutOfMemory, "xz: not enough memory")),
            _ => Err(io::Error::other(format!("xz: compression failed ({r})"))),
        }
    }
}
