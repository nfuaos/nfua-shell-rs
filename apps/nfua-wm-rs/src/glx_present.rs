//! Finished frames of redirected windows shown through OpenGL (`GLX_EXT_texture_from_pixmap`).
//!
//! Nothing here is touched before the first window is redirected, and nothing is linked: `libX11` and
//! `libGL` are opened at run time. Whatever is missing only means that the caller copies instead.
//!
//! The client's off-screen pixmap is bound as a texture just long enough to copy the finished area into a
//! texture of our own. Everything shown comes from that one, so a repair never sees half-painted contents,
//! and the client's pixmap is free again before the swap waits for its vertical blank.
//!
//! GLX needs an Xlib connection; it is a second one next to the window manager's. Objects made on one are
//! used on the other only after a round trip.
//!
//! Losing that second connection never ends the process: Xlib's exit is replaced, the windows go on with
//! copies, and OpenGL is not touched again.

use crate::geom::Rect;
use libc::{c_char, c_float, c_int, c_uint, c_ulong, c_void};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::ptr::{null, null_mut, NonNull};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Ptr = *mut c_void;
type Xid = c_ulong;
type ErrorHandler = unsafe extern "C" fn(Ptr, Ptr) -> c_int;
type IoErrorHandler = unsafe extern "C" fn(Ptr) -> c_int;
type IoExitHandler = unsafe extern "C" fn(Ptr, Ptr);

const GLX_DOUBLEBUFFER: c_int = 5;
const GLX_RED_SIZE: c_int = 8;
const GLX_DEPTH_SIZE: c_int = 12;
const GLX_STENCIL_SIZE: c_int = 13;
const GLX_CONFIG_CAVEAT: c_int = 0x20;
const GLX_NONE: c_int = 0x8000;
const GLX_VISUAL_ID: c_int = 0x800B;
const GLX_DRAWABLE_TYPE: c_int = 0x8010;
const GLX_WINDOW_BIT: c_int = 1;
const GLX_PIXMAP_BIT: c_int = 2;
const GLX_RENDER_TYPE: c_int = 0x8011;
const GLX_RGBA_BIT: c_int = 1;
const GLX_RGBA_TYPE: c_int = 0x8014;
const GLX_SAMPLES: c_int = 100_001;
const GLX_BIND_TO_TEXTURE_RGB_EXT: c_int = 0x20D0;
const GLX_BIND_TO_TEXTURE_RGBA_EXT: c_int = 0x20D1;
const GLX_BIND_TO_TEXTURE_TARGETS_EXT: c_int = 0x20D3;
const GLX_TEXTURE_2D_BIT_EXT: c_int = 2;
const GLX_Y_INVERTED_EXT: c_int = 0x20D4;
const GLX_TEXTURE_FORMAT_EXT: c_int = 0x20D5;
const GLX_TEXTURE_TARGET_EXT: c_int = 0x20D6;
const GLX_TEXTURE_FORMAT_RGB_EXT: c_int = 0x20D9;
const GLX_TEXTURE_FORMAT_RGBA_EXT: c_int = 0x20DA;
const GLX_TEXTURE_2D_EXT: c_int = 0x20DC;
const GLX_FRONT_LEFT_EXT: c_int = 0x20DE;

const GL_QUADS: c_uint = 7;
const GL_NEAREST: c_int = 0x2600;
const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_SCISSOR_TEST: c_uint = 0x0C11;
const GL_DITHER: c_uint = 0x0BD0;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_RGBA: c_uint = 0x1908;
const GL_RGBA8: c_int = 0x8058;
const GL_VERSION: c_uint = 0x1F02;
const GL_EXTENSIONS: c_uint = 0x1F03;
const GL_TEXTURE_ENV: c_uint = 0x2300;
const GL_TEXTURE_ENV_MODE: c_uint = 0x2200;
const GL_REPLACE: c_int = 0x1E01;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;

