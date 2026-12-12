//! `libbpf.so.1` opened at run time. Only the few entry points that are worth a library are used:
//! loading an object (CO-RE relocation, BTF, verifier log) and reading a ring buffer.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;

type OpenMem = unsafe extern "C" fn(*const c_void, usize, *const c_void) -> *mut c_void;
type ObjLoad = unsafe extern "C" fn(*mut c_void) -> c_int;
type ObjClose = unsafe extern "C" fn(*mut c_void);
type FindByName = unsafe extern "C" fn(*const c_void, *const c_char) -> *mut c_void;
type ItemFd = unsafe extern "C" fn(*const c_void) -> c_int;
type PrintFn = Option<unsafe extern "C" fn(c_int, *const c_char, *mut c_void) -> c_int>;
type SetPrint = unsafe extern "C" fn(PrintFn) -> PrintFn;
type SampleFn = Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> c_int>;
type RbNew = unsafe extern "C" fn(c_int, SampleFn, *mut c_void, *const c_void) -> *mut c_void;
type RbConsume = unsafe extern "C" fn(*mut c_void) -> c_int;
type RbEpollFd = unsafe extern "C" fn(*const c_void) -> c_int;
type RbFree = unsafe extern "C" fn(*mut c_void);

extern "C" {
    fn vsnprintf(buf: *mut c_char, n: usize, fmt: *const c_char, ap: *mut c_void) -> c_int;
}

/// The entry points of `libbpf.so.1`.
pub struct Libbpf {
    open_mem: OpenMem,
    load: ObjLoad,
    close: ObjClose,
    find_prog: FindByName,
    prog_fd: ItemFd,
    find_map: FindByName,
    map_fd: ItemFd,
    set_print: SetPrint,
    rb_new: RbNew,
    rb_consume: RbConsume,
    rb_epoll_fd: RbEpollFd,
    rb_free: RbFree,
}

// SAFETY: plain function pointers into a library that is never unloaded.
unsafe impl Send for Libbpf {}
unsafe impl Sync for Libbpf {}

static LIB: OnceLock<Result<Libbpf, String>> = OnceLock::new();

thread_local! {
    static LOG: RefCell<Option<String>> = const { RefCell::new(None) };
    /// One formatting buffer per thread, made on the first message and reused.
    static FMT: RefCell<Vec<c_char>> = const { RefCell::new(Vec::new()) };
}

