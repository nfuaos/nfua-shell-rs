//! Instant Replay packet ring.
//!
//! Holds the last `keep_ns` of encoded packets (video + audio tracks) in memory. Eviction is
//! GOP-granular: whole GOPs leave from the head, so the ring always starts on a video keyframe
//! and every saved clip is decodable. A save takes a snapshot (reference-counted packets, no
//! copy of the data), so encoding never pauses and the buffer is never lost.
//!
//! `max_bytes` is a hard ceiling. When whole GOPs are not enough (one endless GOP, or audio only
//! while the game is paused or no encoder runs) packets go from the head regardless. If that cuts
//! into a GOP, the rest of it goes too, new video deltas are refused until the next keyframe, and
//! an IDR is requested from the encoder (see [`PacketRing::take_idr_request`]).

use std::collections::VecDeque;

use crate::Packet;

pub struct PacketRing {
    packets: VecDeque<Packet>,
    bytes: usize,
    keep_ns: u64,
    max_bytes: usize,
    video_track: usize,
    newest: u64,
    /// Video packets in the ring (an audio-only ring is evicted by time).
    video: usize,
    /// Video deltas are refused until the next keyframe: at the start (audio may already be
    /// here), and after the cap had to cut into the only GOP.
    need_key: bool,
    /// The cap dropped video: the encoder should send an IDR soon.
    idr_request: bool,
}

/// A clip cut from the ring.
#[derive(Debug)]
pub struct Snapshot {
    pub packets: Vec<Packet>,
    /// Presentation start (the edit list trims everything before it).
    pub start_ns: u64,
    pub end_ns: u64,
}