/// A table of C functions, complete or not there at all.
macro_rules! functions {
    ($table:ident { $($name:ident = $symbol:literal ($($arg:ty),*) $(-> $ret:ty)?;)+ }) => {
        struct $table { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+ }

        impl $table {
            /// # Safety
            /// `find` must return the functions these symbols are documented to be.
            unsafe fn load(find: impl Fn(&CStr) -> Option<NonNull<c_void>>) -> Option<Self> {
                // SAFETY: the signatures are those of the public headers; see above for the addresses.
                Some(Self { $($name: unsafe {
                    std::mem::transmute::<NonNull<c_void>, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(find($symbol)?)
                },)+ })
            }
        }
    };
}

functions!(X11 {
    open = c"XOpenDisplay" (*const c_char) -> Ptr;
    close = c"XCloseDisplay" (Ptr) -> c_int;
    sync = c"XSync" (Ptr, c_int) -> c_int;
    free = c"XFree" (Ptr) -> c_int;
    connection_number = c"XConnectionNumber" (Ptr) -> c_int;
    set_error_handler = c"XSetErrorHandler" (ErrorHandler) -> Ptr;
    set_io_error_handler = c"XSetIOErrorHandler" (IoErrorHandler) -> Ptr;
    // Since libX11 1.7. Without it a lost connection would end the process, so then there is no OpenGL.
    set_io_exit_handler = c"XSetIOErrorExitHandler" (Ptr, IoExitHandler, Ptr);
});

functions!(Gl {
    query_version = c"glXQueryVersion" (Ptr, *mut c_int, *mut c_int) -> c_int;
    extensions = c"glXQueryExtensionsString" (Ptr, c_int) -> *const c_char;
    proc_address = c"glXGetProcAddressARB" (*const c_char) -> Ptr;
    configs = c"glXGetFBConfigs" (Ptr, c_int, *mut c_int) -> *mut Ptr;
    config_attribute = c"glXGetFBConfigAttrib" (Ptr, Ptr, c_int, *mut c_int) -> c_int;
    create_context = c"glXCreateNewContext" (Ptr, Ptr, c_int, Ptr, c_int) -> Ptr;
    make_current = c"glXMakeContextCurrent" (Ptr, Xid, Xid, Ptr) -> c_int;
    create_window = c"glXCreateWindow" (Ptr, Ptr, Xid, *const c_int) -> Xid;
    destroy_window = c"glXDestroyWindow" (Ptr, Xid);
    create_pixmap = c"glXCreatePixmap" (Ptr, Ptr, Xid, *const c_int) -> Xid;
    destroy_pixmap = c"glXDestroyPixmap" (Ptr, Xid);
    swap_buffers = c"glXSwapBuffers" (Ptr, Xid);
    wait_x = c"glXWaitX" ();
    get_string = c"glGetString" (c_uint) -> *const c_char;
    enable = c"glEnable" (c_uint);
    disable = c"glDisable" (c_uint);
    flush = c"glFlush" ();
    viewport = c"glViewport" (c_int, c_int, c_int, c_int);
    scissor = c"glScissor" (c_int, c_int, c_int, c_int);
    tex_env = c"glTexEnvi" (c_uint, c_uint, c_int);
    tex_parameter = c"glTexParameteri" (c_uint, c_uint, c_int);
    tex_image = c"glTexImage2D" (c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void);
    gen_textures = c"glGenTextures" (c_int, *mut c_uint);
    delete_textures = c"glDeleteTextures" (c_int, *const c_uint);
    bind_texture = c"glBindTexture" (c_uint, c_uint);
    begin = c"glBegin" (c_uint);
    end = c"glEnd" ();
    tex_coord = c"glTexCoord2f" (c_float, c_float);
    vertex = c"glVertex2f" (c_float, c_float);
});

