//! Background-thread → GPU staging hand-off with zero CPU copies and zero locks on the present
//! thread.
//!
//! Every HUD texture owns an [`UploadRing`]: [`REGIONS`] host-visible, persistently mapped
//! staging regions with an atomic state each:
//!
//! ```text
//! FREE --bg claims--> WRITING --bg done--> READY(gen) --present claims--> INFLIGHT --fence--> FREE
//!                                            |  superseded by a newer READY  |
//!                                            +------------------------------>+ FREE
//! retire(): FREE / READY / (INFLIGHT on release) -> DEAD.  WRITING is never touched by anyone
//! but the bg thread, so memory is only freed once every region is DEAD (`reapable`).
//! ```
//!
//! The background thread rasterizes into RAM, then copies the finished pixels into a FREE region
//! (on its own CPU, never the game's). The present thread only does an atomic CAS on a READY
//! region and records `vkCmdCopyBufferToImage` from it. If the bg thread is preempted mid-write
//! the present thread simply keeps drawing the texture it already has: it never waits.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::HudPosition;

pub const REGIONS: usize = 3;

const FREE: u64 = 0;
const WRITING: u64 = 1;
const READY: u64 = 2;
const INFLIGHT: u64 = 3;
const DEAD: u64 = 4;

/// Geometry of the pixels in a region: texture content size, the integer GPU replication, the
/// anchor and the already-scaled physical offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudLayoutInfo {
    pub w: u32,
    pub h: u32,
    pub rep: u32,
    pub position: HudPosition,
    pub off_x_px: i32,
    pub off_y_px: i32,
}

fn pos_to_u64(pos: HudPosition) -> u64 {
    match pos {
        HudPosition::TopLeft => 0,
        HudPosition::TopCenter => 1,
        HudPosition::TopRight => 2,
        HudPosition::BottomLeft => 3,
        HudPosition::BottomCenter => 4,
        HudPosition::BottomRight => 5,
    }
}

fn u64_to_pos(v: u64) -> HudPosition {
    match v & 0x7 {
        1 => HudPosition::TopCenter,
        2 => HudPosition::TopRight,
        3 => HudPosition::BottomLeft,
        4 => HudPosition::BottomCenter,
        5 => HudPosition::BottomRight,
        _ => HudPosition::TopLeft,
    }
}

/// `valid:1 | w:12 | h:12 | off_x:12 | off_y:12 | pos:3 | rep:2` (0 = nothing published).
pub fn pack_layout(l: HudLayoutInfo) -> u64 {
    let w = l.w.min(4095) as u64;
    let h = l.h.min(4095) as u64;
    let ox = l.off_x_px.clamp(0, 4095) as u64;
    let oy = l.off_y_px.clamp(0, 4095) as u64;
    let rep = (l.rep.clamp(1, 3) - 1) as u64;
    1 | (w << 1) | (h << 13) | (ox << 25) | (oy << 37) | (pos_to_u64(l.position) << 49) | (rep << 52)
}

pub fn unpack_layout(bits: u64) -> Option<HudLayoutInfo> {
    if bits & 1 == 0 {
        return None;
    }
    Some(HudLayoutInfo {
        w: ((bits >> 1) & 0xFFF) as u32,
        h: ((bits >> 13) & 0xFFF) as u32,
        off_x_px: ((bits >> 25) & 0xFFF) as i32,
        off_y_px: ((bits >> 37) & 0xFFF) as i32,
        position: u64_to_pos(bits >> 49),
        rep: ((bits >> 52) & 0x3) as u32 + 1,
    })
}

/// Result of a bg-thread write attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteResult {
    Written,
    /// All regions busy (present thread holds them in flight): try again next tick.
    NoFreeRegion,
    /// The frame does not fit; the present thread grows the texture.
    TooSmall,
    Retired,
}

pub struct UploadRing {
    base: *mut u8,
    /// Bytes per region (>= `cap_w * cap_h * 4`).
    pub region_bytes: usize,
    state: [AtomicU64; REGIONS],
    gen: [AtomicU64; REGIONS],
    layout: [AtomicU64; REGIONS],
    retired: AtomicBool,
    /// Highest generation written into this ring.
    has_gen: AtomicU64,
    /// `w << 32 | h` of a frame that did not fit (0 = none).
    need: AtomicU64,
}

