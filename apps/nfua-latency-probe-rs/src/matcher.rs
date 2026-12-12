//! Pairs kernel evdev packets with the XI2 raw events Xorg delivers for them.
//!
//! The raw valuators of an XI2 `RawMotion` are the evdev `REL_X` / `REL_Y` values of one frame,
//! so each X event pops the oldest kernel packet with exactly the same `(dx, dy)`. The difference
//! `t_recv − t_kernel` is the whole cost of Xorg's `InputThread`, its main loop and the socket.
//! Packets older than 64 ms without a partner are dropped and counted (`resync`).
//!
//! After the kernel buffer overflowed (`SYN_DROPPED`) the two streams no longer line up: X still
//! delivers the motions the probe never read. [`Matcher::discontinuity`] drops every waiting
//! packet and keeps the next 64 ms of kernel packets out of the queue, so those X events find no
//! partner instead of a wrong one with the same delta.

use std::collections::VecDeque;

use crate::hist::FixedHist;

/// How long a kernel packet waits for its X event.
pub const WINDOW_NS: u64 = 64_000_000;

#[derive(Debug, Clone, Default)]
pub struct Matcher {
    fifo: VecDeque<(u64, i32, i32)>,
    /// X events paired with a kernel packet.
    pub matched: u64,
    /// X events without a kernel packet (resync).
    pub unmatched: u64,
    /// Kernel packets that aged out or were passed over.
    pub orphaned: u64,
    /// Kernel → app latency in µs.
    pub latency: FixedHist,
    /// A discontinuity happened; the next kernel packet starts the quarantine.
    quarantine_armed: bool,
    /// Kernel packets before this time are not paired (after a discontinuity).
    quarantine_until: u64,
}

impl Matcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.fifo.clear();
        self.matched = 0;
        self.unmatched = 0;
        self.orphaned = 0;
        self.latency.reset();
        self.quarantine_armed = false;
        self.quarantine_until = 0;
    }

    /// The kernel stream has a hole (reader overflow): forget every waiting packet and do not
    /// pair the packets of the next [`WINDOW_NS`], while X catches up on the lost motions.
    pub fn discontinuity(&mut self) {
        self.orphaned += self.fifo.len() as u64;
        self.fifo.clear();
        self.quarantine_armed = true;
    }

    fn expire(&mut self, now_ns: u64) {
        let cutoff = now_ns.saturating_sub(WINDOW_NS);
        while self.fifo.front().is_some_and(|&(t, _, _)| t < cutoff) {
            self.fifo.pop_front();
            self.orphaned += 1;
        }
    }

    /// A kernel packet that moved.
    pub fn on_kernel(&mut self, t_ns: u64, dx: i32, dy: i32) {
        if std::mem::take(&mut self.quarantine_armed) {
            self.quarantine_until = t_ns.saturating_add(WINDOW_NS);
        }
        if t_ns < self.quarantine_until {
            self.orphaned += 1;
            return;
        }
        self.expire(t_ns);
        if self.fifo.len() >= 4096 {
            self.fifo.pop_front();
            self.orphaned += 1;
        }
        self.fifo.push_back((t_ns, dx, dy));
    }

    /// An XI2 raw motion received at `t_recv_ns` (same clock). Returns the latency in ns.
    pub fn on_x(&mut self, t_recv_ns: u64, dx: f64, dy: f64) -> Option<u64> {
        self.expire(t_recv_ns);
        let (ix, iy) = (dx.round(), dy.round());
        if (dx - ix).abs() > 1e-6 || (dy - iy).abs() > 1e-6 {
            self.unmatched += 1;
            return None;
        }
        let (ix, iy) = (ix as i32, iy as i32);
        let Some(pos) = self.fifo.iter().position(|&(_, x, y)| x == ix && y == iy) else {
            self.unmatched += 1;
            return None;
        };
        self.orphaned += pos as u64;
        let (t_k, _, _) = self.fifo.drain(..=pos).next_back()?;
        let lat = t_recv_ns.saturating_sub(t_k);
        self.matched += 1;
        self.latency.record(lat / 1000);
        Some(lat)
    }

    /// Kernel packets still waiting.
    pub fn pending(&self) -> usize {
        self.fifo.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: u64 = 1000;

    #[test]
    fn bursts_pair_in_order() {
        let mut m = Matcher::new();
        // 8 kHz: four packets, delivered by X in one burst 900 µs after the first.
        for i in 0..4u64 {
            m.on_kernel(i * 125 * US, 1 + i as i32, -1);
        }
        let t = 900 * US;
        let lats: Vec<u64> = (0..4).map(|i| m.on_x(t, f64::from(1 + i), -1.0).unwrap()).collect();
        assert_eq!(lats, vec![900 * US, 775 * US, 650 * US, 525 * US]);
        assert_eq!(m.matched, 4);
        assert_eq!(m.pending(), 0);
        assert_eq!(m.latency.percentile(0.5), Some(650));
    }

    #[test]
    fn equal_deltas_pop_the_oldest() {
        let mut m = Matcher::new();
        m.on_kernel(0, 2, 2);
        m.on_kernel(125 * US, 2, 2);
        assert_eq!(m.on_x(1000 * US, 2.0, 2.0), Some(1000 * US));
        assert_eq!(m.on_x(1000 * US, 2.0, 2.0), Some(875 * US));
        assert_eq!(m.on_x(1000 * US, 2.0, 2.0), None);
        assert_eq!(m.unmatched, 1);
    }

    #[test]
    fn missing_partners_resync() {
        let mut m = Matcher::new();
        m.on_kernel(0, 5, 0);
        m.on_kernel(100 * US, 6, 0);
        m.on_kernel(200 * US, 7, 0);
        // X skipped the first two (e.g. a probe restart): they are passed over.
        assert!(m.on_x(500 * US, 7.0, 0.0).is_some());
        assert_eq!(m.orphaned, 2);
        // Old packets age out after 64 ms.
        m.on_kernel(1_000 * US, 1, 1);
        assert_eq!(m.on_x(70_000 * US, 1.0, 1.0), None);
        assert_eq!(m.orphaned, 3);
        assert_eq!(m.unmatched, 1);
        // Fractional valuators (an accelerated or scaled driver) never pair.
        m.on_kernel(80_000 * US, 1, 1);
        assert_eq!(m.on_x(80_100 * US, 1.5, 1.0), None);
        m.reset();
        assert_eq!((m.matched, m.unmatched, m.orphaned, m.pending()), (0, 0, 0, 0));
    }

    #[test]
    fn a_discontinuity_never_pairs_across_the_hole() {
        let mut m = Matcher::new();
        m.on_kernel(0, 3, 0);
        m.on_kernel(125 * US, 4, 0);
        // The kernel buffer overflowed: X still delivers the lost motions (3, 0) and (4, 0).
        m.discontinuity();
        assert_eq!(m.pending(), 0);
        assert_eq!(m.orphaned, 2);
        // Packets after the hole with the same deltas must not pair with those stale X events.
        m.on_kernel(10_000 * US, 3, 0);
        m.on_kernel(10_125 * US, 4, 0);
        assert_eq!(m.on_x(10_200 * US, 3.0, 0.0), None);
        assert_eq!(m.on_x(10_200 * US, 4.0, 0.0), None);
        assert_eq!(m.matched, 0);
        // 64 ms after the first packet behind the hole, pairing resumes normally.
        m.on_kernel(75_000 * US, 5, 1);
        assert_eq!(m.on_x(75_400 * US, 5.0, 1.0), Some(400 * US));
        assert_eq!(m.matched, 1);
    }
}
