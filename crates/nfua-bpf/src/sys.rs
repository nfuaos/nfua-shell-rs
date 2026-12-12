//! Raw `bpf(2)` commands. Every call builds a zeroed `union bpf_attr` larger than any command
//! needs (the kernel accepts trailing zero bytes), so a field can never be left uninitialised.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

const BPF_MAP_LOOKUP_ELEM: i32 = 1;
const BPF_MAP_UPDATE_ELEM: i32 = 2;
const BPF_MAP_DELETE_ELEM: i32 = 3;
const BPF_MAP_GET_NEXT_KEY: i32 = 4;
const BPF_OBJ_PIN: i32 = 6;
const BPF_OBJ_GET: i32 = 7;
const BPF_OBJ_GET_INFO_BY_FD: i32 = 15;
const BPF_LINK_CREATE: i32 = 28;
const BPF_LINK_UPDATE: i32 = 29;
const BPF_ITER_CREATE: i32 = 33;
const BPF_LINK_DETACH: i32 = 34;

/// Map update flags.
pub const BPF_ANY: u64 = 0;
pub const BPF_NOEXIST: u64 = 1;
pub const BPF_EXIST: u64 = 2;

/// `enum bpf_attach_type` values used by NFUA programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum AttachType {
    CgroupInetSockCreate = 2,
    CgroupInet4Connect = 10,
    CgroupInet6Connect = 11,
    CgroupUdp4Sendmsg = 14,
    CgroupUdp6Sendmsg = 15,
    TraceRawTp = 23,
    LsmMac = 27,
    TraceIter = 28,
}

impl AttachType {
    /// Cgroup hooks attach to a cgroup directory; the others need no target.
    pub fn needs_cgroup(self) -> bool {
        matches!(
            self,
            AttachType::CgroupInetSockCreate
                | AttachType::CgroupInet4Connect
                | AttachType::CgroupInet6Connect
                | AttachType::CgroupUdp4Sendmsg
                | AttachType::CgroupUdp6Sendmsg
        )
    }
}

#[repr(C, align(8))]
struct Attr([u8; 160]);

impl Attr {
    fn new() -> Self {
        Attr([0; 160])
    }
    fn u32(&mut self, off: usize, v: u32) -> &mut Self {
        self.0[off..off + 4].copy_from_slice(&v.to_ne_bytes());
        self
    }
    fn u64(&mut self, off: usize, v: u64) -> &mut Self {
        self.0[off..off + 8].copy_from_slice(&v.to_ne_bytes());
        self
    }
    fn ptr<T: ?Sized>(&mut self, off: usize, p: *const T) -> &mut Self {
        self.u64(off, p as *const u8 as usize as u64)
    }
}

