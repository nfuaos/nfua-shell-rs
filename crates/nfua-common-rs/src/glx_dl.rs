//! Runtime-loaded `libX11` / `libGL` entry points (GLX 1.3+), shared by the window manager's
//! OpenGL presenter and the frame-skip proof of `nfua-latency-probe`.
//!
//! Nothing is linked: the libraries are opened with `dlopen` the first time a caller asks and are
//! never closed again (drivers leave threads and exit handlers behind). [`Library::x11`] and
//! [`Library::gl`] open their library once per process and hand out that same handle afterwards,
//! so repeated callers never grow the loader's reference count. A missing library or symbol only
//! means `None`, so callers fall back to plain X11.
//!
//! [`glx_functions!`](crate::glx_functions) declares a table of C functions that is either complete
//! or not there at all.

use std::ffi::{c_void, CStr};
use std::ptr::NonNull;
use std::sync::OnceLock;

/// An Xlib `Display *`, GLX config or context.
pub type Ptr = *mut c_void;
/// An X resource id as Xlib sees it.
pub type Xid = libc::c_ulong;

/// GLX and GL enumerants used by NFUA OS.
pub mod consts {
    use libc::{c_int, c_uint};

    pub const GLX_DOUBLEBUFFER: c_int = 5;
    pub const GLX_RED_SIZE: c_int = 8;
    pub const GLX_DEPTH_SIZE: c_int = 12;
    pub const GLX_STENCIL_SIZE: c_int = 13;
    pub const GLX_CONFIG_CAVEAT: c_int = 0x20;
    pub const GLX_NONE: c_int = 0x8000;
    pub const GLX_VISUAL_ID: c_int = 0x800B;
    pub const GLX_DRAWABLE_TYPE: c_int = 0x8010;
    pub const GLX_WINDOW_BIT: c_int = 1;
    pub const GLX_PIXMAP_BIT: c_int = 2;
    pub const GLX_RENDER_TYPE: c_int = 0x8011;
    pub const GLX_RGBA_BIT: c_int = 1;
    pub const GLX_RGBA_TYPE: c_int = 0x8014;
    pub const GLX_SAMPLES: c_int = 100_001;
    pub const GLX_BIND_TO_TEXTURE_RGB_EXT: c_int = 0x20D0;
    pub const GLX_BIND_TO_TEXTURE_RGBA_EXT: c_int = 0x20D1;
    pub const GLX_BIND_TO_TEXTURE_TARGETS_EXT: c_int = 0x20D3;
    pub const GLX_TEXTURE_2D_BIT_EXT: c_int = 2;
    pub const GLX_Y_INVERTED_EXT: c_int = 0x20D4;
    pub const GLX_TEXTURE_FORMAT_EXT: c_int = 0x20D5;
    pub const GLX_TEXTURE_TARGET_EXT: c_int = 0x20D6;
    pub const GLX_TEXTURE_FORMAT_RGB_EXT: c_int = 0x20D9;
    pub const GLX_TEXTURE_FORMAT_RGBA_EXT: c_int = 0x20DA;
    pub const GLX_TEXTURE_2D_EXT: c_int = 0x20DC;
    pub const GLX_FRONT_LEFT_EXT: c_int = 0x20DE;

    pub const GL_QUADS: c_uint = 7;
    pub const GL_NEAREST: c_int = 0x2600;
    pub const GL_TEXTURE_2D: c_uint = 0x0DE1;
    pub const GL_SCISSOR_TEST: c_uint = 0x0C11;
    pub const GL_DITHER: c_uint = 0x0BD0;
    pub const GL_UNSIGNED_BYTE: c_uint = 0x1401;
    pub const GL_RGBA: c_uint = 0x1908;
    pub const GL_RGBA8: c_int = 0x8058;
    pub const GL_VERSION: c_uint = 0x1F02;
    pub const GL_EXTENSIONS: c_uint = 0x1F03;
    pub const GL_TEXTURE_ENV: c_uint = 0x2300;
    pub const GL_TEXTURE_ENV_MODE: c_uint = 0x2200;
    pub const GL_REPLACE: c_int = 0x1E01;
    pub const GL_MODULATE: c_int = 0x2100;
    pub const GL_BLEND: c_uint = 0x0BE2;
    pub const GL_SRC_ALPHA: c_uint = 0x0302;
    pub const GL_ONE_MINUS_SRC_ALPHA: c_uint = 0x0303;
    pub const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
    pub const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
    pub const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
    pub const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
    pub const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
    pub const GL_CLAMP_TO_EDGE: c_int = 0x812F;
    pub const GL_FRAMEBUFFER: c_uint = 0x8D40;
    pub const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
    pub const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
    // Used by the frame-skip proof (scissored clears, video sync).
    pub const GLX_X_RENDERABLE: c_int = 0x8012;
    pub const GLX_X_VISUAL_TYPE: c_int = 0x22;
    pub const GLX_TRUE_COLOR: c_int = 0x8002;
    pub const GL_VENDOR: c_uint = 0x1F00;
    pub const GL_RENDERER: c_uint = 0x1F01;
}

