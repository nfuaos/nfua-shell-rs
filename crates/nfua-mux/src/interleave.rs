//! Bounded interleaver: puts packets from several encoders (video, audio tracks) into one
//! non-decreasing PTS order for a streaming writer such as [`crate::mkv::MkvWriter`].
//!
//! Packets are held for `window_ns` so late tracks can slot in, but never more than
//! `max_bytes`: when timestamps stop advancing (a stalled clock, a paused source) the oldest
//! packets are released anyway, so memory stays bounded. Rules:
//!
//! - a packet is released once `pts + window_ns <= newest PTS seen`;
//! - held bytes never exceed `max_bytes` (oldest released first);
//! - output PTS never decreases: a packet older than the last released one is released at once,
//!   with its PTS raised to that value;
//! - packets with equal PTS keep their arrival order, and each track's packets keep their
//!   arrival order (a track whose own timestamps step back has them raised to its last one).

use std::collections::{BTreeMap, HashMap};

use crate::Packet;

pub struct Interleaver {
    window_ns: u64,
    max_bytes: usize,
    /// Keyed by `(pts, arrival)`: time order, arrival order among equal times.
    held: BTreeMap<(u64, u64), Packet>,
    bytes: usize,
    seq: u64,
    newest: u64,
    last_out: Option<u64>,
    /// Last PTS per track (after clamping), to keep each track in arrival order.
    track_last: HashMap<usize, u64>,
}

impl Interleaver {
    pub fn new(window_ns: u64, max_bytes: usize) -> Self {
        Self {
            window_ns,
            max_bytes,
            held: BTreeMap::new(),
            bytes: 0,
            seq: 0,
            newest: 0,
            last_out: None,
            track_last: HashMap::new(),
        }
    }

    /// Bytes currently held back.
    pub fn held_bytes(&self) -> usize {
        self.bytes
    }

    /// Packets currently held back.
    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Add one packet; returns the packets that are now safe to write, in order.
    pub fn push(&mut self, mut p: Packet) -> Vec<Packet> {
        let mut out = Vec::new();
        let last = self.track_last.entry(p.track).or_insert(0);
        p.pts_ns = p.pts_ns.max(*last);
        *last = p.pts_ns;
        match self.last_out {
            // Too late for its place: everything up to the last released PTS is written already.
            // Nothing of this track is held (held packets are never older than `last_out`), so
            // writing it now keeps the track's order.
            Some(lo) if p.pts_ns < lo => {
                p.pts_ns = lo;
                self.track_last.insert(p.track, lo);
                out.push(p);
            }
            _ => {
                self.newest = self.newest.max(p.pts_ns);
                self.bytes += p.data.len();
                self.held.insert((p.pts_ns, self.seq), p);
                self.seq += 1;
            }
        }
        while let Some(e) = self.held.first_entry() {
            let due = e.key().0.saturating_add(self.window_ns) <= self.newest;
            if !due && self.bytes <= self.max_bytes {
                break;
            }
            let p = e.remove();
            self.release(p, &mut out);
        }
        out
    }

    /// Everything still held, in order (end of the recording).
    pub fn finish(mut self) -> Vec<Packet> {
        let mut out = Vec::with_capacity(self.held.len());
        while let Some((_, p)) = self.held.pop_first() {
            self.release(p, &mut out);
        }
        out
    }