fn bpf(cmd: i32, attr: &mut Attr) -> io::Result<i64> {
    // SAFETY: `attr` is a valid, writable buffer of the size passed; every pointer stored in it
    // points into memory the caller keeps alive for the duration of the call.
    let rc = unsafe {
        libc::syscall(libc::SYS_bpf, cmd as libc::c_long, attr.0.as_mut_ptr(), attr.0.len() as libc::c_long)
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn owned(rc: i64) -> OwnedFd {
    // SAFETY: the kernel just returned this new file descriptor and nothing else owns it.
    unsafe { OwnedFd::from_raw_fd(rc as RawFd) }
}

fn c_path(p: &Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

/// Bytes of a plain `#[repr(C)]` value.
///
/// # Safety
/// `T` must be plain data without padding that matters to the reader (the ABI structs of NFUA BPF
/// objects pad explicitly).
pub unsafe fn bytes_of<T>(v: &T) -> &[u8] {
    std::slice::from_raw_parts(v as *const T as *const u8, std::mem::size_of::<T>())
}

/// `bpf_map_type` values with one value per possible CPU.
const PERCPU_TYPES: [u32; 4] = [5, 6, 10, 21];
/// `BPF_MAP_TYPE_ARRAY`.
pub const MAP_TYPE_ARRAY: u32 = 2;
/// `BPF_F_MMAPABLE`.
pub const BPF_F_MMAPABLE: u32 = 1 << 10;

/// What the kernel says about a map (the first fields of `struct bpf_map_info`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapInfo {
    pub map_type: u32,
    pub id: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub map_flags: u32,
    pub name: String,
}

impl MapInfo {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let u32_at = |o: usize| b.get(o..o + 4).map(|s| u32::from_ne_bytes([s[0], s[1], s[2], s[3]]));
        let name = b.get(24..40)?;
        let end = name.iter().position(|c| *c == 0).unwrap_or(16);
        Some(MapInfo {
            map_type: u32_at(0)?,
            id: u32_at(4)?,
            key_size: u32_at(8)?,
            value_size: u32_at(12)?,
            max_entries: u32_at(16)?,
            map_flags: u32_at(20)?,
            name: String::from_utf8_lossy(&name[..end]).into_owned(),
        })
    }

    pub fn is_percpu(&self) -> bool {
        PERCPU_TYPES.contains(&self.map_type)
    }

    /// Bytes one element call reads or writes as the value: `value_size`, or for per-CPU maps
    /// `value_size` rounded up to 8, once per possible CPU (`cpus`).
    pub fn value_len(&self, cpus: usize) -> usize {
        let v = self.value_size as usize;
        if self.is_percpu() {
            v.div_ceil(8) * 8 * cpus.max(1)
        } else {
            v
        }
    }
}

pub fn map_info(map: BorrowedFd<'_>) -> io::Result<MapInfo> {
    let mut buf = [0u8; 96];
    let mut a = Attr::new();
    a.u32(0, map.as_raw_fd() as u32).u32(4, buf.len() as u32).ptr(8, buf.as_mut_ptr());
    bpf(BPF_OBJ_GET_INFO_BY_FD, &mut a)?;
    MapInfo::parse(&buf).ok_or_else(|| io::Error::other("short bpf_map_info"))
}

/// The id of a map (`struct bpf_map_info.id`), as `INET_DIAG_REQ_SK_BPF_STORAGES` wants it.
pub fn map_id(map: BorrowedFd<'_>) -> io::Result<u32> {
    map_info(map).map(|i| i.id)
}

fn sized(what: &str, got: usize, want: usize) -> io::Result<()> {
    if got == want {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{what} is {got} bytes, the map wants {want}")))
    }
}

/// A map that knows the sizes the kernel will read and write: every element call checks the
/// buffers against them first, so a short buffer is an error and never a stray kernel write.
#[derive(Debug)]
pub struct Map {
    fd: OwnedFd,
    info: MapInfo,
    value_len: usize,
}

impl Map {
    pub fn new(fd: OwnedFd) -> io::Result<Self> {
        let info = map_info(fd.as_fd())?;
        let value_len = info.value_len(possible_cpus());
        Ok(Map { fd, info, value_len })
    }

    /// A pinned map below bpffs.
    pub fn open_pinned(path: &Path) -> io::Result<Self> {
        Map::new(obj_get(path)?)
    }

    pub fn info(&self) -> &MapInfo {
        &self.info
    }

    pub fn id(&self) -> u32 {
        self.info.id
    }

    pub fn key_size(&self) -> usize {
        self.info.key_size as usize
    }

    /// The value buffer length of `lookup`/`update` (per-CPU maps: all CPUs).
    pub fn value_len(&self) -> usize {
        self.value_len
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn try_clone_fd(&self) -> io::Result<OwnedFd> {
        self.fd.try_clone()
    }

    /// `Ok(false)` when the key is absent.
    pub fn lookup(&self, key: &[u8], value: &mut [u8]) -> io::Result<bool> {
        sized("key", key.len(), self.key_size())?;
        sized("value", value.len(), self.value_len)?;
        // SAFETY: both buffers have exactly the sizes the kernel reads and writes for this map.
        unsafe { map_lookup_raw(self.as_fd(), key, value) }
    }

    pub fn update(&self, key: &[u8], value: &[u8], flags: u64) -> io::Result<()> {
        sized("key", key.len(), self.key_size())?;
        sized("value", value.len(), self.value_len)?;
        // SAFETY: as above.
        unsafe { map_update_raw(self.as_fd(), key, value, flags) }
    }

    /// `Ok(false)` when the key was already absent.
    pub fn delete(&self, key: &[u8]) -> io::Result<bool> {
        sized("key", key.len(), self.key_size())?;
        // SAFETY: the key has the size the kernel reads.
        unsafe { map_delete_raw(self.as_fd(), key) }
    }

    /// The key after `key` (`None` = the first key); `Ok(false)` at the end.
    pub fn next_key(&self, key: Option<&[u8]>, next: &mut [u8]) -> io::Result<bool> {
        if let Some(k) = key {
            sized("key", k.len(), self.key_size())?;
        }
        sized("next key", next.len(), self.key_size())?;
        // SAFETY: as above.
        unsafe { map_next_key_raw(self.as_fd(), key, next) }
    }

    /// Every key.
    pub fn keys(&self) -> io::Result<Vec<Vec<u8>>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut next = vec![0u8; self.key_size()];
        while self.next_key(out.last().map(Vec::as_slice), &mut next)? {
            out.push(next.clone());
            if out.len() > 1 << 20 {
                return Err(io::Error::other("map key walk does not end"));
            }
        }
        Ok(out)
    }

    /// Delete every key: used to empty the inactive half of a double-buffered map.
    pub fn clear(&self) -> io::Result<usize> {
        let keys = self.keys()?;
        for k in &keys {
            self.delete(k)?;
        }
        Ok(keys.len())
    }

    /// Map the values of a `BPF_F_MMAPABLE` array of 8-byte values into this process.
    pub fn mmap_u64s(&self) -> io::Result<MmapU64s> {
        if self.info.map_type != MAP_TYPE_ARRAY || self.info.map_flags & BPF_F_MMAPABLE == 0 || self.info.value_size != 8 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an mmapable array of 8-byte values"));
        }
        let n = self.info.max_entries as usize;
        // SAFETY: sysconf has no side effects.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
        let len = (n * 8).div_ceil(page) * page;
        // SAFETY: a fresh shared mapping of the map's value area (offset 0), unmapped on drop.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, self.fd.as_raw_fd(), 0)
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(MmapU64s { ptr: ptr as *mut u8, bytes: len, n })
    }
}