/// libbpf's print callback takes a C `va_list`. On x86-64 that is an array type and arrives as
/// a pointer, on aarch64 it is a struct larger than 16 bytes that the ABI passes by reference,
/// and on riscv64 it is a plain pointer: in all three `*mut c_void` is exactly what the caller
/// passes and what `vsnprintf` expects. Other targets keep no log.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64"))]
unsafe extern "C" fn collect_log(_level: c_int, fmt: *const c_char, args: *mut c_void) -> c_int {
    // The verifier log arrives as one message; keep all of it (the failing instruction is last).
    if LOG.with(|l| l.borrow().is_none()) {
        return 0;
    }
    let text = FMT.with(|b| {
        let mut buf = b.borrow_mut();
        if buf.is_empty() {
            buf.resize(1 << 20, 0);
        }
        let n = vsnprintf(buf.as_mut_ptr(), buf.len(), fmt, args);
        (n > 0).then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    });
    if let Some(text) = text {
        LOG.with(|l| {
            if let Some(log) = l.borrow_mut().as_mut() {
                if log.len() < 4 << 20 {
                    log.push_str(&text);
                }
            }
        });
    }
    0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
unsafe extern "C" fn collect_log(_level: c_int, _fmt: *const c_char, _args: *mut c_void) -> c_int {
    0
}

impl Libbpf {
    /// The library, opened once per process. `Err` says why BPF cannot be used here.
    pub fn get() -> Result<&'static Libbpf, String> {
        LIB.get_or_init(Self::open).as_ref().map_err(Clone::clone)
    }

    fn open() -> Result<Libbpf, String> {
        // SAFETY: dlopen/dlsym with NUL-terminated names; the handle is kept for the process
        // lifetime and every symbol is cast to the signature libbpf 1.x documents for it.
        unsafe {
            let h = libc::dlopen(c"libbpf.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if h.is_null() {
                return Err("libbpf.so.1 is not installed".into());
            }
            let sym = |name: &CStr| -> Result<*mut c_void, String> {
                let p = libc::dlsym(h, name.as_ptr());
                if p.is_null() {
                    Err(format!("libbpf.so.1 has no {}", name.to_string_lossy()))
                } else {
                    Ok(p)
                }
            };
            Ok(Libbpf {
                open_mem: std::mem::transmute::<*mut c_void, OpenMem>(sym(c"bpf_object__open_mem")?),
                load: std::mem::transmute::<*mut c_void, ObjLoad>(sym(c"bpf_object__load")?),
                close: std::mem::transmute::<*mut c_void, ObjClose>(sym(c"bpf_object__close")?),
                find_prog: std::mem::transmute::<*mut c_void, FindByName>(sym(c"bpf_object__find_program_by_name")?),
                prog_fd: std::mem::transmute::<*mut c_void, ItemFd>(sym(c"bpf_program__fd")?),
                find_map: std::mem::transmute::<*mut c_void, FindByName>(sym(c"bpf_object__find_map_by_name")?),
                map_fd: std::mem::transmute::<*mut c_void, ItemFd>(sym(c"bpf_map__fd")?),
                set_print: std::mem::transmute::<*mut c_void, SetPrint>(sym(c"libbpf_set_print")?),
                rb_new: std::mem::transmute::<*mut c_void, RbNew>(sym(c"ring_buffer__new")?),
                rb_consume: std::mem::transmute::<*mut c_void, RbConsume>(sym(c"ring_buffer__consume")?),
                rb_epoll_fd: std::mem::transmute::<*mut c_void, RbEpollFd>(sym(c"ring_buffer__epoll_fd")?),
                rb_free: std::mem::transmute::<*mut c_void, RbFree>(sym(c"ring_buffer__free")?),
            })
        }
    }

    /// Open and load an object from memory (CO-RE relocated against the running kernel). On
    /// failure the error carries the tail of libbpf's log, verifier output included.
    pub fn load(&'static self, bytes: &'static [u8]) -> Result<Object, String> {
        LOG.with(|l| *l.borrow_mut() = Some(String::new()));
        // SAFETY: the callback only formats into a thread-local buffer.
        let old = unsafe { (self.set_print)(Some(collect_log)) };
        let tail = || {
            let log = LOG.with(|l| l.borrow_mut().take()).unwrap_or_default();
            let start = log.len().saturating_sub(6000);
            let start = (start..log.len()).find(|i| log.is_char_boundary(*i)).unwrap_or(log.len());
            log[start..].trim().to_string()
        };
        // SAFETY: `bytes` lives for the whole program; libbpf copies what it keeps.
        let obj = unsafe { (self.open_mem)(bytes.as_ptr().cast(), bytes.len(), std::ptr::null()) };
        let result = if obj.is_null() {
            Err(format!("the BPF object could not be opened: {}", tail()))
        } else {
            // SAFETY: `obj` is a valid object returned by open_mem.
            let rc = unsafe { (self.load)(obj) };
            if rc != 0 {
                // SAFETY: closing the object we opened.
                unsafe { (self.close)(obj) };
                Err(format!("the kernel refused the BPF programs ({}): {}", crate::errno_text(rc), tail()))
            } else {
                LOG.with(|l| *l.borrow_mut() = None);
                Ok(Object { lib: self, ptr: obj })
            }
        };
        // SAFETY: restoring the previous callback.
        unsafe { (self.set_print)(old) };
        LOG.with(|l| *l.borrow_mut() = None);
        result
    }
}

/// A loaded object. Dropping it closes libbpf's handles; pinned maps, programs and links live on.
pub struct Object {
    lib: &'static Libbpf,
    ptr: *mut c_void,
}

// SAFETY: the object is only used from one thread at a time through `&mut`/`&` methods that call
// thread-safe libbpf getters.
unsafe impl Send for Object {}