functions!(Extra {
    bind_image = c"glXBindTexImageEXT" (Ptr, Xid, c_int, *const c_int);
    release_image = c"glXReleaseTexImageEXT" (Ptr, Xid, c_int);
    gen_framebuffers = c"glGenFramebuffers" (c_int, *mut c_uint);
    delete_framebuffers = c"glDeleteFramebuffers" (c_int, *const c_uint);
    bind_framebuffer = c"glBindFramebuffer" (c_uint, c_uint);
    framebuffer_texture = c"glFramebufferTexture2D" (c_uint, c_uint, c_uint, c_uint, c_int);
    framebuffer_status = c"glCheckFramebufferStatus" (c_uint) -> c_uint;
});

type SwapInterval = unsafe extern "C" fn(Ptr, Xid, c_int);

/// X errors on the GLX connection. Xlib's own handler would end the process.
static ERRORS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn count_error(_display: Ptr, _event: Ptr) -> c_int {
    ERRORS.fetch_add(1, Ordering::Relaxed);
    0
}

/// The GLX connection is lost. Never reset: the driver still holds on to it, so there is no second one.
static LOST: AtomicBool = AtomicBool::new(false);

/// Replaces Xlib's message.
unsafe extern "C" fn note_io_error(_display: Ptr) -> c_int {
    LOST.store(true, Ordering::Relaxed);
    0
}

/// Replaces Xlib's `exit(1)`; the failed call returns to its caller instead.
unsafe extern "C" fn stay(_display: Ptr, _data: Ptr) {
    LOST.store(true, Ordering::Relaxed);
}

/// `name` is one of the space separated words of `list`.
fn listed(list: &str, name: &str) -> bool {
    list.split_ascii_whitespace().any(|e| e == name)
}

/// What matters about a GLX framebuffer configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Config {
    handle: Ptr,
    visual: u32,
    /// Depth of `visual`.
    depth: u8,
    double: bool,
    window: bool,
    pixmap: bool,
    /// Pixmaps of this kind can be 2D textures without / with an alpha channel.
    rgb: bool,
    rgba: bool,
    /// The first row of such a texture is the top one.
    inverted: bool,
    samples: c_int,
    /// Depth and stencil bits: never needed.
    ballast: c_int,
    slow: bool,
}

impl Config {
    /// For the window the frames are shown in: the root's own visual if possible, so nothing differs from
    /// an ordinary window.
    fn for_window(all: &[Self], depth: u8, root_visual: u32) -> Option<Self> {
        let fits = |c: &&Self| c.window && c.double && c.depth == depth;
        let cost = |c: &&Self| {
            (c.samples, c.slow, c.visual != root_visual, !(c.rgb || c.rgba), c.ballast)
        };
        all.iter().filter(fits).min_by_key(cost).copied()
    }

    /// For the pixmap of a client of this depth.
    fn for_pixmap(all: &[Self], depth: u8) -> Option<Self> {
        let fits = |c: &&Self| c.pixmap && c.depth == depth && (c.rgb || c.rgba);
        all.iter().filter(fits).min_by_key(|c| (c.samples, c.slow, c.double, c.ballast)).copied()
    }

    /// A client's alpha channel is never shown, but a 32-bit pixmap is bound as what it is.
    fn texture_format(&self) -> c_int {
        if self.rgba && (self.depth == 32 || !self.rgb) {
            GLX_TEXTURE_FORMAT_RGBA_EXT
        } else {
            GLX_TEXTURE_FORMAT_RGB_EXT
        }
    }
}

/// The GLX connection with its one context. Lives until the process ends: closing it would only make the
/// next redirect slow.
pub struct Presenter {
    x: X11,
    gl: Gl,
    extra: Extra,
    swap_interval: Option<SwapInterval>,
    dpy: Ptr,
    ctx: Ptr,
    configs: Vec<Config>,
    window: Config,
    /// GLX window the context is bound to, 0 = none.
    current: Cell<Xid>,
}

impl std::fmt::Debug for Presenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presenter").field("visual", &self.window.visual).finish_non_exhaustive()
    }
}