/// The values of an mmapable array, each read and written as one atomic 64-bit word.
#[derive(Debug)]
pub struct MmapU64s {
    ptr: *mut u8,
    /// Bytes mapped (whole pages).
    bytes: usize,
    n: usize,
}

// SAFETY: the mapping is only reached through atomics.
unsafe impl Send for MmapU64s {}
unsafe impl Sync for MmapU64s {}

impl MmapU64s {
    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Element `i`, or `None` past the end.
    pub fn get(&self, i: usize) -> Option<&std::sync::atomic::AtomicU64> {
        if i >= self.n {
            return None;
        }
        // SAFETY: inside the mapping (n * 8 <= bytes), 8-byte aligned (page aligned base), and the
        // mapping lives as long as `self`. Every other writer uses whole-word stores as well.
        Some(unsafe { &*(self.ptr.add(i * 8) as *const std::sync::atomic::AtomicU64) })
    }
}

impl Drop for MmapU64s {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the mapping made in `mmap_u64s`.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.bytes) };
    }
}

/// `BPF_MAP_UPDATE_ELEM` without size checks (use [`Map::update`]).
///
/// # Safety
/// The kernel reads `key_size` bytes from `key` and the map's full value length (per-CPU maps:
/// `round_up(value_size, 8) * possible CPUs`) from `value`. Both slices must be at least that
/// long, or the kernel reads past them.
pub unsafe fn map_update_raw(map: BorrowedFd<'_>, key: &[u8], value: &[u8], flags: u64) -> io::Result<()> {
    let mut a = Attr::new();
    a.u32(0, map.as_raw_fd() as u32).ptr(8, key.as_ptr()).ptr(16, value.as_ptr()).u64(24, flags);
    bpf(BPF_MAP_UPDATE_ELEM, &mut a).map(|_| ())
}

