//! Instant ejection detection: the BPF `.exit` callback pushes one [`ExitEvent`] into the
//! `exit_events` ring buffer, whose epoll fd sits in the main loop's `poll()` set. The daemon
//! wakes the moment the kernel ejects the scheduler (watchdog stall, SysRq-S, a BPF error)
//! and logs why, instead of noticing `/sys/kernel/sched_ext/state` on its next tick.

use std::os::raw::{c_int, c_void};
use std::sync::Mutex;

use crate::bpf_ffi::{self, BpfMap, RingBuffer};

/// Must match `NFUA_EXIT_REASON_LEN` / `NFUA_EXIT_MSG_LEN` in `nfua_sched.bpf.c`.
pub const REASON_LEN: usize = 128;
pub const MSG_LEN: usize = 256;
/// Size of `struct nfua_exit_event`: `kind`, `pad`, `exit_code`, `reason`, `msg`.
pub const EVENT_SIZE: usize = 4 + 4 + 8 + REASON_LEN + MSG_LEN;

/// Why sched_ext left (`struct scx_exit_info`, trimmed to what is worth logging).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitEvent {
    pub kind: i32,
    pub exit_code: i64,
    pub reason: String,
    pub msg: String,
}

fn c_str(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

impl ExitEvent {
    /// Decode one ring buffer record; `None` when it is not a whole `nfua_exit_event`.
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < EVENT_SIZE {
            return None;
        }
        let kind = i32::from_ne_bytes(data[0..4].try_into().ok()?);
        let exit_code = i64::from_ne_bytes(data[8..16].try_into().ok()?);
        let reason = c_str(&data[16..16 + REASON_LEN]);
        let msg = c_str(&data[16 + REASON_LEN..EVENT_SIZE]);
        Some(Self { kind, exit_code, reason, msg })
    }

    /// `enum scx_exit_kind` by its kernel value (identical on 7.0 and 7.3; 7.3 adds 68, 69,
    /// 1027 and 1028).
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            0 => "none",
            1 => "done",
            64 => "unregistered",
            65 => "unregistered by bpf",
            66 => "unregistered by kernel",
            67 => "sysrq",
            68 => "parent exiting",
            69 => "killed by parent",
            1024 => "runtime error",
            1025 => "bpf error",
            1026 => "runnable task stall",
            1027 => "reenqueue limit",
            1028 => "rescue overload",
            _ => "unknown",
        }
    }

    /// The kernel's watchdog saw a runnable task wait past `timeout_ms`.
    pub fn is_stall(&self) -> bool {
        self.kind == 1026
    }

    /// The scheduler's own clean shutdown (link destroyed by this daemon).
    pub fn is_clean(&self) -> bool {
        matches!(self.kind, 0 | 1 | 64)
    }

    /// One log line.
    pub fn describe(&self) -> String {
        let mut s = format!("kind={} ({}) exit_code={}", self.kind, self.kind_name(), self.exit_code);
        if !self.reason.is_empty() {
            s.push_str(&format!(" reason=\"{}\"", self.reason));
        }
        if !self.msg.is_empty() {
            s.push_str(&format!(" msg=\"{}\"", self.msg));
        }
        s
    }
}

/// Records delivered by `ring_buffer__consume` (the callback runs on the main thread).
static RECEIVED: Mutex<Option<ExitEvent>> = Mutex::new(None);

unsafe extern "C" fn on_record(_ctx: *mut c_void, data: *mut c_void, size: usize) -> c_int {
    if data.is_null() {
        return 0;
    }
    // SAFETY: libbpf hands us `size` readable bytes of the committed record.
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, size) };
    if let Some(ev) = ExitEvent::parse(bytes) {
        if let Ok(mut g) = RECEIVED.lock() {
            g.get_or_insert(ev);
        }
    }
    0
}

/// The `exit_events` ring buffer reader.
pub struct ExitWatch {
    rb: *mut RingBuffer,
}

