//! BPF plumbing shared by NFUA OS programs that load BPF objects.
//!
//! Two layers:
//! - [`sys`]: thin wrappers around the raw `bpf(2)` commands (pins, links, iterators, program
//!   info) and [`sys::Map`], a map handle that checks every key and value buffer against the
//!   map's kernel sizes before an element call; the unchecked element calls are `unsafe`. None
//!   of this needs a library.
//! - [`Libbpf`]: `libbpf.so.1` opened at run time with `dlopen`, used only where libbpf is worth
//!   having (CO-RE relocation and loading of an object file, ring buffer reading). A program that
//!   uses it keeps starting on a system without libbpf; it just reports BPF as unavailable.

pub mod libbpf;
pub mod sys;

pub use libbpf::{Libbpf, Object, RingBuffer};
pub use sys::{AttachType, Map, MapInfo, ProgInfo};

/// `errno` as text, for messages.
pub fn errno_text(code: i32) -> String {
    std::io::Error::from_raw_os_error(code.abs()).to_string()
}
