//! The control page: one `memfd` shared by the layer and the daemon, sealed against resizing,
//! laid out as a single `#[repr(C)]` struct of atomics. Nothing here ever blocks.
//!
//! Slot hand-off (state in the low 8 bits, ring generation in the high 24 bits):
//!
//! ```text
//!  layer (present thread)                       daemon (encode thread)
//!  FREE --claim--> WRITING --submit ok--> READY --take--> ENCODING --done--> FREE
//!                     |                                                    ^
//!                     +--------------- submit failed (abort) --------------+
//! ```
//!
//! Every transition is a CAS on the full value including the generation, so a slot of an old
//! ring can never be confused with the same index of a new one. The game's queue never waits on
//! anything the daemon does: a slot that is not FREE simply means "drop this frame".

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::PROTO_VERSION;

pub const MAGIC: u32 = 0x5043_464E; // "NFCP"
pub const MAX_SLOTS: usize = 8;

// `present_work` bits (daemon writes, layer reads once per present).
/// Replay or Record armed: copy frames on the CFR grid.
pub const WORK_CAPTURE: u32 = 1 << 0;
/// One lossless screenshot requested.
pub const WORK_SHOT: u32 = 1 << 1;
/// The Alt+Z menu is open: draw it.
pub const WORK_MENU: u32 = 1 << 2;
/// A toast is showing.
pub const WORK_TOAST: u32 = 1 << 3;

// Slot states.
pub const SLOT_FREE: u32 = 0;
pub const SLOT_WRITING: u32 = 1;
pub const SLOT_READY: u32 = 2;
pub const SLOT_ENCODING: u32 = 3;

// Slot flags.
pub const SLOT_FLAG_ENCODE: u32 = 1 << 0;
pub const SLOT_FLAG_SHOT: u32 = 1 << 1;

// Menu flags (`UiState::flags`).
pub const UI_REPLAY_ON: u32 = 1 << 0;
pub const UI_RECORD_ON: u32 = 1 << 1;
pub const UI_MIC_MUTED: u32 = 1 << 2;
pub const UI_HUD_ON: u32 = 1 << 3;
/// Capture is not available on this device (the menu greys the capture cards out).
pub const UI_CAPTURE_OFF: u32 = 1 << 4;

pub const TOAST_MAX: usize = 120;

#[inline]
pub const fn pack_slot(state: u32, gen: u32) -> u32 {
    (state & 0xff) | (gen << 8)
}

#[inline]
pub const fn slot_state(v: u32) -> u32 {
    v & 0xff
}

#[inline]
pub const fn slot_gen(v: u32) -> u32 {
    v >> 8
}

/// Generations are 24-bit; 0 means "no ring".
#[inline]
pub const fn next_gen(gen: u32) -> u32 {
    let n = (gen + 1) & 0x00ff_ffff;
    if n == 0 {
        1
    } else {
        n
    }
}

#[repr(C)]
pub struct SlotDesc {
    /// Frame sequence of this ring, strictly increasing in submission order. With
    /// `SYNC_TIMELINE` it is also the timeline value signalled when the copy is complete; with
    /// `SYNC_LAYER` it only orders the frames (the slot turns READY once the copy is done).
    pub tl_value: AtomicU64,
    /// Presentation time (CLOCK_MONOTONIC ns, snapped to the CFR grid).
    pub pts_ns: AtomicU64,
    /// `w << 32 | h` of the copied area.
    pub extent: AtomicU64,
    pub flags: AtomicU32,
    _pad: u32,
}

/// Alt+Z menu state, written by the daemon and rendered by the layer's background thread.
#[repr(C)]
pub struct UiState {
    /// Bumped after every change (the layer repaints when it moves).
    pub seq: AtomicU32,
    pub flags: AtomicU32,
    /// Hovered / keyboard-selected card (`u32::MAX` = none).
    pub hover: AtomicU32,
    /// Replay buffer length shown on the card.
    pub replay_secs: AtomicU32,
    /// Virtual cursor, `x << 32 | y` in swapchain pixels.
    pub cursor_xy: AtomicU64,
    /// CLOCK_MONOTONIC ns the current recording started (0 = not recording).
    pub rec_start_ns: AtomicU64,
    /// Toast visible until this CLOCK_MONOTONIC ns.
    pub toast_until_ns: AtomicU64,
    /// Seqlock for `toast` (odd = being written).
    pub toast_seq: AtomicU32,
    pub toast_len: AtomicU32,
    pub toast: [AtomicU8; TOAST_MAX],
}

