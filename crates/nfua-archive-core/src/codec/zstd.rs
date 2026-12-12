//! zstd through `libzstd.so.1`, loaded at run time.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::io;
use std::sync::OnceLock;

use super::dl::{sym, Lib};
use super::stream::{damaged, DecodeStep, EncodeStep, Step};

pub(super) const SONAME: &str = "libzstd.so.1";

/// `ZSTD_inBuffer` from zstd.h.
#[repr(C)]
pub(super) struct InBuffer {
    pub src: *const c_void,
    pub size: usize,
    pub pos: usize,
}

/// `ZSTD_outBuffer` from zstd.h.
#[repr(C)]
pub(super) struct OutBuffer {
    pub dst: *mut c_void,
    pub size: usize,
    pub pos: usize,
}

// Values of the zstd.h enums (C enums are `int`).
const C_COMPRESSION_LEVEL: c_int = 100;
const C_ENABLE_LDM: c_int = 160;
const C_CHECKSUM_FLAG: c_int = 201;
const C_NB_WORKERS: c_int = 400;
const D_WINDOW_LOG_MAX: c_int = 100;
const E_CONTINUE: c_int = 0;
const E_END: c_int = 2;

type Ctx = *mut c_void;

pub(super) struct Api {
    create_dstream: unsafe extern "C" fn() -> Ctx,
    free_dstream: unsafe extern "C" fn(Ctx) -> usize,
    init_dstream: unsafe extern "C" fn(Ctx) -> usize,
    dctx_set_parameter: unsafe extern "C" fn(Ctx, c_int, c_int) -> usize,
    decompress_stream: unsafe extern "C" fn(Ctx, *mut OutBuffer, *mut InBuffer) -> usize,
    create_cctx: unsafe extern "C" fn() -> Ctx,
    free_cctx: unsafe extern "C" fn(Ctx) -> usize,
    cctx_set_parameter: unsafe extern "C" fn(Ctx, c_int, c_int) -> usize,
    compress_stream2: unsafe extern "C" fn(Ctx, *mut OutBuffer, *mut InBuffer, c_int) -> usize,
    is_error: unsafe extern "C" fn(usize) -> c_uint,
    get_error_name: unsafe extern "C" fn(usize) -> *const c_char,
}

fn load() -> Option<Api> {
    let lib = Lib::open(c"libzstd.so.1")?;
    Some(Api {
        create_dstream: sym!(lib, c"ZSTD_createDStream", unsafe extern "C" fn() -> Ctx)?,
        free_dstream: sym!(lib, c"ZSTD_freeDStream", unsafe extern "C" fn(Ctx) -> usize)?,
        init_dstream: sym!(lib, c"ZSTD_initDStream", unsafe extern "C" fn(Ctx) -> usize)?,
        dctx_set_parameter: sym!(lib, c"ZSTD_DCtx_setParameter", unsafe extern "C" fn(Ctx, c_int, c_int) -> usize)?,
        decompress_stream: sym!(
            lib,
            c"ZSTD_decompressStream",
            unsafe extern "C" fn(Ctx, *mut OutBuffer, *mut InBuffer) -> usize
        )?,
        create_cctx: sym!(lib, c"ZSTD_createCCtx", unsafe extern "C" fn() -> Ctx)?,
        free_cctx: sym!(lib, c"ZSTD_freeCCtx", unsafe extern "C" fn(Ctx) -> usize)?,
        cctx_set_parameter: sym!(lib, c"ZSTD_CCtx_setParameter", unsafe extern "C" fn(Ctx, c_int, c_int) -> usize)?,
        compress_stream2: sym!(
            lib,
            c"ZSTD_compressStream2",
            unsafe extern "C" fn(Ctx, *mut OutBuffer, *mut InBuffer, c_int) -> usize
        )?,
        is_error: sym!(lib, c"ZSTD_isError", unsafe extern "C" fn(usize) -> c_uint)?,
        get_error_name: sym!(lib, c"ZSTD_getErrorName", unsafe extern "C" fn(usize) -> *const c_char)?,
    })
}

/// The library, when it is installed.
pub(super) fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

impl Api {
    /// The error text for a result code, or `None` when it is not an error.
    fn error(&self, code: usize) -> Option<String> {
        // SAFETY: `ZSTD_isError` takes any value.
        if unsafe { (self.is_error)(code) } == 0 {
            return None;
        }
        // SAFETY: `ZSTD_getErrorName` returns a pointer to a static NUL-terminated string.
        let p = unsafe { (self.get_error_name)(code) };
        Some(if p.is_null() {
            "unknown error".into()
        } else {
            // SAFETY: non-NULL, static and NUL-terminated (see above).
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        })
    }
}