    fn release(&mut self, p: Packet, out: &mut Vec<Packet>) {
        self.bytes -= p.data.len();
        self.last_out = Some(p.pts_ns);
        out.push(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const MS: u64 = 1_000_000;

    fn pk(track: usize, ms: u64, len: usize, tag: u8) -> Packet {
        Packet { track, pts_ns: ms * MS, key: true, data: Arc::from(vec![tag; len]) }
    }

    fn tags(v: &[Packet]) -> Vec<u8> {
        v.iter().map(|p| p.data[0]).collect()
    }

    fn assert_non_decreasing(v: &[Packet]) {
        assert!(v.windows(2).all(|w| w[0].pts_ns <= w[1].pts_ns), "output PTS went backwards");
    }

    #[test]
    fn released_once_the_window_has_passed() {
        let mut il = Interleaver::new(300 * MS, usize::MAX);
        assert!(il.push(pk(0, 0, 10, 1)).is_empty());
        assert!(il.push(pk(1, 100, 10, 2)).is_empty());
        assert!(il.push(pk(0, 299, 10, 3)).is_empty(), "0 + 300 > 299");
        let out = il.push(pk(0, 300, 10, 4));
        assert_eq!(tags(&out), vec![1], "0 + 300 <= 300");
        let out = il.push(pk(1, 450, 10, 5));
        assert_eq!(tags(&out), vec![2]);
        let rest = il.finish();
        assert_eq!(tags(&rest), vec![3, 4, 5]);
    }

    #[test]
    fn interleaves_tracks_by_time() {
        let mut il = Interleaver::new(300 * MS, usize::MAX);
        let mut out = Vec::new();
        // Video every 16 ms, audio every 20 ms but delivered in 100 ms bursts.
        for k in 0..60u64 {
            out.extend(il.push(pk(0, k * 16, 1, 0)));
            if k % 6 == 5 {
                let t = k * 16;
                for a in 0..5 {
                    out.extend(il.push(pk(1, t.saturating_sub(100) + a * 20, 1, 1)));
                }
            }
        }
        out.extend(il.finish());
        assert_eq!(out.len(), 60 + 50);
        assert_non_decreasing(&out);
    }

    #[test]
    fn held_bytes_never_exceed_the_cap() {
        let mut il = Interleaver::new(10_000 * MS, 1000);
        let mut out = Vec::new();
        for k in 0..100u64 {
            out.extend(il.push(pk((k % 2) as usize, k, 300, k as u8)));
            assert!(il.held_bytes() <= 1000, "held {}", il.held_bytes());
        }
        out.extend(il.finish());
        assert_eq!(out.len(), 100);
        assert_eq!(tags(&out), (0..100).collect::<Vec<u8>>(), "oldest first");
        assert_non_decreasing(&out);
    }

    #[test]
    fn a_stalled_clock_stays_bounded() {
        // Timestamps stop advancing: the window never passes, the cap still holds.
        let mut il = Interleaver::new(300 * MS, 4000);
        let mut out = Vec::new();
        for k in 0..1000u32 {
            out.extend(il.push(pk((k % 3) as usize, 5000, 100, (k % 251) as u8)));
            assert!(il.held_bytes() <= 4000);
            assert!(il.len() <= 40);
        }
        assert!(out.len() >= 960);
        out.extend(il.finish());
        assert_eq!(out.len(), 1000);
        // Equal PTS: arrival order.
        assert_eq!(tags(&out), (0..1000u32).map(|k| (k % 251) as u8).collect::<Vec<_>>());
    }

    #[test]
    fn a_packet_larger_than_the_cap_passes_straight_through() {
        let mut il = Interleaver::new(300 * MS, 100);
        assert!(il.push(pk(0, 0, 50, 1)).is_empty());
        let out = il.push(pk(1, 10, 500, 2));
        assert_eq!(tags(&out), vec![1, 2]);
        assert_eq!(il.held_bytes(), 0);
    }

    #[test]
    fn late_packets_are_released_at_once_and_clamped() {
        let mut il = Interleaver::new(100 * MS, usize::MAX);
        il.push(pk(0, 0, 1, 1));
        il.push(pk(0, 50, 1, 2));
        let out = il.push(pk(0, 200, 1, 3));
        assert_eq!(tags(&out), vec![1, 2]);
        // Audio from 30 ms arrives after 50 ms went out: written now, stamped 50 ms.
        let out = il.push(pk(1, 30, 1, 4));
        assert_eq!(tags(&out), vec![4]);
        assert_eq!(out[0].pts_ns, 50 * MS);
        // Its track carries on from there in order (and 50 + 100 <= 200: due at once).
        let out = il.push(pk(1, 40, 1, 5));
        assert_eq!(tags(&out), vec![5]);
        assert_eq!(out[0].pts_ns, 50 * MS);
        assert_eq!(tags(&il.finish()), vec![3]);
    }

    #[test]
    fn output_never_goes_backwards() {
        let mut il = Interleaver::new(20 * MS, 500);
        let mut out = Vec::new();
        // Mixed jitter, late packets and cap pressure.
        let times = [100u64, 90, 130, 10, 140, 141, 60, 300, 299, 200, 310, 0, 320, 305];
        for (n, &t) in times.iter().enumerate() {
            out.extend(il.push(pk(n % 3, t, 120, n as u8)));
        }
        out.extend(il.finish());
        assert_eq!(out.len(), times.len());
        assert_non_decreasing(&out);
    }

    #[test]
    fn equal_timestamps_keep_arrival_order() {
        let mut il = Interleaver::new(100 * MS, usize::MAX);
        for (n, track) in [1usize, 0, 2, 0, 1].into_iter().enumerate() {
            il.push(pk(track, 40, 1, n as u8));
        }
        assert_eq!(tags(&il.finish()), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_track_never_changes_its_own_order() {
        let mut il = Interleaver::new(1000 * MS, usize::MAX);
        // Video steps back in time (a clock step): it must still come out in arrival order,
        // because that is its decode order.
        for (n, t) in [100u64, 116, 132, 110, 148].into_iter().enumerate() {
            il.push(pk(0, t, 1, n as u8));
        }
        il.push(pk(1, 120, 1, 9));
        let out = il.finish();
        let video: Vec<u8> = out.iter().filter(|p| p.track == 0).map(|p| p.data[0]).collect();
        assert_eq!(video, vec![0, 1, 2, 3, 4]);
        assert_non_decreasing(&out);
        assert_eq!(out.iter().find(|p| p.data[0] == 3).unwrap().pts_ns, 132 * MS, "raised to the track's last PTS");
    }
}