impl ExitWatch {
    /// `None` when the map is missing or libbpf cannot set the reader up (then the sysfs state
    /// check remains the only detection).
    pub fn new(map: *mut BpfMap) -> Option<Self> {
        if map.is_null() {
            return None;
        }
        // SAFETY: `map` belongs to a loaded object that outlives this reader (dropped first).
        let fd = unsafe { bpf_ffi::bpf_map__fd(map) };
        if fd < 0 {
            return None;
        }
        // SAFETY: valid ring buffer map fd and a 'static callback; opts may be NULL.
        let rb = unsafe { bpf_ffi::ring_buffer__new(fd, Some(on_record), std::ptr::null_mut(), std::ptr::null()) };
        (!rb.is_null()).then_some(Self { rb })
    }

    /// Readable when a record is waiting (add to `poll()`).
    pub fn fd(&self) -> c_int {
        // SAFETY: `rb` is a live ring buffer manager.
        unsafe { bpf_ffi::ring_buffer__epoll_fd(self.rb) }
    }

    /// Drain without blocking; the ejection record if one arrived.
    pub fn take(&mut self) -> Option<ExitEvent> {
        // SAFETY: `rb` is live; consume never blocks.
        unsafe { bpf_ffi::ring_buffer__consume(self.rb) };
        RECEIVED.lock().ok().and_then(|mut g| g.take())
    }
}

impl Drop for ExitWatch {
    fn drop(&mut self) {
        if !self.rb.is_null() {
            // SAFETY: freed once; the pointer is cleared right after.
            unsafe { bpf_ffi::ring_buffer__free(self.rb) };
            self.rb = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: i32, code: i64, reason: &str, msg: &str) -> Vec<u8> {
        let mut v = Vec::with_capacity(EVENT_SIZE);
        v.extend_from_slice(&kind.to_ne_bytes());
        v.extend_from_slice(&0u32.to_ne_bytes());
        v.extend_from_slice(&code.to_ne_bytes());
        let mut r = [0u8; REASON_LEN];
        r[..reason.len()].copy_from_slice(reason.as_bytes());
        v.extend_from_slice(&r);
        let mut m = [0u8; MSG_LEN];
        m[..msg.len()].copy_from_slice(msg.as_bytes());
        v.extend_from_slice(&m);
        v
    }

    #[test]
    fn a_watchdog_ejection_is_decoded_and_described() {
        let ev = ExitEvent::parse(&record(1026, 0, "runnable task stall", "nfua-wm[812] failed to run for 15.1s")).unwrap();
        assert_eq!(ev.kind_name(), "runnable task stall");
        assert!(ev.is_stall());
        assert!(!ev.is_clean());
        assert_eq!(
            ev.describe(),
            "kind=1026 (runnable task stall) exit_code=0 reason=\"runnable task stall\" msg=\"nfua-wm[812] failed to run for 15.1s\""
        );
        // The neighbours are told apart, not lumped into "unknown".
        let named = |k: i32| ExitEvent::parse(&record(k, 0, "", "")).unwrap().kind_name();
        assert_eq!(
            [named(1024), named(1025), named(1027), named(1028), named(68), named(69), named(4242)],
            ["runtime error", "bpf error", "reenqueue limit", "rescue overload", "parent exiting", "killed by parent", "unknown"]
        );
        assert!(!ExitEvent::parse(&record(1025, 0, "", "")).unwrap().is_stall());
    }

    #[test]
    fn sysrq_and_clean_exits_are_told_apart() {
        let sysrq = ExitEvent::parse(&record(67, 0, "disabled by sysrq-S", "")).unwrap();
        assert_eq!(sysrq.kind_name(), "sysrq");
        assert!(!sysrq.is_clean());
        assert_eq!(sysrq.describe(), "kind=67 (sysrq) exit_code=0 reason=\"disabled by sysrq-S\"");
        let ours = ExitEvent::parse(&record(64, 0, "", "")).unwrap();
        assert!(ours.is_clean());
    }

    #[test]
    fn short_or_unterminated_records_are_safe() {
        assert!(ExitEvent::parse(&[0u8; EVENT_SIZE - 1]).is_none());
        let mut full = record(1024, -22, "", "");
        // Fill reason and msg without any NUL: read to the field end, never past it.
        for b in &mut full[16..EVENT_SIZE] {
            *b = b'x';
        }
        let ev = ExitEvent::parse(&full).unwrap();
        assert_eq!((ev.reason.len(), ev.msg.len(), ev.exit_code), (REASON_LEN, MSG_LEN, -22));
        assert_eq!(EVENT_SIZE, 400);
    }
}