#[repr(C)]
pub struct Stats {
    pub captured: AtomicU64,
    pub dropped_no_slot: AtomicU64,
    pub dropped_submit: AtomicU64,
    pub encoded: AtomicU64,
    /// Last time the layer presented (watchdog for the input grab).
    pub last_present_ns: AtomicU64,
}

#[repr(C, align(64))]
pub struct CtlPage {
    pub magic: AtomicU32,
    pub ver: AtomicU32,
    pub present_work: AtomicU32,
    pub ring_gen: AtomicU32,
    /// CFR period (0 = every present).
    pub capture_period_ns: AtomicU64,
    /// Next CFR tick (layer-owned; 0 = start a new grid at the next present).
    pub next_tick_ns: AtomicU64,
    pub slot_state: [AtomicU32; MAX_SLOTS],
    pub slot_desc: [SlotDesc; MAX_SLOTS],
    pub ui: UiState,
    pub stats: Stats,
}

pub const CTL_PAGE_SIZE: usize = std::mem::size_of::<CtlPage>();

impl CtlPage {
    // ----- layer (present thread) ----------------------------------------------------------

    /// Claim a FREE slot of generation `gen` among the first `n` (never waits).
    pub fn claim_free(&self, gen: u32, n: usize) -> Option<usize> {
        (0..n.min(MAX_SLOTS)).find(|&s| {
            self.slot_state[s]
                .compare_exchange(
                    pack_slot(SLOT_FREE, gen),
                    pack_slot(SLOT_WRITING, gen),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
        })
    }

    /// Describe the frame in a WRITING slot (only its claimer writes it).
    pub fn fill(&self, s: usize, f: &ReadySlot) {
        let d = &self.slot_desc[s];
        d.tl_value.store(f.tl_value, Ordering::Relaxed);
        d.pts_ns.store(f.pts_ns, Ordering::Relaxed);
        d.extent.store(((f.w as u64) << 32) | f.h as u64, Ordering::Relaxed);
        d.flags.store(f.flags, Ordering::Relaxed);
    }

    /// A filled WRITING slot becomes READY (its copy is complete or timeline-signalled).
    pub fn mark_ready(&self, s: usize, gen: u32) -> bool {
        self.slot_state[s]
            .compare_exchange(
                pack_slot(SLOT_WRITING, gen),
                pack_slot(SLOT_READY, gen),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// The copy into `s` was submitted: hand it to the daemon.
    pub fn publish(&self, s: usize, gen: u32, f: &ReadySlot) -> bool {
        self.fill(s, f);
        self.slot_state[s]
            .compare_exchange(
                pack_slot(SLOT_WRITING, gen),
                pack_slot(SLOT_READY, gen),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// The submit failed: the slot goes back to FREE.
    pub fn abort(&self, s: usize, gen: u32) {
        let _ = self.slot_state[s].compare_exchange(
            pack_slot(SLOT_WRITING, gen),
            pack_slot(SLOT_FREE, gen),
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }

    /// A new ring of `n` slots: every slot FREE under `gen`, published last.
    pub fn reset_ring(&self, gen: u32, n: usize) {
        for (s, slot) in self.slot_state.iter().enumerate() {
            let st = if s < n { SLOT_FREE } else { SLOT_WRITING };
            slot.store(pack_slot(st, gen), Ordering::Release);
        }
        self.next_tick_ns.store(0, Ordering::Relaxed);
        self.ring_gen.store(gen, Ordering::Release);
    }

    /// Every slot of ring `gen` is FREE (nothing left for the daemon to read).
    pub fn all_free(&self, gen: u32, n: usize) -> bool {
        self.slot_state[..n.min(MAX_SLOTS)].iter().all(|s| s.load(Ordering::Acquire) == pack_slot(SLOT_FREE, gen))
    }

    // ----- daemon (encode thread) ----------------------------------------------------------

    /// Take the oldest READY slot of `gen` among the first `n` (lowest sequence value).
    /// Returns `(slot, desc)`. Slots past `n` are never handed out, whatever the page says, so
    /// a peer that marks them READY cannot make us index past the imported ring.
    pub fn take_ready(&self, gen: u32, n: usize) -> Option<(usize, ReadySlot)> {
        let mut best: Option<(usize, u64)> = None;
        for (s, st) in self.slot_state.iter().enumerate().take(n.min(MAX_SLOTS)) {
            if st.load(Ordering::Acquire) == pack_slot(SLOT_READY, gen) {
                let v = self.slot_desc[s].tl_value.load(Ordering::Relaxed);
                if best.is_none_or(|(_, bv)| v < bv) {
                    best = Some((s, v));
                }
            }
        }
        let (s, _) = best?;
        self.slot_state[s]
            .compare_exchange(
                pack_slot(SLOT_READY, gen),
                pack_slot(SLOT_ENCODING, gen),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .ok()?;
        let d = &self.slot_desc[s];
        let ext = d.extent.load(Ordering::Relaxed);
        Some((
            s,
            ReadySlot {
                tl_value: d.tl_value.load(Ordering::Relaxed),
                pts_ns: d.pts_ns.load(Ordering::Relaxed),
                w: (ext >> 32) as u32,
                h: ext as u32,
                flags: d.flags.load(Ordering::Relaxed),
            },
        ))
    }

    /// The daemon is done with `s` (its own GPU work on it completed).
    pub fn release(&self, s: usize, gen: u32) -> bool {
        self.slot_state[s]
            .compare_exchange(
                pack_slot(SLOT_ENCODING, gen),
                pack_slot(SLOT_FREE, gen),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    // ----- menu ------------------------------------------------------------------------------

    /// Set the toast text (seqlock writer: one writer, the daemon).
    pub fn set_toast(&self, text: &str, until_ns: u64) {
        let bytes = truncate_utf8(text, TOAST_MAX);
        let seq = self.ui.toast_seq.fetch_add(1, Ordering::AcqRel);
        debug_assert!(seq.is_multiple_of(2));
        for (i, cell) in self.ui.toast.iter().enumerate() {
            cell.store(bytes.get(i).copied().unwrap_or(0), Ordering::Relaxed);
        }
        self.ui.toast_len.store(bytes.len() as u32, Ordering::Relaxed);
        self.ui.toast_until_ns.store(until_ns, Ordering::Relaxed);
        self.ui.toast_seq.fetch_add(1, Ordering::Release);
        self.ui.seq.fetch_add(1, Ordering::Release);
    }

    /// Read the toast (seqlock reader). `None` if a write raced every retry.
    pub fn toast(&self) -> Option<(String, u64)> {
        for _ in 0..8 {
            let a = self.ui.toast_seq.load(Ordering::Acquire);
            if !a.is_multiple_of(2) {
                std::hint::spin_loop();
                continue;
            }
            let len = (self.ui.toast_len.load(Ordering::Relaxed) as usize).min(TOAST_MAX);
            let bytes: Vec<u8> = self.ui.toast[..len].iter().map(|c| c.load(Ordering::Relaxed)).collect();
            let until = self.ui.toast_until_ns.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            if self.ui.toast_seq.load(Ordering::Relaxed) == a {
                return Some((String::from_utf8_lossy(&bytes).into_owned(), until));
            }
        }
        None
    }
}

/// A READY slot taken by the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadySlot {
    pub tl_value: u64,
    pub pts_ns: u64,
    pub w: u32,
    pub h: u32,
    pub flags: u32,
}

fn truncate_utf8(s: &str, max: usize) -> &[u8] {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

// ---------------------------------------------------------------------------------------------
// CFR grid
// ---------------------------------------------------------------------------------------------

/// Constant-frame-rate decimation (pure). A present at `now` is captured if it is the first one
/// at or after `next_tick`; its timestamp is snapped to that tick. Missed ticks are skipped (a
/// slow game gives longer frame durations, nothing is invented).
///
/// Returns `(pts, new_next_tick)` when the present is captured.
pub fn cfr_step(period_ns: u64, next_tick: u64, now: u64) -> Option<(u64, u64)> {
    // Both values come from the shared page: saturating maths, never a panic or a wrap.
    if period_ns == 0 {
        return Some((now, 0));
    }
    if next_tick == 0 {
        return Some((now, now.saturating_add(period_ns)));
    }
    if now < next_tick {
        return None;
    }
    let skipped = (now - next_tick) / period_ns;
    let pts = next_tick.saturating_add(skipped.saturating_mul(period_ns));
    Some((pts, pts.saturating_add(period_ns)))
}

impl CtlPage {
    /// Present thread: is this present on the grid? Only the present thread writes the tick.
    pub fn cfr_due(&self, now: u64) -> Option<u64> {
        let period = self.capture_period_ns.load(Ordering::Relaxed);
        let next = self.next_tick_ns.load(Ordering::Relaxed);
        let (pts, nt) = cfr_step(period, next, now)?;
        self.next_tick_ns.store(nt, Ordering::Relaxed);
        Some(pts)
    }
}

// ---------------------------------------------------------------------------------------------
// The shared mapping
// ---------------------------------------------------------------------------------------------

/// A mapped control page. Unmapped on drop.
pub struct CtlMap {
    ptr: *mut CtlPage,
}

unsafe impl Send for CtlMap {}
unsafe impl Sync for CtlMap {}

impl std::ops::Deref for CtlMap {
    type Target = CtlPage;
    fn deref(&self) -> &CtlPage {
        // SAFETY: mapped for the lifetime of `self`, size checked, zero-initialised atomics.
        unsafe { &*self.ptr }
    }
}

impl Drop for CtlMap {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, CTL_PAGE_SIZE);
        }
    }
}

const REQUIRED_SEALS: libc::c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;

unsafe fn map_fd(fd: RawFd) -> io::Result<*mut CtlPage> {
    let p = libc::mmap(
        ptr::null_mut(),
        CTL_PAGE_SIZE,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED,
        fd,
        0,
    );
    if p == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(p as *mut CtlPage)
}

impl CtlMap {
    /// Daemon: create a new sealed page (magic and version set). Returns the fd to send.
    pub fn create() -> io::Result<(OwnedFd, CtlMap)> {
        let name = c"nfua-capture-ctl";
        let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::ftruncate(raw, CTL_PAGE_SIZE as libc::off_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, REQUIRED_SEALS) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let map = CtlMap { ptr: unsafe { map_fd(raw)? } };
        map.ver.store(PROTO_VERSION, Ordering::Relaxed);
        map.ui.hover.store(u32::MAX, Ordering::Relaxed);
        map.magic.store(MAGIC, Ordering::Release);
        Ok((fd, map))
    }

    /// Layer: map a page received from the daemon. Refuses anything that could be resized under
    /// us (SIGBUS in the game) or that does not carry our magic and version.
    pub fn open(fd: &OwnedFd) -> io::Result<CtlMap> {
        let raw = fd.as_raw_fd();
        // Seals first: only once SHRINK/GROW/SEAL are in place is the size we read next final.
        // Checking the size before the seals would let the peer shrink the file in between and
        // turn our first access into a SIGBUS.
        let seals = unsafe { libc::fcntl(raw, libc::F_GET_SEALS) };
        if seals < 0 || seals & REQUIRED_SEALS != REQUIRED_SEALS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control page is not sealed"));
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(raw, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFREG || st.st_size as usize != CTL_PAGE_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control page has the wrong size or type"));
        }
        let map = CtlMap { ptr: unsafe { map_fd(raw)? } };
        if map.magic.load(Ordering::Acquire) != MAGIC || map.ver.load(Ordering::Relaxed) != PROTO_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "control page magic/version mismatch"));
        }
        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn rs(tl_value: u64, pts_ns: u64, w: u32, h: u32, flags: u32) -> ReadySlot {
        ReadySlot { tl_value, pts_ns, w, h, flags }
    }

    #[test]
    fn page_is_cache_aligned_and_small() {
        assert_eq!(std::mem::align_of::<CtlPage>(), 64);
        const { assert!(CTL_PAGE_SIZE <= 4096, "one page") };
    }

    #[test]
    fn create_and_open_share_memory() {
        let (fd, a) = CtlMap::create().unwrap();
        let b = CtlMap::open(&fd).unwrap();
        a.present_work.store(WORK_CAPTURE | WORK_MENU, Ordering::Release);
        assert_eq!(b.present_work.load(Ordering::Acquire), WORK_CAPTURE | WORK_MENU);
        assert_eq!(b.ui.hover.load(Ordering::Relaxed), u32::MAX);
        // Sealed: the size can never change under the game.
        assert_ne!(unsafe { libc::ftruncate(fd.as_raw_fd(), 0) }, 0);
    }

    #[test]
    fn open_refuses_unsealed_or_foreign_memfds() {
        let raw = unsafe { libc::memfd_create(c"x".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        unsafe { libc::ftruncate(raw, CTL_PAGE_SIZE as libc::off_t) };
        assert!(CtlMap::open(&fd).is_err(), "unsealed");
        unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, REQUIRED_SEALS) };
        assert!(CtlMap::open(&fd).is_err(), "no magic");
        let raw2 = unsafe { libc::memfd_create(c"y".as_ptr(), libc::MFD_CLOEXEC) };
        let fd2 = unsafe { OwnedFd::from_raw_fd(raw2) };
        unsafe { libc::ftruncate(raw2, 64) };
        assert!(CtlMap::open(&fd2).is_err(), "wrong size");
    }

    #[test]
    fn slot_protocol_full_cycle_and_generation_fencing() {
        let (_fd, p) = CtlMap::create().unwrap();
        p.reset_ring(1, 4);
        let s = p.claim_free(1, 4).unwrap();
        assert!(p.take_ready(1, 4).is_none(), "WRITING is invisible to the daemon");
        assert!(p.publish(s, 1, &rs(7, 1000, 3840, 2160, SLOT_FLAG_ENCODE)));
        let (t, d) = p.take_ready(1, 4).unwrap();
        assert_eq!((t, d.tl_value, d.pts_ns, d.w, d.h), (s, 7, 1000, 3840, 2160));
        assert!(p.release(s, 1));
        // A new ring: stale operations of generation 1 all fail.
        let s2 = p.claim_free(1, 4).unwrap();
        p.reset_ring(2, 4);
        assert!(!p.publish(s2, 1, &rs(8, 2000, 1, 1, 0)), "old-gen publish refused");
        assert!(p.claim_free(1, 4).is_none());
        assert!(p.claim_free(2, 4).is_some());
        // Slots beyond n are never handed out.
        p.reset_ring(3, 2);
        assert!(p.claim_free(3, 8).is_some() && p.claim_free(3, 8).is_some());
        assert!(p.claim_free(3, 8).is_none(), "ring full: drop, never wait");
    }

    #[test]
    fn oldest_ready_first_and_abort() {
        let (_fd, p) = CtlMap::create().unwrap();
        p.reset_ring(5, 3);
        let a = p.claim_free(5, 3).unwrap();
        let b = p.claim_free(5, 3).unwrap();
        let c = p.claim_free(5, 3).unwrap();
        p.publish(b, 5, &rs(20, 0, 1, 1, 0));
        p.publish(a, 5, &rs(30, 0, 1, 1, 0));
        p.abort(c, 5);
        assert_eq!(p.take_ready(5, 3).unwrap().0, b);
        assert_eq!(p.take_ready(5, 3).unwrap().0, a);
        assert!(p.take_ready(5, 3).is_none());
        assert_eq!(p.claim_free(5, 3), Some(c), "aborted slot is free again");
    }

    #[test]
    fn concurrent_producer_consumer_never_loses_or_duplicates() {
        let (fd, p) = CtlMap::create().unwrap();
        let q = Arc::new(CtlMap::open(&fd).unwrap());
        p.reset_ring(9, 4);
        let consumer = {
            let q = q.clone();
            std::thread::spawn(move || {
                let mut got = Vec::new();
                while got.len() < 20_000 {
                    if let Some((s, d)) = q.take_ready(9, 4) {
                        got.push(d.tl_value);
                        assert!(q.release(s, 9));
                    } else {
                        std::hint::spin_loop();
                    }
                }
                got
            })
        };
        let mut v = 0u64;
        let mut dropped = 0u64;
        while v < 20_000 {
            match p.claim_free(9, 4) {
                Some(s) => {
                    v += 1;
                    assert!(p.publish(s, 9, &rs(v, v, 1, 1, 0)));
                }
                None => {
                    dropped += 1;
                    std::thread::yield_now();
                }
            }
        }
        let got = consumer.join().unwrap();
        let mut sorted = got.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 20_000, "every published frame consumed exactly once");
        let _ = dropped;
    }

    #[test]
    fn cfr_grid_decimates_300fps_to_60_and_snaps_pts() {
        let period = 16_666_667;
        let (mut next, mut captured, mut last_pts) = (0u64, 0u32, None::<u64>);
        // 300 fps for one second, with jitter.
        for i in 0..300u64 {
            let now = 1_000_000_000 + i * 3_333_333 + (i * 7919 % 400_000);
            if let Some((pts, nt)) = cfr_step(period, next, now) {
                next = nt;
                if let Some(lp) = last_pts {
                    assert_eq!((pts - lp) % period, 0, "pts on the grid");
                }
                last_pts = Some(pts);
                captured += 1;
            }
        }
        assert!((59..=61).contains(&captured), "{captured}");
        // A slow game (20 fps) skips ticks instead of inventing frames.
        let (mut next, mut n) = (0u64, 0);
        for i in 0..20u64 {
            if let Some((_, nt)) = cfr_step(period, next, i * 50_000_000) {
                next = nt;
                n += 1;
            }
        }
        assert_eq!(n, 20);
        assert_eq!(cfr_step(0, 0, 42), Some((42, 0)), "period 0 = every present");
        assert_eq!(cfr_step(10, 100, 99), None);
        assert_eq!(cfr_step(10, 100, 125), Some((120, 130)));
    }

    #[test]
    fn toast_seqlock_roundtrip_and_utf8_truncation() {
        let (_fd, p) = CtlMap::create().unwrap();
        p.set_toast("Збережено 60 с → CS2", 99);
        assert_eq!(p.toast(), Some(("Збережено 60 с → CS2".into(), 99)));
        let long = "ї".repeat(100);
        p.set_toast(&long, 1);
        let (t, _) = p.toast().unwrap();
        assert!(t.len() <= TOAST_MAX && t.chars().all(|c| c == 'ї'), "cut on a char boundary");
    }

    #[test]
    fn slots_past_the_ring_are_never_taken() {
        let (_fd, p) = CtlMap::create().unwrap();
        p.reset_ring(4, 2);
        // A peer marks a slot beyond its 2-slot ring READY: never handed out.
        p.slot_state[6].store(pack_slot(SLOT_READY, 4), Ordering::Release);
        assert!(p.take_ready(4, 2).is_none(), "slot 6 of a 2-slot ring");
        let s = p.claim_free(4, 2).unwrap();
        p.publish(s, 4, &rs(1, 0, 1, 1, 0));
        assert_eq!(p.take_ready(4, 2).map(|t| t.0), Some(s));
        assert!(p.take_ready(4, 99).is_some_and(|t| t.0 == 6), "n is clamped to MAX_SLOTS, not trusted");
    }

    #[test]
    fn open_checks_seals_before_size() {
        // Sealed but with the wrong size: refused on size, after the seal check passed.
        let raw = unsafe { libc::memfd_create(c"z".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        unsafe { libc::ftruncate(raw, 64) };
        unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, REQUIRED_SEALS) };
        let e = CtlMap::open(&fd).err().unwrap();
        assert!(e.to_string().contains("size"), "{e}");
        // Right size but unsealed: refused on the seals, so a later shrink can never surprise us.
        let raw = unsafe { libc::memfd_create(c"w".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        unsafe { libc::ftruncate(raw, CTL_PAGE_SIZE as libc::off_t) };
        let e = CtlMap::open(&fd).err().unwrap();
        assert!(e.to_string().contains("sealed"), "{e}");
    }

    #[test]
    fn cfr_maths_saturates_on_hostile_values() {
        assert_eq!(cfr_step(u64::MAX, 0, 5), Some((5, u64::MAX)));
        assert_eq!(cfr_step(1, u64::MAX - 1, u64::MAX), Some((u64::MAX, u64::MAX)));
        let (pts, next) = cfr_step(3, 1, u64::MAX).unwrap();
        assert!(pts > u64::MAX - 3 && next == u64::MAX, "on the grid, no wrap");
    }

    #[test]
    fn generations_wrap_without_zero() {
        assert_eq!(next_gen(0x00ff_ffff), 1);
        assert_eq!(next_gen(1), 2);
        assert_eq!(slot_gen(pack_slot(SLOT_READY, 0x00ab_cdef)), 0x00ab_cdef);
        assert_eq!(slot_state(pack_slot(SLOT_READY, 0x00ab_cdef)), SLOT_READY);
    }
}