impl Object {
    fn item(&self, find: FindByName, get: ItemFd, name: &str) -> Option<BorrowedFd<'_>> {
        let c = CString::new(name).ok()?;
        // SAFETY: valid object and NUL-terminated name; the fd stays open while the object does.
        unsafe {
            let p = find(self.ptr, c.as_ptr());
            if p.is_null() {
                return None;
            }
            let fd = get(p);
            (fd >= 0).then(|| BorrowedFd::borrow_raw(fd))
        }
    }

    pub fn prog_fd(&self, name: &str) -> Option<BorrowedFd<'_>> {
        self.item(self.lib.find_prog, self.lib.prog_fd, name)
    }

    pub fn map_fd(&self, name: &str) -> Option<BorrowedFd<'_>> {
        self.item(self.lib.find_map, self.lib.map_fd, name)
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: closing the object exactly once.
        unsafe { (self.lib.close)(self.ptr) };
    }
}

/// Receives each ring buffer record.
pub type Sink = Box<dyn FnMut(&[u8]) + Send>;

/// A ring buffer reader over any `BPF_MAP_TYPE_RINGBUF` fd (pinned maps included).
pub struct RingBuffer {
    lib: &'static Libbpf,
    ptr: *mut c_void,
    // Boxed so the address handed to libbpf stays put.
    sink: Box<Sink>,
    _map: OwnedFd,
}

unsafe extern "C" fn on_sample(ctx: *mut c_void, data: *mut c_void, size: usize) -> c_int {
    let sink = &mut *(ctx as *mut Sink);
    sink(std::slice::from_raw_parts(data as *const u8, size));
    0
}

// SAFETY: the handle is only used through `&mut self`, and the sink is `Send`.
unsafe impl Send for RingBuffer {}

impl RingBuffer {
    pub fn new(lib: &'static Libbpf, map: OwnedFd, sink: Sink) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        let mut sink = Box::new(sink);
        let ctx = &mut *sink as *mut Sink as *mut c_void;
        // SAFETY: `map` is a ring buffer fd kept open by `self`; `ctx` points into the box we keep.
        let ptr = unsafe { (lib.rb_new)(map.as_raw_fd(), Some(on_sample), ctx, std::ptr::null()) };
        if ptr.is_null() {
            return Err(format!("ring buffer: {}", std::io::Error::last_os_error()));
        }
        Ok(RingBuffer { lib, ptr, sink, _map: map })
    }

    /// Hand every waiting record to the sink; returns how many there were.
    pub fn consume(&mut self) -> usize {
        let _ = &self.sink;
        // SAFETY: valid ring buffer handle.
        let n = unsafe { (self.lib.rb_consume)(self.ptr) };
        n.max(0) as usize
    }

    /// An epoll fd that becomes readable when records arrive.
    pub fn epoll_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: the fd belongs to the ring buffer handle and lives as long as it.
        unsafe { BorrowedFd::borrow_raw((self.lib.rb_epoll_fd)(self.ptr)) }
    }
}

impl Drop for RingBuffer {
    fn drop(&mut self) {
        // SAFETY: freeing the handle exactly once.
        unsafe { (self.lib.rb_free)(self.ptr) };
    }
}

/// Duplicate a borrowed fd into an owned one.
pub fn dup(fd: BorrowedFd<'_>) -> std::io::Result<OwnedFd> {
    use std::os::fd::AsRawFd;
    // SAFETY: F_DUPFD_CLOEXEC returns a new fd we own.
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: fresh fd from the kernel.
        Ok(unsafe { OwnedFd::from_raw_fd(n) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_opens_or_says_why() {
        match Libbpf::get() {
            Ok(_) => {}
            Err(e) => assert!(e.contains("libbpf"), "{e}"),
        }
    }

    #[test]
    fn garbage_is_refused_with_a_message() {
        let Ok(lib) = Libbpf::get() else { return };
        static JUNK: [u8; 64] = [0x7f; 64];
        let err = lib.load(&JUNK).err().expect("junk must not load");
        assert!(err.contains("could not be opened"), "{err}");
    }
}
