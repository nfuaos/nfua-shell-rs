//! Loading a system library at run time by its exact SONAME.

use std::ffi::{c_void, CStr};

/// An open shared library. It is never closed: the function pointers taken from it live in
/// process-wide `OnceLock`s, so the library has to stay mapped for the life of the process.
pub(super) struct Lib(*mut c_void);

// SAFETY: a `dlopen` handle is a plain token that may be used from any thread; `dlsym` is
// thread-safe in glibc and musl.
unsafe impl Send for Lib {}
// SAFETY: see above, the handle is never mutated.
unsafe impl Sync for Lib {}

impl Lib {
    /// Open `soname` (for example `libzstd.so.1`) with `RTLD_NOW | RTLD_LOCAL`.
    pub(super) fn open(soname: &CStr) -> Option<Self> {
        // SAFETY: `soname` is a valid NUL-terminated string; `dlopen` either returns a handle
        // or NULL. Running the library's constructors is the expected effect.
        let h = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            None
        } else {
            Some(Self(h))
        }
    }

    /// The address of `name`, or `None` when the library does not export it.
    pub(super) fn addr(&self, name: &CStr) -> Option<*mut c_void> {
        // SAFETY: the handle is a live `dlopen` handle and `name` is NUL-terminated.
        let p = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }
}

/// Look up a function symbol and give it the function pointer type `$ty`.
///
/// The caller states the C prototype through `$ty`; it must match the header exactly.
macro_rules! sym {
    ($lib:expr, $name:literal, $ty:ty) => {
        match $lib.addr($name) {
            // SAFETY: `$ty` is an `unsafe extern "C" fn` type written from the C prototype of
            // the symbol in the library's header, and a non-NULL code address from `dlsym`
            // has the size and representation of a function pointer.
            Some(p) => Some(unsafe { std::mem::transmute::<*mut std::ffi::c_void, $ty>(p) }),
            None => None,
        }
    };
}
pub(super) use sym;