fn buffers(input: &[u8], out: &mut [u8]) -> (InBuffer, OutBuffer) {
    (
        InBuffer { src: input.as_ptr().cast(), size: input.len(), pos: 0 },
        OutBuffer { dst: out.as_mut_ptr().cast(), size: out.len(), pos: 0 },
    )
}

pub(super) struct Decoder {
    api: &'static Api,
    ctx: Ctx,
    /// The last frame ended and all of its output was handed out.
    frame_done: bool,
}

// SAFETY: a zstd context is not tied to the thread that made it; it is only used through
// `&mut self`, so never from two threads at once.
unsafe impl Send for Decoder {}

impl Decoder {
    pub(super) fn new(api: &'static Api) -> io::Result<Self> {
        // SAFETY: plain constructor; NULL is checked below.
        let ctx = unsafe { (api.create_dstream)() };
        if ctx.is_null() {
            return Err(io::Error::new(io::ErrorKind::OutOfMemory, "zstd: no memory"));
        }
        let d = Self { api, ctx, frame_done: false };
        // SAFETY: `ctx` is a live DStream owned by `d`.
        let r = unsafe { (api.init_dstream)(ctx) };
        if let Some(e) = api.error(r) {
            return Err(io::Error::other(format!("zstd: {e}")));
        }
        // Accept windows as large as the memory budget allows (archives made with `--long`
        // need 128 MiB and more); larger ones fail with a clear error instead of allocating.
        // SAFETY: as above; 27..=31 is in range on 64-bit builds.
        let r = unsafe { (api.dctx_set_parameter)(ctx, D_WINDOW_LOG_MAX, super::zstd_window_log_max() as c_int) };
        if let Some(e) = api.error(r) {
            return Err(io::Error::other(format!("zstd: {e}")));
        }
        Ok(d)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: `ctx` came from `ZSTD_createDStream` and is freed once.
        unsafe { (self.api.free_dstream)(self.ctx) };
    }
}

impl DecodeStep for Decoder {
    fn step(&mut self, input: &[u8], out: &mut [u8], last: bool) -> io::Result<Step> {
        if input.is_empty() && last && self.frame_done {
            return Ok(Step { end: true, ..Step::default() });
        }
        let (mut i, mut o) = buffers(input, out);
        // SAFETY: both buffers describe live slices for the duration of the call; zstd copies
        // what it needs to keep into its own window.
        let r = unsafe { (self.api.decompress_stream)(self.ctx, &mut o, &mut i) };
        if let Some(e) = self.api.error(r) {
            return Err(damaged(format!("zstd: {e}")));
        }
        if i.pos > 0 || o.pos > 0 {
            self.frame_done = r == 0;
        }
        Ok(Step { consumed: i.pos, produced: o.pos, end: false })
    }
}

pub(super) struct Encoder {
    api: &'static Api,
    ctx: Ctx,
}

// SAFETY: see `Decoder`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub(super) fn new(api: &'static Api, level: i32, threads: usize) -> io::Result<Self> {
        // SAFETY: plain constructor; NULL is checked below.
        let ctx = unsafe { (api.create_cctx)() };
        if ctx.is_null() {
            return Err(io::Error::new(io::ErrorKind::OutOfMemory, "zstd: no memory"));
        }
        let e = Self { api, ctx };
        e.set(C_COMPRESSION_LEVEL, level)?;
        e.set(C_CHECKSUM_FLAG, 1)?;
        if threads > 1 {
            // A library built without threads refuses this; it then compresses on one thread.
            let _ = e.set(C_NB_WORKERS, threads.min(200) as c_int);
        }
        if level >= 19 {
            e.set(C_ENABLE_LDM, 1)?;
        }
        Ok(e)
    }

    fn set(&self, param: c_int, value: c_int) -> io::Result<()> {
        // SAFETY: `ctx` is a live CCtx owned by `self`.
        let r = unsafe { (self.api.cctx_set_parameter)(self.ctx, param, value) };
        match self.api.error(r) {
            Some(e) => Err(io::Error::other(format!("zstd: {e}"))),
            None => Ok(()),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: `ctx` came from `ZSTD_createCCtx` and is freed once.
        unsafe { (self.api.free_cctx)(self.ctx) };
    }
}

impl EncodeStep for Encoder {
    fn step(&mut self, input: &[u8], out: &mut [u8], finish: bool) -> io::Result<Step> {
        let (mut i, mut o) = buffers(input, out);
        let op = if finish { E_END } else { E_CONTINUE };
        // SAFETY: both buffers describe live slices for the duration of the call; zstd copies
        // the input it keeps into its own buffers.
        let r = unsafe { (self.api.compress_stream2)(self.ctx, &mut o, &mut i, op) };
        if let Some(e) = self.api.error(r) {
            return Err(io::Error::other(format!("zstd: {e}")));
        }
        Ok(Step { consumed: i.pos, produced: o.pos, end: finish && r == 0 })
    }
}