/// What the presenter has to know about the screen.
pub struct Screen {
    pub number: usize,
    pub depth: u8,
    pub root_visual: u32,
    /// Depth of every visual.
    pub depths: HashMap<u32, u8>,
}

impl Presenter {
    /// `None` when anything needed is missing.
    pub fn open(screen: &Screen) -> Option<Rc<Self>> {
        if LOST.load(Ordering::Relaxed) {
            return None;
        }
        let library = |name: &CStr| {
            // SAFETY: opening the system's X and GL libraries runs only their own initialisers.
            NonNull::new(unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) })
        };
        // Never closed again: drivers leave threads and exit handlers behind.
        let (x_lib, gl_lib) = (library(c"libX11.so.6")?, library(c"libGL.so.1")?);
        let symbol = |lib: NonNull<c_void>| {
            // SAFETY: the handle stays valid, see above.
            move |name: &CStr| NonNull::new(unsafe { libc::dlsym(lib.as_ptr(), name.as_ptr()) })
        };
        // SAFETY: the symbols come from the libraries that define them.
        let (x, gl) = unsafe { (X11::load(symbol(x_lib))?, Gl::load(symbol(gl_lib))?) };
        // SAFETY: null stands for `DISPLAY`, the server the window manager is connected to.
        let dpy = unsafe {
            (x.set_error_handler)(count_error);
            (x.set_io_error_handler)(note_io_error);
            (x.open)(null())
        };
        if dpy.is_null() {
            return None;
        }
        // SAFETY: the connection was just opened; the handler needs no data.
        unsafe { (x.set_io_exit_handler)(dpy, stay, null_mut()) };
        match Self::start(&x, &gl, dpy, screen) {
            Some((extra, swap_interval, ctx, configs, window)) => Some(Rc::new(Self {
                x, gl, extra, swap_interval, dpy, ctx, configs, window, current: Cell::new(0),
            })),
            None => {
                if !LOST.load(Ordering::Relaxed) {
                    // SAFETY: the connection was just opened and nothing uses it.
                    unsafe { (x.close)(dpy) };
                }
                None
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn start(
        x: &X11, gl: &Gl, dpy: Ptr, screen: &Screen,
    ) -> Option<(Extra, Option<SwapInterval>, Ptr, Vec<Config>, Config)> {
        let number = screen.number as c_int;
        // SAFETY: plain GLX calls on an open connection; every returned pointer is checked.
        unsafe {
            let (mut major, mut minor) = (0, 0);
            if (gl.query_version)(dpy, &mut major, &mut minor) == 0 || (major, minor) < (1, 3) {
                return None;
            }
            let list = NonNull::new((gl.extensions)(dpy, number).cast_mut())?;
            let list = CStr::from_ptr(list.as_ptr()).to_string_lossy().into_owned();
            if !listed(&list, "GLX_EXT_texture_from_pixmap") {
                return None;
            }
            let address = |name: &CStr| NonNull::new((gl.proc_address)(name.as_ptr()));
            // The framebuffer functions are verified with a context, in `surface`.
            let extra = Extra::load(address)?;
            // An address alone proves nothing, so both are asked for by extension.
            let swap_interval = listed(&list, "GLX_EXT_swap_control")
                .then(|| address(c"glXSwapIntervalEXT"))
                .flatten()
                .map(|p| std::mem::transmute::<NonNull<c_void>, SwapInterval>(p));
            let configs = read_configs(x, gl, dpy, screen);
            let window = Config::for_window(&configs, screen.depth, screen.root_visual)?;
            ERRORS.store(0, Ordering::Relaxed);
            let ctx = (gl.create_context)(dpy, window.handle, GLX_RGBA_TYPE, null_mut(), 1);
            (x.sync)(dpy, 1);
            if ctx.is_null() || ERRORS.swap(0, Ordering::Relaxed) != 0 || LOST.load(Ordering::Relaxed) {
                return None;
            }
            Some((extra, swap_interval, ctx, configs, window))
        }
    }

    /// Visual a window needs to become a [`Surface`].
    pub fn visual(&self) -> u32 {
        self.window.visual
    }

    /// The connection still stands. Looked at before drivers get to use it: not all of them expect a
    /// request to go unanswered.
    pub fn alive(&self) -> bool {
        if LOST.load(Ordering::Relaxed) {
            return false;
        }
        // SAFETY: the connection is never closed, and `p` is one valid entry.
        let gone = unsafe {
            let mut p = libc::pollfd { fd: (self.x.connection_number)(self.dpy), events: 0, revents: 0 };
            libc::poll(&mut p, 1, 0) > 0 && p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        };
        LOST.fetch_or(gone, Ordering::Relaxed);
        !gone
    }

    /// Swaps wait for the vertical blank.
    pub fn vblank(&self) -> bool {
        self.swap_interval.is_some()
    }

    /// Show frames of a client of depth `client` in `back`, a window of this size with [`Self::visual`]
    /// the server already knows.
    pub fn surface(self: &Rc<Self>, back: u32, size: (i32, i32), client: u8) -> Option<Surface> {
        if !self.alive() {
            return None;
        }
        let source = Config::for_pixmap(&self.configs, client)?;
        ERRORS.store(0, Ordering::Relaxed);
        // `Drop` cleans up whatever is there when a step fails.
        let mut s = Surface {
            p: Rc::clone(self), back, win: 0, attached: size, source, named: None, front: None, textures: [0; 2],
            framebuffer: 0,
        };
        if !s.attach(size) {
            return None;
        }
        // SAFETY: the context is current.
        unsafe {
            let text = |what| {
                let t = (self.gl.get_string)(what);
                if t.is_null() { String::new() } else { CStr::from_ptr(t).to_string_lossy().into_owned() }
            };
            let major = text(GL_VERSION).split('.').next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            if major < 3 && !listed(&text(GL_EXTENSIONS), "GL_ARB_framebuffer_object") {
                return None;
            }
            (self.gl.enable)(GL_TEXTURE_2D);
            (self.gl.disable)(GL_DITHER);
            (self.gl.tex_env)(GL_TEXTURE_ENV, GL_TEXTURE_ENV_MODE, GL_REPLACE);
            (self.gl.gen_textures)(2, s.textures.as_mut_ptr());
            for t in s.textures {
                (self.gl.bind_texture)(GL_TEXTURE_2D, t);
                for (what, value) in [
                    (GL_TEXTURE_MIN_FILTER, GL_NEAREST), (GL_TEXTURE_MAG_FILTER, GL_NEAREST),
                    (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE), (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
                ] {
                    (self.gl.tex_parameter)(GL_TEXTURE_2D, what, value);
                }
            }
            (self.extra.gen_framebuffers)(1, &mut s.framebuffer);
        }
        self.settled().then_some(s)
    }

    /// Wait until the server has seen everything; false after any error. Events nobody reads go with it.
    fn settled(&self) -> bool {
        // SAFETY: the connection is open for the whole life of `self`.
        unsafe { (self.x.sync)(self.dpy, 1) };
        ERRORS.swap(0, Ordering::Relaxed) == 0 && !LOST.load(Ordering::Relaxed)
    }

    /// Make the context current on `win`, 0 for none.
    fn bind(&self, win: Xid) -> bool {
        if self.current.get() == win {
            return true;
        }
        let ctx = if win == 0 { null_mut() } else { self.ctx };
        // SAFETY: `win` is a live GLX window of the context's configuration, or nothing.
        let ok = unsafe { (self.gl.make_current)(self.dpy, win, win, ctx) } != 0;
        self.current.set(if ok { win } else { 0 });
        ok
    }

    /// Draw the bound texture over the whole viewport. `low` is the texture row at its bottom.
    ///
    /// # Safety
    /// The context is current.
    unsafe fn quad(&self, low: c_float, high: c_float) {
        // SAFETY: see above.
        unsafe {
            (self.gl.begin)(GL_QUADS);
            let corners = [(-1.0, -1.0, 0.0, low), (1.0, -1.0, 1.0, low), (1.0, 1.0, 1.0, high), (-1.0, 1.0, 0.0, high)];
            for (x, y, s, t) in corners {
                (self.gl.tex_coord)(s, t);
                (self.gl.vertex)(x, y);
            }
            (self.gl.end)();
        }
    }
}

/// # Safety
/// `dpy` is an open connection.
unsafe fn read_configs(x: &X11, gl: &Gl, dpy: Ptr, screen: &Screen) -> Vec<Config> {
    let mut n = 0;
    // SAFETY: the list has `n` entries and is freed once; its handles stay valid with the connection.
    unsafe {
        let list = (gl.configs)(dpy, screen.number as c_int, &mut n);
        if list.is_null() {
            return Vec::new();
        }
        let handles = std::slice::from_raw_parts(list, n.max(0) as usize).to_vec();
        (x.free)(list.cast());
        let read = |handle: Ptr| {
            let get = |what| {
                let mut v = 0;
                if (gl.config_attribute)(dpy, handle, what, &mut v) == 0 { v } else { 0 }
            };
            let visual = get(GLX_VISUAL_ID) as u32;
            let depth = *screen.depths.get(&visual)?;
            let (kinds, texture) = (get(GLX_DRAWABLE_TYPE), get(GLX_BIND_TO_TEXTURE_TARGETS_EXT));
            let bindable = texture & GLX_TEXTURE_2D_BIT_EXT != 0;
            (get(GLX_RENDER_TYPE) & GLX_RGBA_BIT != 0 && get(GLX_RED_SIZE) >= 8).then(|| Config {
                handle, visual, depth,
                double: get(GLX_DOUBLEBUFFER) != 0,
                window: kinds & GLX_WINDOW_BIT != 0,
                pixmap: kinds & GLX_PIXMAP_BIT != 0,
                rgb: bindable && get(GLX_BIND_TO_TEXTURE_RGB_EXT) == 1,
                rgba: bindable && get(GLX_BIND_TO_TEXTURE_RGBA_EXT) == 1,
                inverted: get(GLX_Y_INVERTED_EXT) != 0,
                samples: get(GLX_SAMPLES),
                ballast: get(GLX_DEPTH_SIZE) + get(GLX_STENCIL_SIZE),
                slow: !matches!(get(GLX_CONFIG_CAVEAT), 0 | GLX_NONE),
            })
        };
        handles.into_iter().filter_map(read).collect()
    }
}

/// One window that shows frames through the presenter.
#[derive(Debug)]
pub struct Surface {
    p: Rc<Presenter>,
    back: u32,
    /// GLX name of `back`.
    win: Xid,
    /// Size of `back` when it got that name.
    attached: (i32, i32),
    /// Configuration of the client's pixmaps.
    source: Config,
    /// The client's current pixmap and the GLX name for it.
    named: Option<(u32, Xid)>,
    /// Size of the last finished frame, which `textures[1]` holds.
    front: Option<(i32, i32)>,
    /// The client's pixmap while it is bound, and the finished frame (first row = top).
    textures: [c_uint; 2],
    /// Draws into the finished frame.
    framebuffer: c_uint,
}

impl Surface {
    pub fn vblank(&self) -> bool {
        self.p.vblank()
    }

    /// Size of the frame [`Self::show`] shows.
    pub fn size(&self) -> Option<(i32, i32)> {
        self.front
    }

    /// Name the window for GLX, anew after a resize: a driver may keep its buffers in the old size until the
    /// next swap, and the frame would come out shifted.
    fn attach(&mut self, size: (i32, i32)) -> bool {
        self.detach();
        self.attached = size;
        let p = &self.p;
        // SAFETY: the window exists and has the visual of this configuration.
        self.win = unsafe { (p.gl.create_window)(p.dpy, p.window.handle, self.back.into(), null()) };
        if self.win == 0 || !p.settled() || !p.bind(self.win) {
            return false;
        }
        if let Some(interval) = p.swap_interval {
            // SAFETY: the extension is there and the window is current.
            unsafe { interval(p.dpy, self.win, 1) };
        }
        true
    }

    fn detach(&mut self) {
        let win = std::mem::take(&mut self.win);
        if win != 0 {
            self.p.bind(0);
            // SAFETY: the GLX window is dropped exactly once and no longer current.
            unsafe { (self.p.gl.destroy_window)(self.p.dpy, win) };
        }
    }

    /// Take `area` of the client's `pixmap`, which is `size` large, into the finished frame. The whole
    /// picture is taken when the size is new. False = this window cannot go on this way.
    pub fn take(&mut self, pixmap: u32, size: (i32, i32), area: Rect) -> bool {
        let p = Rc::clone(&self.p);
        if !p.alive() {
            return false;
        }
        let resized = self.front != Some(size);
        let ready = if self.attached == size { p.bind(self.win) } else { self.attach(size) };
        if !ready {
            return false;
        }
        if self.named.is_none_or(|(of, _)| of != pixmap) {
            self.forget_pixmap();
            let attributes = [
                GLX_TEXTURE_TARGET_EXT, GLX_TEXTURE_2D_EXT, GLX_TEXTURE_FORMAT_EXT, self.source.texture_format(), 0,
            ];
            // SAFETY: the caller's pixmap exists on the server and has the depth of this configuration.
            let name = unsafe {
                (p.gl.create_pixmap)(p.dpy, self.source.handle, pixmap.into(), attributes.as_ptr())
            };
            if name == 0 {
                return false;
            }
            self.named = Some((pixmap, name));
            if !p.settled() {
                return false;
            }
        }
        let Some((_, name)) = self.named else { return false };
        // SAFETY: the context is current and all names belong to it.
        unsafe {
            (p.extra.bind_framebuffer)(GL_FRAMEBUFFER, self.framebuffer);
            if resized {
                (p.gl.bind_texture)(GL_TEXTURE_2D, self.textures[1]);
                let (w, h) = size;
                (p.gl.tex_image)(GL_TEXTURE_2D, 0, GL_RGBA8, w, h, 0, GL_RGBA, GL_UNSIGNED_BYTE, null());
                (p.extra.framebuffer_texture)(
                    GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.textures[1], 0,
                );
                if (p.extra.framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                    return false;
                }
                self.front = Some(size);
            }
            // What the server drew into the pixmap so far comes first.
            (p.gl.wait_x)();
            // Again, as late as possible: the software renderer never returns from binding without an answer.
            if !p.alive() {
                return false;
            }
            (p.gl.bind_texture)(GL_TEXTURE_2D, self.textures[0]);
            (p.extra.bind_image)(p.dpy, name, GLX_FRONT_LEFT_EXT, null());
            (p.gl.viewport)(0, 0, size.0, size.1);
            if !resized {
                (p.gl.enable)(GL_SCISSOR_TEST);
                (p.gl.scissor)(area.x, area.y, area.w, area.h);
            }
            let top = if self.source.inverted { 0.0 } else { 1.0 };
            p.quad(top, 1.0 - top);
            (p.gl.disable)(GL_SCISSOR_TEST);
            // The copy is on its way before the client's pixmap is given back.
            (p.gl.flush)();
            (p.extra.release_image)(p.dpy, name, GLX_FRONT_LEFT_EXT);
        }
        true
    }

    /// Show the finished frame. False = this window cannot go on this way.
    pub fn show(&mut self) -> bool {
        let Some((w, h)) = self.front else { return true };
        if !self.p.alive() || !self.p.bind(self.win) {
            return false;
        }
        // SAFETY: the context is current and all names belong to it.
        unsafe {
            (self.p.extra.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (self.p.gl.viewport)(0, 0, w, h);
            (self.p.gl.bind_texture)(GL_TEXTURE_2D, self.textures[1]);
            self.p.quad(1.0, 0.0);
            if !self.p.alive() {
                return false;
            }
            (self.p.gl.swap_buffers)(self.p.dpy, self.win);
        }
        self.p.settled()
    }

    /// The client's pixmap is about to go.
    pub fn forget_pixmap(&mut self) {
        if let Some((_, name)) = self.named.take().filter(|_| self.p.alive()) {
            // SAFETY: the name was made by `glXCreatePixmap` and is dropped exactly once.
            unsafe { (self.p.gl.destroy_pixmap)(self.p.dpy, name) };
            self.p.settled();
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let p = Rc::clone(&self.p);
        if !p.alive() {
            return; // the server dropped its side, and the driver can no longer be asked to
        }
        self.forget_pixmap();
        if self.win != 0 && p.bind(self.win) {
            // SAFETY: the context is current; names that are 0 are ignored.
            unsafe {
                (p.extra.bind_framebuffer)(GL_FRAMEBUFFER, 0);
                (p.extra.delete_framebuffers)(1, &self.framebuffer);
                (p.gl.delete_textures)(2, self.textures.as_ptr());
            }
        }
        self.detach();
        p.settled();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `visual` doubles as the name of a configuration.
    fn config(visual: u32, depth: u8, double: bool) -> Config {
        Config {
            handle: null_mut(), visual, depth, double, window: true, pixmap: true, rgb: true, rgba: depth == 32,
            inverted: true, samples: 0, ballast: 0, slow: false,
        }
    }

    #[test]
    fn extensions_are_matched_as_whole_words() {
        let list = "GLX_EXT_swap_control_tear GLX_EXT_texture_from_pixmap ";
        assert!(listed(list, "GLX_EXT_texture_from_pixmap"));
        assert!(!listed(list, "GLX_EXT_swap_control"));
        assert!(!listed("", "GLX_EXT_swap_control"));
    }

    #[test]
    fn the_target_window_is_double_buffered_and_looks_like_the_root() {
        let all = [
            config(1, 24, false),
            Config { samples: 4, ..config(0x21, 24, true) },
            Config { ballast: 32, ..config(0x21, 24, true) },
            config(0x22, 24, true),
            config(3, 32, true),
            Config { window: false, ..config(0x21, 24, true) },
        ];
        assert_eq!(Config::for_window(&all, 24, 0x21), Some(all[2]), "the root's visual beats saved memory");
        assert_eq!(Config::for_window(&all, 24, 0x99), Some(all[3]));
        assert_eq!(Config::for_window(&all[..1], 24, 1), None, "single-buffered only");
        assert_eq!(Config::for_window(&all, 30, 0x21), None);
    }

    #[test]
    fn the_client_pixmap_gets_a_bindable_configuration_of_its_own_depth() {
        let all = [
            Config { rgb: false, ..config(1, 24, false) },
            Config { ballast: 24, ..config(2, 24, false) },
            config(3, 24, true),
            config(4, 32, false),
            Config { pixmap: false, ..config(5, 24, false) },
        ];
        assert_eq!(Config::for_pixmap(&all, 24), Some(all[1]));
        assert_eq!(Config::for_pixmap(&all, 32), Some(all[3]));
        assert_eq!(Config::for_pixmap(&all, 30), None, "the caller copies instead");
        assert_eq!(all[1].texture_format(), GLX_TEXTURE_FORMAT_RGB_EXT);
        assert_eq!(all[3].texture_format(), GLX_TEXTURE_FORMAT_RGBA_EXT);
        assert_eq!(Config { rgb: false, rgba: true, ..all[2] }.texture_format(), GLX_TEXTURE_FORMAT_RGBA_EXT);
    }
}