/// Declare a table of C functions loaded through a symbol finder:
///
/// ```ignore
/// glx_functions!(Gl {
///     clear = c"glClear" (c_uint);
///     get_string = c"glGetString" (c_uint) -> *const c_char;
/// });
/// // SAFETY: the finder returns the documented functions.
/// let gl = unsafe { Gl::load(lib.finder()) }?;
/// ```
#[macro_export]
macro_rules! glx_functions {
    ($table:ident { $($name:ident = $symbol:literal ($($arg:ty),*) $(-> $ret:ty)?;)+ }) => {
        struct $table { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+ }

        impl $table {
            /// # Safety
            /// `find` must return the functions these symbols are documented to be.
            unsafe fn load(
                find: impl Fn(&::std::ffi::CStr) -> Option<::std::ptr::NonNull<::std::ffi::c_void>>,
            ) -> Option<Self> {
                Some(Self { $($name: {
                    type F = unsafe extern "C" fn($($arg),*) $(-> $ret)?;
                    let address = find($symbol)?;
                    // SAFETY: the signatures are those of the public headers; see above for the addresses.
                    unsafe { ::std::mem::transmute::<::std::ptr::NonNull<::std::ffi::c_void>, F>(address) }
                },)+ })
            }
        }
    };
}

/// A shared library opened for the life of the process.
#[derive(Debug, Clone, Copy)]
pub struct Library(NonNull<c_void>);

// SAFETY: a `dlopen` handle is process-global and `dlsym` is thread-safe.
unsafe impl Send for Library {}
// SAFETY: see above.
unsafe impl Sync for Library {}

impl Library {
    /// Open `name` (an soname such as `libGL.so.1`); never closed again.
    pub fn open(name: &CStr) -> Option<Self> {
        // SAFETY: opening the system's X and GL libraries runs only their own initialisers.
        NonNull::new(unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) }).map(Self)
    }

    /// `libX11.so.6`, opened once per process.
    pub fn x11() -> Option<Self> {
        static X11: OnceLock<Option<Library>> = OnceLock::new();
        *X11.get_or_init(|| Self::open(c"libX11.so.6"))
    }

    /// `libGL.so.1` (the GLVND dispatcher or the vendor's own), opened once per process.
    pub fn gl() -> Option<Self> {
        static GL: OnceLock<Option<Library>> = OnceLock::new();
        *GL.get_or_init(|| Self::open(c"libGL.so.1"))
    }

    /// Address of `name`, if the library defines it.
    pub fn symbol(&self, name: &CStr) -> Option<NonNull<c_void>> {
        // SAFETY: the handle stays valid for the life of the process.
        NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) })
    }

    /// A finder for [`glx_functions!`](crate::glx_functions) tables.
    pub fn finder(self) -> impl Fn(&CStr) -> Option<NonNull<c_void>> {
        move |name| self.symbol(name)
    }
}

/// `name` is one of the space separated words of `list` (GL / GLX extension strings).
pub fn listed(list: &str, name: &str) -> bool {
    list.split_ascii_whitespace().any(|e| e == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libc::{c_char, c_int};

    #[test]
    fn extensions_are_matched_as_whole_words() {
        let list = "GLX_EXT_swap_control_tear GLX_EXT_texture_from_pixmap ";
        assert!(listed(list, "GLX_EXT_texture_from_pixmap"));
        assert!(!listed(list, "GLX_EXT_swap_control"));
        assert!(!listed("", "GLX_EXT_swap_control"));
    }

    crate::glx_functions!(Libc {
        strlen = c"strlen" (*const c_char) -> usize;
        abs = c"abs" (c_int) -> c_int;
    });

    #[test]
    fn tables_load_completely_or_not_at_all() {
        let libc_so = Library::open(c"libc.so.6").expect("libc is always there");
        // SAFETY: strlen and abs are the C library's own.
        let t = unsafe { Libc::load(libc_so.finder()) }.expect("both symbols exist");
        // SAFETY: a NUL-terminated literal.
        assert_eq!(unsafe { (t.strlen)(c"nfua".as_ptr()) }, 4);
        // SAFETY: plain integer function.
        assert_eq!(unsafe { (t.abs)(-7) }, 7);
        let none = |_: &CStr| None;
        // SAFETY: the finder never returns anything.
        assert!(unsafe { Libc::load(none) }.is_none());
        assert!(Library::open(c"libnfua-does-not-exist.so.9").is_none());
        assert!(libc_so.symbol(c"nfua_no_such_symbol").is_none());
    }

    #[test]
    fn the_x_and_gl_libraries_are_opened_once() {
        // Same handle every time (or `None` every time on a system without the library).
        let a = Library::x11().map(|l| l.0);
        let b = Library::x11().map(|l| l.0);
        assert_eq!(a, b);
        let a = Library::gl().map(|l| l.0);
        let b = Library::gl().map(|l| l.0);
        assert_eq!(a, b);
    }
}