impl PacketRing {
    pub fn new(keep_ns: u64, max_bytes: usize, video_track: usize) -> Self {
        Self {
            packets: VecDeque::new(),
            bytes: 0,
            keep_ns,
            max_bytes,
            video_track,
            newest: 0,
            video: 0,
            need_key: true,
            idr_request: false,
        }
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Change the length live (no restart, nothing lost beyond the new length).
    pub fn set_keep(&mut self, keep_ns: u64, max_bytes: usize) {
        self.keep_ns = keep_ns;
        self.max_bytes = max_bytes;
        self.evict();
    }

    /// True once after the byte cap had to drop video (the flag clears). The next encoded frame
    /// should then be an IDR, otherwise the ring holds no video until the next scheduled one.
    pub fn take_idr_request(&mut self) -> bool {
        std::mem::take(&mut self.idr_request)
    }

    fn newest_pts(&self) -> u64 {
        self.newest
    }

    fn is_key(&self, p: &Packet) -> bool {
        p.track == self.video_track && p.key
    }

    /// Index of the second video keyframe (the start of the second GOP).
    fn second_gop(&self) -> Option<usize> {
        self.packets.iter().enumerate().filter(|(_, p)| self.is_key(p)).nth(1).map(|(i, _)| i)
    }

    pub fn push(&mut self, p: Packet) {
        let video = p.track == self.video_track;
        // Without the keyframe before them video deltas are not decodable: not kept.
        if video && !p.key && self.need_key {
            return;
        }
        if video {
            self.need_key = false;
            self.video += 1;
        }
        self.bytes += p.data.len();
        self.newest = self.newest.max(p.pts_ns);
        self.packets.push_back(p);
        self.evict();
    }

    fn pop_head(&mut self) -> Option<Packet> {
        let p = self.packets.pop_front()?;
        self.bytes -= p.data.len();
        if p.track == self.video_track {
            self.video -= 1;
        }
        Some(p)
    }

    fn drop_head(&mut self, upto: usize) {
        for _ in 0..upto {
            self.pop_head();
        }
    }

    fn evict(&mut self) {
        let newest = self.newest_pts();
        while let Some(k2) = self.second_gop() {
            let gop2_pts = self.packets[k2].pts_ns;
            // Drop the first GOP only if the ring still covers `keep_ns` without it, or the
            // byte cap forces it.
            if newest.saturating_sub(gop2_pts) >= self.keep_ns || self.bytes > self.max_bytes {
                self.drop_head(k2);
            } else {
                break;
            }
        }
        // Audio only (no encoder, or waiting for a keyframe): there are no GOPs to go by, so the
        // window is plain time.
        if self.video == 0 {
            let floor = newest.saturating_sub(self.keep_ns);
            while self.packets.front().is_some_and(|p| p.pts_ns < floor) {
                self.pop_head();
            }
        }
        // Hard ceiling: whatever whole GOPs could not free goes from the head.
        let mut lost_video = false;
        while self.bytes > self.max_bytes {
            match self.pop_head() {
                Some(p) => lost_video |= p.track == self.video_track,
                None => break,
            }
        }
        if lost_video {
            self.cut_broken_gop();
        }
        // Audio that is older than the first kept video packet is useless.
        let first_video =
            if self.video > 0 { self.packets.iter().find(|p| p.track == self.video_track).map(|p| p.pts_ns) } else { None };
        while let Some(f) = self.packets.front() {
            match first_video {
                Some(v) if f.track != self.video_track && f.pts_ns < v => {
                    self.pop_head();
                }
                _ => break,
            }
        }
    }

    /// The cap dropped video from the head: every video packet up to the next keyframe refers to
    /// it and can no longer be decoded.
    fn cut_broken_gop(&mut self) {
        let vt = self.video_track;
        let mut cutting = true;
        let (mut freed, mut removed) = (0usize, 0usize);
        self.packets.retain(|p| {
            if p.track != vt || !cutting {
                return true;
            }
            if p.key {
                cutting = false;
                return true;
            }
            freed += p.data.len();
            removed += 1;
            false
        });
        self.bytes -= freed;
        self.video -= removed;
        if cutting {
            // No keyframe left: wait for the next one.
            self.need_key = true;
        }
        self.idr_request = true;
    }

    /// The last `secs_ns` (or everything when shorter): decoding starts at the keyframe at or
    /// before the requested start.
    pub fn snapshot(&self, secs_ns: u64) -> Option<Snapshot> {
        let end = self.newest_pts();
        let want = end.saturating_sub(secs_ns);
        let key_idx = self
            .packets
            .iter()
            .enumerate()
            .filter(|(_, p)| self.is_key(p) && p.pts_ns <= want)
            .map(|(i, _)| i)
            .next_back()
            .or_else(|| self.packets.iter().position(|p| self.is_key(p)))?;
        let key_pts = self.packets[key_idx].pts_ns;
        let packets: Vec<Packet> = self
            .packets
            .iter()
            .skip(key_idx)
            .chain(self.packets.iter().take(key_idx).filter(|p| p.track != self.video_track && p.pts_ns >= key_pts))
            .cloned()
            .collect();
        Some(Snapshot { packets, start_ns: want.max(key_pts), end_ns: end })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SEC: u64 = 1_000_000_000;

    fn v(t: u64, key: bool) -> Packet {
        Packet { track: 0, pts_ns: t, key, data: Arc::from(vec![0u8; 1000]) }
    }

    fn a(t: u64) -> Packet {
        Packet { track: 1, pts_ns: t, key: true, data: Arc::from(vec![0u8; 100]) }
    }

    /// 60 fps video with a keyframe every second, 50 Hz audio, for `secs` seconds.
    fn fill(r: &mut PacketRing, secs: u64) {
        fill_from(r, 0, secs);
    }

    fn fill_from(r: &mut PacketRing, from_sec: u64, secs: u64) {
        for f in from_sec * 60..(from_sec + secs) * 60 {
            let t = f * SEC / 60;
            r.push(v(t, f % 60 == 0));
            if f % 6 == 0 {
                for k in 0..5 {
                    r.push(a(t + k * SEC / 50));
                }
            }
        }
    }

    fn first_video(r: &PacketRing) -> Option<&Packet> {
        r.packets.iter().find(|p| p.track == 0)
    }

    #[test]
    fn keeps_the_window_and_always_starts_on_a_keyframe() {
        let mut r = PacketRing::new(30 * SEC, usize::MAX, 0);
        fill(&mut r, 100);
        let first_video = first_video(&r).unwrap();
        assert!(first_video.key, "head is a GOP start");
        let span = r.newest_pts() - first_video.pts_ns;
        assert!((30 * SEC..31 * SEC + SEC / 60 * 61).contains(&span), "30 s + at most one GOP: {span}");
        assert!(r.packets.front().unwrap().pts_ns >= first_video.pts_ns, "no stale audio before it");
    }

    #[test]
    fn byte_cap_evicts_whole_gops() {
        let mut r = PacketRing::new(300 * SEC, 200_000, 0);
        for s in 0..20 {
            fill_from(&mut r, s, 1);
            assert!(r.bytes() <= 200_000, "hard cap: {}", r.bytes());
        }
        assert!(first_video(&r).unwrap().key);
        assert!(!r.take_idr_request(), "whole GOPs were enough");
    }

    #[test]
    fn snapshot_trims_and_starts_at_the_previous_idr() {
        let mut r = PacketRing::new(60 * SEC, usize::MAX, 0);
        fill(&mut r, 40);
        let end = r.newest_pts();
        let s = r.snapshot(10 * SEC + SEC / 2).unwrap();
        let first = s.packets.iter().find(|p| p.track == 0).unwrap();
        assert!(first.key);
        assert_eq!(s.start_ns, end - 10 * SEC - SEC / 2, "presented from exactly 10.5 s back");
        assert!(first.pts_ns <= s.start_ns && s.start_ns - first.pts_ns < SEC, "decoding from the IDR before it");
        // Snapshot is a copy of references: pushing more does not change it.
        let n = s.packets.len();
        fill(&mut r, 2);
        assert_eq!(s.packets.len(), n);
        // Longer than the buffer: everything.
        let all = r.snapshot(1000 * SEC).unwrap();
        assert_eq!(all.start_ns, first_video(&r).unwrap().pts_ns);
    }

    #[test]
    fn deltas_before_the_first_keyframe_are_ignored_and_keep_changes_live() {
        let mut r = PacketRing::new(10 * SEC, usize::MAX, 0);
        r.push(v(0, false));
        assert!(r.is_empty());
        fill(&mut r, 30);
        let before = r.len();
        r.set_keep(5 * SEC, usize::MAX);
        assert!(r.len() < before);
        assert!(r.snapshot(5 * SEC).is_some());
    }

    #[test]
    fn audio_before_the_first_keyframe_does_not_open_the_door_to_deltas() {
        let mut r = PacketRing::new(10 * SEC, usize::MAX, 0);
        r.push(a(0));
        r.push(v(SEC / 60, false));
        assert_eq!(r.len(), 1, "the delta is refused although the ring is not empty");
        r.push(v(SEC / 30, true));
        r.push(v(SEC / 20, false));
        assert_eq!(r.packets.iter().filter(|p| p.track == 0).count(), 2);
    }

    #[test]
    fn audio_only_ring_stays_under_the_cap_and_the_window() {
        // 5000 B/s of audio and no video at all (no encoder, or the game is paused).
        let mut r = PacketRing::new(10 * SEC, 30_000, 0);
        for k in 0..100 * 50 {
            r.push(a(k * SEC / 50));
            assert!(r.bytes() <= 30_000, "hard cap: {}", r.bytes());
        }
        assert!(r.snapshot(SEC).is_none(), "nothing decodable to save");

        let mut r = PacketRing::new(10 * SEC, usize::MAX, 0);
        for k in 0..100 * 50 {
            r.push(a(k * SEC / 50));
            let span = r.newest_pts() - r.packets.front().unwrap().pts_ns;
            assert!(span <= 10 * SEC, "time window: {span}");
        }
        assert!(r.len() <= 10 * 50 + 1);
        // The window shrinks live too.
        r.set_keep(2 * SEC, usize::MAX);
        assert!(r.newest_pts() - r.packets.front().unwrap().pts_ns <= 2 * SEC);
    }

    #[test]
    fn an_endless_gop_is_capped_and_asks_for_an_idr() {
        let mut r = PacketRing::new(300 * SEC, 100_000, 0);
        r.push(v(0, true));
        let mut f = 1;
        let mut dropped_at = None;
        while f < 1000 {
            r.push(v(f * SEC / 60, false));
            r.push(a(f * SEC / 60));
            assert!(r.bytes() <= 100_000, "hard cap: {}", r.bytes());
            if r.take_idr_request() {
                dropped_at = Some(f);
                break;
            }
            f += 1;
        }
        let at = dropped_at.expect("the cap cut the only GOP");
        assert!(at < 120, "dropped near the cap: frame {at}");
        assert!(!r.take_idr_request(), "the request clears once taken");
        assert!(first_video(&r).is_none(), "the broken GOP is gone entirely");
        assert!(r.snapshot(10 * SEC).is_none());
        // Deltas are refused until the encoder sends a keyframe.
        for g in at + 1..at + 10 {
            r.push(v(g * SEC / 60, false));
        }
        assert!(first_video(&r).is_none(), "deltas after the drop are not kept");
        r.push(v((at + 10) * SEC / 60, true));
        r.push(v((at + 11) * SEC / 60, false));
        r.push(a((at + 11) * SEC / 60));
        let s = r.snapshot(10 * SEC).expect("decodable again");
        assert!(s.packets[0].key && s.packets[0].track == 0);
        assert_eq!(s.packets.iter().filter(|p| p.track == 0).count(), 2);
        assert!(!r.take_idr_request());
    }

    #[test]
    fn a_packet_larger_than_the_cap_does_not_wedge_the_ring() {
        let mut r = PacketRing::new(300 * SEC, 5_000, 0);
        r.push(Packet { track: 0, pts_ns: 0, key: true, data: Arc::from(vec![0u8; 20_000]) });
        assert_eq!(r.bytes(), 0);
        assert!(r.take_idr_request());
        r.push(v(SEC / 60, false));
        assert!(r.is_empty());
        r.push(Packet { track: 1, pts_ns: SEC / 60, key: true, data: Arc::from(vec![0u8; 9_000]) });
        assert!(r.is_empty(), "big audio packets go the same way");
        r.push(v(SEC / 30, true));
        r.push(v(SEC / 20, false));
        assert_eq!(r.len(), 2);
        assert!(r.snapshot(SEC).is_some());
    }

    #[test]
    fn lowering_the_cap_live_keeps_the_ring_decodable() {
        let mut r = PacketRing::new(300 * SEC, usize::MAX, 0);
        fill(&mut r, 10);
        r.set_keep(300 * SEC, 150_000);
        assert!(r.bytes() <= 150_000);
        assert!(first_video(&r).unwrap().key, "whole GOPs left, still decodable");
        assert!(!r.take_idr_request());
        // Below one GOP: the last GOP goes too, and the encoder is asked for an IDR.
        r.set_keep(300 * SEC, 30_000);
        assert!(r.bytes() <= 30_000);
        assert!(first_video(&r).is_none());
        assert!(r.take_idr_request());
    }
}