/// `BPF_MAP_LOOKUP_ELEM` without size checks (use [`Map::lookup`]); `Ok(false)` when absent.
///
/// # Safety
/// The kernel reads `key_size` bytes from `key` and writes the map's full value length into
/// `value` (see [`map_update_raw`]). A shorter `value` is memory corruption.
pub unsafe fn map_lookup_raw(map: BorrowedFd<'_>, key: &[u8], value: &mut [u8]) -> io::Result<bool> {
    let mut a = Attr::new();
    a.u32(0, map.as_raw_fd() as u32).ptr(8, key.as_ptr()).ptr(16, value.as_mut_ptr());
    match bpf(BPF_MAP_LOOKUP_ELEM, &mut a) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `BPF_MAP_DELETE_ELEM` without size checks (use [`Map::delete`]); `Ok(false)` when absent.
///
/// # Safety
/// `key` must be at least the map's `key_size` long.
pub unsafe fn map_delete_raw(map: BorrowedFd<'_>, key: &[u8]) -> io::Result<bool> {
    let mut a = Attr::new();
    a.u32(0, map.as_raw_fd() as u32).ptr(8, key.as_ptr());
    match bpf(BPF_MAP_DELETE_ELEM, &mut a) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `BPF_MAP_GET_NEXT_KEY` without size checks (use [`Map::next_key`]).
///
/// # Safety
/// `key` (when given) and `next` must both be at least the map's `key_size` long; the kernel
/// writes `key_size` bytes into `next`.
pub unsafe fn map_next_key_raw(map: BorrowedFd<'_>, key: Option<&[u8]>, next: &mut [u8]) -> io::Result<bool> {
    let mut a = Attr::new();
    a.u32(0, map.as_raw_fd() as u32).ptr(16, next.as_mut_ptr());
    if let Some(k) = key {
        a.ptr(8, k.as_ptr());
    }
    match bpf(BPF_MAP_GET_NEXT_KEY, &mut a) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn obj_pin(fd: BorrowedFd<'_>, path: &Path) -> io::Result<()> {
    let p = c_path(path)?;
    let mut a = Attr::new();
    a.ptr(0, p.as_ptr()).u32(8, fd.as_raw_fd() as u32);
    bpf(BPF_OBJ_PIN, &mut a).map(|_| ())
}

pub fn obj_get(path: &Path) -> io::Result<OwnedFd> {
    let p = c_path(path)?;
    let mut a = Attr::new();
    a.ptr(0, p.as_ptr());
    bpf(BPF_OBJ_GET, &mut a).map(owned)
}

/// Attach a loaded program. `target` is the cgroup directory for cgroup hooks.
pub fn link_create(prog: BorrowedFd<'_>, target: Option<BorrowedFd<'_>>, kind: AttachType) -> io::Result<OwnedFd> {
    let mut a = Attr::new();
    a.u32(0, prog.as_raw_fd() as u32).u32(4, target.map_or(0, |t| t.as_raw_fd() as u32)).u32(8, kind as u32);
    bpf(BPF_LINK_CREATE, &mut a).map(owned)
}

/// An iterator link limited to one thread (`union bpf_iter_link_info.task.tid`).
pub fn link_create_task_iter(prog: BorrowedFd<'_>, tid: u32) -> io::Result<OwnedFd> {
    // struct { __u32 tid; __u32 pid; __u32 pid_fd; } task;  (the union is 16 bytes)
    let mut info = [0u8; 16];
    info[0..4].copy_from_slice(&tid.to_ne_bytes());
    let mut a = Attr::new();
    a.u32(0, prog.as_raw_fd() as u32)
        .u32(8, AttachType::TraceIter as u32)
        .ptr(16, info.as_ptr())
        .u32(24, info.len() as u32);
    bpf(BPF_LINK_CREATE, &mut a).map(owned)
}

/// Swap the program behind a link in one step (no window without a program).
pub fn link_update(link: BorrowedFd<'_>, new_prog: BorrowedFd<'_>) -> io::Result<()> {
    let mut a = Attr::new();
    a.u32(0, link.as_raw_fd() as u32).u32(4, new_prog.as_raw_fd() as u32);
    bpf(BPF_LINK_UPDATE, &mut a).map(|_| ())
}

/// Detach a link now, while fds or pins of it may still exist (cgroup links; other kinds say
/// `EOPNOTSUPP`). Dropping the last reference detaches too, but only after an RCU grace period
/// and a work item, so a hook could still run for a moment.
pub fn link_detach(link: BorrowedFd<'_>) -> io::Result<()> {
    let mut a = Attr::new();
    a.u32(0, link.as_raw_fd() as u32);
    bpf(BPF_LINK_DETACH, &mut a).map(|_| ())
}

/// Run an iterator link once and collect everything it wrote.
pub fn iter_read(link: BorrowedFd<'_>, limit: usize) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut a = Attr::new();
    a.u32(0, link.as_raw_fd() as u32);
    let fd = bpf(BPF_ITER_CREATE, &mut a).map(owned)?;
    let mut f = std::fs::File::from(fd);
    let mut out = Vec::new();
    f.by_ref().take(limit as u64).read_to_end(&mut out)?;
    Ok(out)
}

/// What the kernel tells about a loaded program.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgInfo {
    pub id: u32,
    pub prog_type: u32,
    pub name: String,
    pub tag: [u8; 8],
    /// Only counted while `kernel.bpf_stats_enabled=1`.
    pub run_cnt: u64,
    pub run_time_ns: u64,
}

impl ProgInfo {
    /// Parse the first bytes of `struct bpf_prog_info`.
    pub fn parse(b: &[u8]) -> Option<Self> {
        let u32_at = |o: usize| b.get(o..o + 4).map(|s| u32::from_ne_bytes(s.try_into().unwrap_or([0; 4])));
        let u64_at = |o: usize| b.get(o..o + 8).map(|s| u64::from_ne_bytes(s.try_into().unwrap_or([0; 8])));
        let name = b.get(64..80)?;
        let end = name.iter().position(|c| *c == 0).unwrap_or(16);
        let mut tag = [0u8; 8];
        tag.copy_from_slice(b.get(8..16)?);
        Some(ProgInfo {
            prog_type: u32_at(0)?,
            id: u32_at(4)?,
            tag,
            name: String::from_utf8_lossy(&name[..end]).into_owned(),
            run_time_ns: u64_at(192).unwrap_or(0),
            run_cnt: u64_at(200).unwrap_or(0),
        })
    }
}

pub fn prog_info(prog: BorrowedFd<'_>) -> io::Result<ProgInfo> {
    let mut buf = [0u8; 232];
    let mut a = Attr::new();
    a.u32(0, prog.as_raw_fd() as u32).u32(4, buf.len() as u32).ptr(8, buf.as_mut_ptr());
    bpf(BPF_OBJ_GET_INFO_BY_FD, &mut a)?;
    ProgInfo::parse(&buf).ok_or_else(|| io::Error::other("short bpf_prog_info"))
}


/// Number of possible CPUs (`/sys/devices/system/cpu/possible`, e.g. `0-15`): the per-CPU
/// value count of per-CPU maps.
pub fn possible_cpus_text(text: &str) -> usize {
    text.trim()
        .split(',')
        .filter_map(|part| match part.split_once('-') {
            Some((a, b)) => Some(b.trim().parse::<usize>().ok()? + 1 - a.trim().parse::<usize>().ok()?),
            None => part.trim().parse::<usize>().ok().map(|_| 1),
        })
        .sum::<usize>()
        .max(1)
}

pub fn possible_cpus() -> usize {
    possible_cpus_text(&std::fs::read_to_string("/sys/devices/system/cpu/possible").unwrap_or_default())
}

/// `/sys/fs/bpf` (or the given folder) is a mounted bpffs.
pub fn is_bpffs(dir: &Path) -> bool {
    const BPF_FS_MAGIC: i64 = 0xcafe_4a11;
    let Ok(p) = c_path(dir) else { return false };
    // SAFETY: `st` is a valid out-parameter and `p` a NUL-terminated path.
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        libc::statfs(p.as_ptr(), &mut st) == 0 && st.f_type as i64 == BPF_FS_MAGIC
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prog_info_parses_known_offsets() {
        let mut b = vec![0u8; 232];
        b[0..4].copy_from_slice(&18u32.to_ne_bytes());
        b[4..8].copy_from_slice(&77u32.to_ne_bytes());
        b[8..16].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        b[64..64 + 14].copy_from_slice(b"fw_sock_create");
        b[192..200].copy_from_slice(&900u64.to_ne_bytes());
        b[200..208].copy_from_slice(&3u64.to_ne_bytes());
        let p = ProgInfo::parse(&b).unwrap();
        assert_eq!(p.prog_type, 18);
        assert_eq!(p.id, 77);
        assert_eq!(p.name, "fw_sock_create");
        assert_eq!(p.tag, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((p.run_cnt, p.run_time_ns), (3, 900));
        assert!(ProgInfo::parse(&b[..40]).is_none());
    }

    #[test]
    fn attr_writes_fields_at_their_offsets() {
        let mut a = Attr::new();
        a.u32(0, 7).u64(8, 0x1122_3344_5566_7788).u32(24, 9);
        assert_eq!(&a.0[0..4], &7u32.to_ne_bytes());
        assert_eq!(&a.0[8..16], &0x1122_3344_5566_7788u64.to_ne_bytes());
        assert_eq!(&a.0[24..28], &9u32.to_ne_bytes());
        assert!(a.0[28..].iter().all(|b| *b == 0));
    }

    #[test]
    fn possible_cpu_lists() {
        assert_eq!(possible_cpus_text("0-15\n"), 16);
        assert_eq!(possible_cpus_text("0"), 1);
        assert_eq!(possible_cpus_text("0-3,8-11"), 8);
        assert_eq!(possible_cpus_text(""), 1);
        assert!(possible_cpus() >= 1);
    }

    fn info(map_type: u32, key_size: u32, value_size: u32) -> MapInfo {
        MapInfo { map_type, id: 1, key_size, value_size, max_entries: 4, map_flags: 0, name: "m".into() }
    }

    #[test]
    fn map_info_parses_known_offsets() {
        let mut b = vec![0u8; 96];
        for (o, v) in [(0, 9u32), (4, 31), (8, 4), (12, 16), (20, 1024)] {
            b[o..o + 4].copy_from_slice(&v.to_ne_bytes());
        }
        b[16..20].copy_from_slice(&2u32.to_ne_bytes());
        b[24..30].copy_from_slice(b"fw_hit");
        let i = MapInfo::parse(&b).unwrap();
        assert_eq!((i.map_type, i.id, i.key_size, i.value_size, i.max_entries, i.map_flags), (9, 31, 4, 16, 2, 1024));
        assert_eq!(i.name, "fw_hit");
        assert!(MapInfo::parse(&b[..30]).is_none());
    }

    #[test]
    fn value_length_follows_the_kernel_abi() {
        // A plain hash: exactly value_size.
        assert_eq!(info(1, 4, 12).value_len(16), 12);
        // Per-CPU kinds: rounded up to 8, once per possible CPU.
        for t in PERCPU_TYPES {
            assert_eq!(info(t, 4, 12).value_len(16), 16 * 16, "type {t}");
            assert_eq!(info(t, 4, 16).value_len(3), 48, "type {t}");
        }
        assert_eq!(info(6, 4, 8).value_len(0), 8);
    }

    #[test]
    fn element_calls_refuse_the_wrong_slice_width() {
        // A map handle with fake sizes over /dev/null: the size check fails before any syscall
        // (a real call on this fd would return EINVAL, not the InvalidInput below).
        let fd: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let m = Map { fd, info: info(6, 4, 8), value_len: info(6, 4, 8).value_len(4) };
        assert_eq!(m.value_len(), 32);
        // Ours: InvalidInput without an errno. The kernel's errors always carry one.
        let ours = |e: io::Error| e.kind() == io::ErrorKind::InvalidInput && e.raw_os_error().is_none();
        let short = |r: io::Result<bool>| ours(r.unwrap_err());
        let mut v8 = [0u8; 8];
        let mut v32 = [0u8; 32];
        assert!(short(m.lookup(&[0; 4], &mut v8)), "one CPU's worth of a per-CPU value");
        assert!(short(m.lookup(&[0; 2], &mut v32)), "short key");
        assert!(ours(m.update(&[0; 4], &v8, BPF_ANY).unwrap_err()));
        assert!(short(m.delete(&[0; 8])));
        let mut k3 = [0u8; 3];
        assert!(short(m.next_key(None, &mut k3)));
        assert!(short(m.next_key(Some(&[0; 5]), &mut [0u8; 4])));
        // The right widths reach the kernel (which refuses /dev/null with its own error).
        let e = m.lookup(&[0; 4], &mut v32).unwrap_err();
        assert!(e.raw_os_error().is_some(), "{e}");
        assert!(m.mmap_u64s().is_err());
    }

    #[test]
    fn only_cgroup_hooks_need_a_cgroup() {
        assert!(AttachType::CgroupInetSockCreate.needs_cgroup());
        assert!(AttachType::CgroupUdp6Sendmsg.needs_cgroup());
        assert!(!AttachType::LsmMac.needs_cgroup());
        assert!(!AttachType::TraceRawTp.needs_cgroup());
    }

    #[test]
    fn calls_without_privilege_fail_cleanly() {
        // Any fd that is not a BPF object is refused by the kernel, never undefined behaviour.
        let f = std::fs::File::open("/dev/null").unwrap();
        let fd = f.as_fd_for_test();
        assert!(map_info(fd).is_err());
        assert!(Map::new(f.try_clone().unwrap().into()).is_err());
        assert!(obj_get(Path::new("/nonexistent/nfua-test-pin")).is_err());
        assert!(!is_bpffs(Path::new("/nonexistent")));
    }

    trait AsFdForTest {
        fn as_fd_for_test(&self) -> BorrowedFd<'_>;
    }
    impl AsFdForTest for std::fs::File {
        fn as_fd_for_test(&self) -> BorrowedFd<'_> {
            use std::os::fd::AsFd;
            self.as_fd()
        }
    }
}