// The mapped pointer is only dereferenced by the bg thread while it owns a region in WRITING.
unsafe impl Send for UploadRing {}
unsafe impl Sync for UploadRing {}

impl UploadRing {
    /// # Safety
    /// `base` must point to `REGIONS * region_bytes` writable bytes that stay mapped until
    /// [`UploadRing::reapable`] returned `true` after [`UploadRing::retire`].
    pub unsafe fn new(base: *mut u8, region_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            base,
            region_bytes,
            state: [const { AtomicU64::new(FREE) }; REGIONS],
            gen: [const { AtomicU64::new(0) }; REGIONS],
            layout: [const { AtomicU64::new(0) }; REGIONS],
            retired: AtomicBool::new(false),
            has_gen: AtomicU64::new(0),
            need: AtomicU64::new(0),
        })
    }

    pub fn region_offset(&self, r: usize) -> u64 {
        (r * self.region_bytes) as u64
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    pub fn has_gen(&self) -> u64 {
        self.has_gen.load(Ordering::Acquire)
    }

    /// `(w, h)` of a published frame that did not fit, if any.
    pub fn needed(&self) -> Option<(u32, u32)> {
        let n = self.need.load(Ordering::Acquire);
        (n != 0).then_some(((n >> 32) as u32, n as u32))
    }

    // ----- bg thread ---------------------------------------------------------------------------

    /// Copy a packed `w`x`h` RGBA frame into a FREE region and publish it as `gen`.
    pub fn write_frame(&self, rgba: &[u8], w: u32, h: u32, layout_bits: u64, gen: u64) -> WriteResult {
        if self.is_retired() {
            return WriteResult::Retired;
        }
        let bytes = w as usize * h as usize * 4;
        if bytes > self.region_bytes || rgba.len() < bytes {
            self.need.store(((w as u64) << 32) | h as u64, Ordering::Release);
            return WriteResult::TooSmall;
        }
        // A FREE region first; otherwise overwrite the oldest READY one nobody claimed yet (the
        // present thread is not consuming, e.g. the game is paused). The CAS arbitrates against
        // a concurrent `take_latest`.
        let claim = |r: usize, from: u64| {
            self.state[r]
                .compare_exchange(from, WRITING, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        };
        let free = (0..REGIONS).find(|&r| claim(r, FREE));
        let r = match free {
            Some(r) => r,
            None => {
                let mut stale: Vec<usize> = (0..REGIONS)
                    .filter(|&r| self.state[r].load(Ordering::Acquire) == READY)
                    .collect();
                stale.sort_by_key(|&r| self.gen[r].load(Ordering::Relaxed));
                match stale.into_iter().find(|&r| self.gen[r].load(Ordering::Relaxed) < gen && claim(r, READY)) {
                    Some(r) => r,
                    None => return WriteResult::NoFreeRegion,
                }
            }
        };
        // SAFETY: region `r` is exclusively ours while it is WRITING, and the mapping outlives
        // every WRITING state (`reapable` requires all regions DEAD).
        unsafe {
            std::ptr::copy_nonoverlapping(rgba.as_ptr(), self.base.add(r * self.region_bytes), bytes);
        }
        self.gen[r].store(gen, Ordering::Relaxed);
        self.layout[r].store(layout_bits, Ordering::Relaxed);
        self.state[r].store(READY, Ordering::Release);
        // Older READY regions are superseded: hand them back to FREE.
        for o in (0..REGIONS).filter(|&o| o != r) {
            if self.gen[o].load(Ordering::Relaxed) < gen {
                let _ = self.state[o].compare_exchange(READY, FREE, Ordering::AcqRel, Ordering::Relaxed);
            }
        }
        self.has_gen.fetch_max(gen, Ordering::AcqRel);
        self.need.store(0, Ordering::Release);
        WriteResult::Written
    }

    // ----- present thread ----------------------------------------------------------------------

    /// Claim the newest READY region with a generation above `newer_than`.
    /// Returns `(region, gen, layout_bits)`; the region stays INFLIGHT until [`Self::release`].
    pub fn take_latest(&self, newer_than: u64) -> Option<(usize, u64, u64)> {
        let mut best: Option<(usize, u64)> = None;
        for r in 0..REGIONS {
            if self.state[r].load(Ordering::Acquire) == READY {
                let g = self.gen[r].load(Ordering::Relaxed);
                if g > newer_than && best.is_none_or(|(_, bg)| g > bg) {
                    best = Some((r, g));
                }
            }
        }
        let (r, _) = best?;
        self.state[r]
            .compare_exchange(READY, INFLIGHT, Ordering::AcqRel, Ordering::Relaxed)
            .ok()?;
        Some((r, self.gen[r].load(Ordering::Relaxed), self.layout[r].load(Ordering::Relaxed)))
    }

    /// The GPU copy from `r` has completed.
    pub fn release(&self, r: usize) {
        let next = if self.is_retired() { DEAD } else { FREE };
        let _ = self.state[r].compare_exchange(INFLIGHT, next, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// No more writes will start. Regions in flight on the GPU must still be [`Self::release`]d.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        for s in &self.state {
            let _ = s.compare_exchange(FREE, DEAD, Ordering::AcqRel, Ordering::Relaxed);
            let _ = s.compare_exchange(READY, DEAD, Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    /// The bg thread is copying into some region right now (a finite memcpy).
    pub fn writing(&self) -> bool {
        self.state.iter().any(|s| s.load(Ordering::Acquire) == WRITING)
    }

    /// After [`Self::retire`]: `true` once no region is being written or read, i.e. the staging
    /// memory may be unmapped and freed. Never blocks.
    pub fn reapable(&self) -> bool {
        if !self.is_retired() {
            return false;
        }
        self.state.iter().all(|s| {
            let _ = s.compare_exchange(READY, DEAD, Ordering::AcqRel, Ordering::Relaxed);
            let _ = s.compare_exchange(FREE, DEAD, Ordering::AcqRel, Ordering::Relaxed);
            s.load(Ordering::Acquire) == DEAD
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Registry (bg thread side)
// ---------------------------------------------------------------------------------------------

fn registry() -> &'static Mutex<Vec<Arc<UploadRing>>> {
    static R: Mutex<Vec<Arc<UploadRing>>> = Mutex::new(Vec::new());
    &R
}

/// Present thread: make a new ring visible to the bg thread. Never blocks: `false` means the
/// registry was busy this instant and the caller retries on its next frame.
pub fn try_register(ring: &Arc<UploadRing>) -> bool {
    match registry().try_lock() {
        Ok(mut v) => {
            v.push(ring.clone());
            true
        }
        Err(_) => false,
    }
}

/// What a publish pass found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishReport {
    pub rings: usize,
    pub written: usize,
    /// Some ring was busy (retry soon).
    pub busy: bool,
}

/// bg thread: write `gen` into every live ring that does not have it yet; drop retired rings.
pub fn publish(rgba: &[u8], w: u32, h: u32, layout_bits: u64, gen: u64) -> PublishReport {
    let rings: Vec<Arc<UploadRing>> = {
        let Ok(mut v) = registry().lock() else {
            return PublishReport::default();
        };
        v.retain(|r| !r.is_retired());
        v.clone()
    };
    let mut rep = PublishReport {
        rings: rings.len(),
        ..PublishReport::default()
    };
    for r in rings {
        if r.has_gen() >= gen {
            continue;
        }
        match r.write_frame(rgba, w, h, layout_bits, gen) {
            WriteResult::Written => rep.written += 1,
            WriteResult::NoFreeRegion => rep.busy = true,
            WriteResult::TooSmall | WriteResult::Retired => {}
        }
    }
    rep
}

/// Live rings that are still missing generation `gen` (bg retries them).
pub fn lagging(gen: u64) -> bool {
    registry()
        .lock()
        .map(|v| v.iter().any(|r| !r.is_retired() && r.has_gen() < gen))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(bytes: usize) -> (Vec<u8>, Arc<UploadRing>) {
        let mut mem = vec![0u8; bytes * REGIONS];
        let r = unsafe { UploadRing::new(mem.as_mut_ptr(), bytes) };
        (mem, r)
    }

    #[test]
    fn layout_pack_roundtrip() {
        for pos in HudPosition::ALL {
            let l = HudLayoutInfo { w: 4095, h: 1234, rep: 3, position: pos, off_x_px: 2400, off_y_px: 7 };
            assert_eq!(unpack_layout(pack_layout(l)), Some(l));
        }
        assert_eq!(unpack_layout(0), None);
    }

    #[test]
    fn state_machine_never_blocks_and_keeps_latest() {
        let (_mem, r) = ring(16);
        let px = [7u8; 16];
        assert_eq!(r.write_frame(&px, 2, 2, 1, 1), WriteResult::Written);
        assert_eq!(r.write_frame(&px, 2, 2, 1, 2), WriteResult::Written);
        // gen 1 superseded -> FREE again, gen 2 READY.
        let (reg, gen, _) = r.take_latest(0).unwrap();
        assert_eq!(gen, 2);
        assert!(r.take_latest(2).is_none(), "nothing newer");
        // While gen 2 is in flight the bg can still publish twice more.
        assert_eq!(r.write_frame(&px, 2, 2, 1, 3), WriteResult::Written);
        assert_eq!(r.write_frame(&px, 2, 2, 1, 4), WriteResult::Written);
        let (reg2, gen2, _) = r.take_latest(2).unwrap();
        assert_eq!(gen2, 4);
        // Two regions in flight: the third keeps taking the newest frame (stale READY reused).
        assert_eq!(r.write_frame(&px, 2, 2, 1, 5), WriteResult::Written);
        assert_eq!(r.write_frame(&px, 2, 2, 1, 6), WriteResult::Written, "superseded READY is reused");
        // All three busy (two in flight + one being written elsewhere): told to retry, never blocks.
        let third = (0..REGIONS).find(|&i| r.state[i].load(Ordering::Relaxed) == READY).unwrap();
        r.state[third].store(WRITING, Ordering::Relaxed);
        assert_eq!(r.write_frame(&px, 2, 2, 1, 7), WriteResult::NoFreeRegion);
        r.state[third].store(READY, Ordering::Release);
        r.release(reg);
        r.release(reg2);
        assert_eq!(r.take_latest(4).map(|t| t.1), Some(6));
        assert_eq!(r.write_frame(&[0; 64], 4, 4, 1, 8), WriteResult::TooSmall);
        assert_eq!(r.needed(), Some((4, 4)));
    }

    #[test]
    fn retire_waits_for_inflight_and_writing_without_blocking() {
        let (_mem, r) = ring(16);
        let px = [1u8; 16];
        r.write_frame(&px, 2, 2, 1, 1);
        let (reg, _, _) = r.take_latest(0).unwrap();
        // Simulate a bg write in progress on another region.
        let w = (0..REGIONS).find(|&i| r.state[i].load(Ordering::Relaxed) == FREE).unwrap();
        r.state[w].store(WRITING, Ordering::Relaxed);
        r.retire();
        assert!(!r.reapable(), "in flight + writing");
        assert_eq!(r.write_frame(&px, 2, 2, 1, 2), WriteResult::Retired);
        r.release(reg);
        assert!(!r.reapable(), "still writing");
        assert!(r.writing());
        r.state[w].store(READY, Ordering::Release); // bg finished its copy
        assert!(!r.writing());
        assert!(r.reapable());
    }

    #[test]
    fn publish_skips_rings_that_have_the_generation() {
        let (_m1, a) = ring(64);
        let (_m2, b) = ring(4);
        assert!(try_register(&a) && try_register(&b));
        let px = [9u8; 64];
        let rep = publish(&px, 4, 4, 1, 1);
        assert_eq!((rep.written, rep.busy), (1, false), "b is too small");
        assert_eq!(b.needed(), Some((4, 4)));
        assert!(lagging(1));
        assert_eq!(publish(&px, 4, 4, 1, 1).written, 0, "a already has gen 1");
        a.retire();
        b.retire();
        assert!(!lagging(1));
        assert_eq!(publish(&px, 4, 4, 1, 2).rings, 0, "retired rings are dropped");
    }
}
