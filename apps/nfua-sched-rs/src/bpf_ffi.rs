//! Minimal ABI-exact FFI bindings to the system `libbpf.so.1` shared library.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};

#[repr(C)]
pub struct BpfObject {
    _private: [u8; 0],
}

#[repr(C)]
pub struct BpfMap {
    _private: [u8; 0],
}

#[repr(C)]
pub struct BpfProgram {
    _private: [u8; 0],
}

#[repr(C)]
pub struct BpfLink {
    _private: [u8; 0],
}

#[repr(C)]
pub struct RingBuffer {
    _private: [u8; 0],
}

pub type RingBufferSampleFn = Option<unsafe extern "C" fn(ctx: *mut c_void, data: *mut c_void, size: usize) -> c_int>;

pub type LibbpfPrintFn =
    Option<unsafe extern "C" fn(level: c_int, format: *const c_char, args: *mut c_void) -> c_int>;

extern "C" {
    pub fn bpf_object__open_mem(
        obj_buf: *const c_void,
        obj_buf_sz: usize,
        opts: *const c_void,
    ) -> *mut BpfObject;
    pub fn bpf_object__load(obj: *mut BpfObject) -> c_int;
    pub fn bpf_object__close(obj: *mut BpfObject);
    pub fn bpf_object__find_map_by_name(
        obj: *const BpfObject,
        name: *const c_char,
    ) -> *mut BpfMap;
    pub fn bpf_map__attach_struct_ops(map: *const BpfMap) -> *mut BpfLink;
    pub fn bpf_map__initial_value(map: *const BpfMap, psize: *mut usize) -> *mut c_void;
    pub fn bpf_object__find_program_by_name(
        obj: *const BpfObject,
        name: *const c_char,
    ) -> *mut BpfProgram;
    pub fn bpf_program__set_autoload(prog: *mut BpfProgram, autoload: bool) -> c_int;
    pub fn bpf_map__update_elem(
        map: *const BpfMap,
        key: *const c_void,
        key_sz: usize,
        value: *const c_void,
        value_sz: usize,
        flags: u64,
    ) -> c_int;
    pub fn bpf_map__lookup_elem(
        map: *const BpfMap,
        key: *const c_void,
        key_sz: usize,
        value: *mut c_void,
        value_sz: usize,
        flags: u64,
    ) -> c_int;
    pub fn bpf_map__delete_elem(
        map: *const BpfMap,
        key: *const c_void,
        key_sz: usize,
        flags: u64,
    ) -> c_int;
    pub fn bpf_map__get_next_key(
        map: *const BpfMap,
        cur_key: *const c_void,
        next_key: *mut c_void,
        key_sz: usize,
    ) -> c_int;
    pub fn bpf_link__destroy(link: *mut BpfLink) -> c_int;
    pub fn bpf_map__fd(map: *const BpfMap) -> c_int;
    pub fn ring_buffer__new(
        map_fd: c_int,
        sample_cb: RingBufferSampleFn,
        ctx: *mut c_void,
        opts: *const c_void,
    ) -> *mut RingBuffer;
    pub fn ring_buffer__epoll_fd(rb: *const RingBuffer) -> c_int;
    pub fn ring_buffer__consume(rb: *mut RingBuffer) -> c_int;
    pub fn ring_buffer__free(rb: *mut RingBuffer);
    pub fn libbpf_num_possible_cpus() -> c_int;
    pub fn libbpf_strerror(err: c_int, buf: *mut c_char, size: usize) -> c_int;
    pub fn libbpf_set_print(print: LibbpfPrintFn) -> LibbpfPrintFn;
}

pub fn format_err(code: c_int) -> String {
    let mut buf = [0 as c_char; 256];
    // SAFETY: `buf` is valid for 256 bytes and `libbpf_strerror` NUL-terminates.
    unsafe {
        libbpf_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

pub fn cstr(name: &str) -> CString {
    CString::new(name).expect("interior NUL byte in BPF identifier")
}
