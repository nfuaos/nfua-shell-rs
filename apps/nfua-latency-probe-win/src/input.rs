//! What the Raw Input thread measures, platform-neutral so it is tested on any host.
//!
//! The input thread owns the writes: every wakeup's packets go through [`InputState::on_wakeup`]
//! under one receipt stamp. The window only sends commands (`Reset`, a pointer, the benchmark
//! buttons and keys) and copies the state for painting.

use nfua_probe_core::bench::{BenchCmd, Benchmark, Effect};
use nfua_probe_core::keyboard::{KeyClass, KeyEvent, KeyStats};
use nfua_probe_core::stats::ProbeStats;

use crate::raw::Packet;

#[derive(Debug, Clone, Default)]
pub struct InputState {
    pub stats: ProbeStats,
    /// Live / 3 · 2 · 1 / 20 s recording / locked.
    pub bench: Benchmark,
    /// A mouse the user picked, else the first one that moved (`locked`).
    pub choose: Option<usize>,
    pub locked: Option<usize>,
    /// Receipt stamp of the last measured wakeup (ns).
    pub last_packet: u64,
    /// Raw input could not be registered or read.
    pub error: Option<String>,
    /// Reads that failed: each one is a hole in the stream.
    pub read_errors: u64,
}

impl InputState {
    pub fn new() -> Self {
        Self::default()
    }

    /// One wakeup at `t_ns` (its receipt stamp on QPC) that read `packets`; returns whether a
    /// report was measured.
    ///
    /// The packets of the followed mouse are admitted one by one (nothing during 3 · 2 · 1, and a
    /// run that ends inside the batch keeps only the reports in front of its end), then measured
    /// together as one batch: one interval, `k` slots.
    pub fn on_wakeup(&mut self, t_ns: u64, packets: &[Packet]) -> bool {
        let mut moves: Vec<(i32, i32)> = Vec::with_capacity(packets.len());
        for pk in packets {
            let take = match (self.choose, self.locked) {
                (Some(h), _) | (None, Some(h)) => pk.device == h,
                (None, None) if pk.dx != 0 || pk.dy != 0 => {
                    self.locked = Some(pk.device);
                    true
                }
                _ => false,
            };
            if take {
                moves.push((pk.dx, pk.dy));
            }
        }
        let (mut start, mut n) = (0usize, 0usize);
        while start + n < moves.len() {
            let a = self.bench.admit(t_ns, self.stats.packets + n as u64);
            if a.reset {
                // The countdown just ended: the run starts with this report.
                self.stats.reset();
                start += n;
                n = 0;
            }
            if !a.record {
                break;
            }
            n += 1;
        }
        if n == 0 {
            return false;
        }
        self.stats.on_wakeup_batch(t_ns, &moves[start..start + n]);
        self.last_packet = t_ns;
        true
    }

    /// A read failed: the reports in it are lost to the probe, never to the mouse.
    pub fn read_error(&mut self) {
        self.read_errors += 1;
        self.stats.discontinuity(0);
    }

    /// `Reset`: new numbers, back to live, any run cancelled.
    pub fn restart(&mut self) {
        self.stats.reset();
        self.locked = None;
        self.bench.restart();
    }

    /// Follow another mouse (`None` = the first that moves): a run of the old one means nothing.
    pub fn choose(&mut self, h: Option<usize>) {
        self.choose = h;
        self.restart();
    }

    /// The mouse `h` was unplugged (`GIDC_REMOVAL`). A pick of it falls back to Auto and the
    /// Auto lock is released, so the next mouse that moves is followed. Live numbers of it start
    /// over; a locked run (the completed proof) keeps its snapshot until the user leaves it.
    /// Returns whether the measured mouse was the one removed.
    pub fn device_removed(&mut self, h: usize) -> bool {
        let measured = self.choose.or(self.locked) == Some(h);
        if self.choose == Some(h) {
            self.choose = None;
        }
        if self.locked == Some(h) {
            self.locked = None;
        }
        if measured && !self.bench.frozen() {
            self.stats.reset();
            self.bench.restart();
        }
        measured
    }

    /// A benchmark command at `now_ns`.
    pub fn command(&mut self, cmd: BenchCmd, now_ns: u64) -> Effect {
        let e = self.bench.command(cmd, now_ns);
        if e == Effect::Reset {
            self.stats.reset();
        }
        e
    }

    /// The benchmark's clock (countdown end, 20 s and 30 s) at `now_ns`.
    pub fn tick(&mut self, now_ns: u64) -> Effect {
        let e = self.bench.tick(now_ns, self.stats.packets);
        if e == Effect::Reset {
            self.stats.reset();
        }
        e
    }
}

/// The keyboard the Keyboard tab measures: the first one that types, until it is unplugged or
/// the numbers are reset. Keys of any other keyboard are never measured, so one keyboard can
/// never close another one's tap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeySource {
    pub device: Option<usize>,
}

impl KeySource {
    /// One key of `device` at `t_ns`; returns whether it was measured.
    pub fn on_key(&mut self, keys: &mut KeyStats, device: usize, t_ns: u64, code: u16, class: KeyClass, down: bool) -> bool {
        match self.device {
            Some(d) if d != device => return false,
            Some(_) => {}
            // A release alone does not pick a keyboard: it ends a press nobody measured.
            None if !down => return false,
            None => self.device = Some(device),
        }
        keys.on_key(KeyEvent { t_ns, code, class, down, recv_ns: None });
        true
    }

    /// `device` was unplugged: when it was the measured one, the numbers start over and the next
    /// keyboard that types becomes the source.
    pub fn removed(&mut self, keys: &mut KeyStats, device: usize) -> bool {
        if self.device != Some(device) {
            return false;
        }
        self.reset(keys);
        true
    }

    /// New numbers, no source.
    pub fn reset(&mut self, keys: &mut KeyStats) {
        self.device = None;
        keys.reset(keys.clock);
    }
}

/// A validation started on run generation `started` belongs to the numbers of `bench` only while
/// nothing changed them since (no Reset, Live, new run or other mouse).
pub fn answer_belongs(started: u64, bench: &Benchmark) -> bool {
    started == bench.run_gen()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_probe_core::bench::{BenchState, COUNTDOWN_NS, TARGET_NS};
    use nfua_probe_core::keyboard::KeyClock;

    #[test]
    fn one_keyboard_never_closes_another_ones_tap() {
        let mut keys = KeyStats::new(KeyClock::RawInputQpc);
        let mut src = KeySource::default();
        let a = KeyClass::Key;
        // A release first picks nothing.
        assert!(!src.on_key(&mut keys, 2, T0, 0x1e, a, false));
        assert!(src.on_key(&mut keys, 1, T0, 0x1e, a, true));
        // The same scan code released on keyboard 2 is not keyboard 1's tap.
        assert!(!src.on_key(&mut keys, 2, T0 + 1_000_000, 0x1e, a, false));
        assert_eq!(keys.taps, 0);
        assert!(src.on_key(&mut keys, 1, T0 + 30_000_000, 0x1e, a, false));
        assert_eq!(keys.taps, 1);
        // Keyboard 2 unplugged: nothing changes. Keyboard 1 unplugged: new numbers, next source.
        assert!(!src.removed(&mut keys, 2));
        assert_eq!(keys.taps, 1);
        assert!(src.removed(&mut keys, 1));
        assert_eq!((keys.taps, keys.events, src.device), (0, 0, None));
        assert_eq!(keys.clock, KeyClock::RawInputQpc);
        assert!(src.on_key(&mut keys, 2, T0 + 90_000_000, 0x1e, a, true));
        assert_eq!(src.device, Some(2));
    }

    #[test]
    fn an_unplugged_mouse_releases_auto_and_a_pick_but_keeps_a_locked_run() {
        // Auto locked on mouse 7, live: unplugging it starts over and the next mouse attaches.
        let mut s = InputState::new();
        s.on_wakeup(T0, &batch(7, 2));
        assert_eq!(s.locked, Some(7));
        assert!(!s.device_removed(9), "another mouse leaving changes nothing");
        assert_eq!(s.locked, Some(7));
        assert!(s.device_removed(7));
        assert_eq!((s.locked, s.stats.packets), (None, 0));
        assert!(s.on_wakeup(T0 + 1_000_000, &batch(8, 2)));
        assert_eq!(s.locked, Some(8));
        // A picked mouse that vanishes falls back to Auto.
        s.choose(Some(8));
        s.on_wakeup(T0 + 2_000_000, &batch(8, 2));
        assert!(s.device_removed(8));
        assert_eq!((s.choose, s.locked), (None, None));
        assert!(s.on_wakeup(T0 + 3_000_000, &batch(9, 1)), "the next mouse that moves is followed");
        // A completed run keeps its snapshot when its mouse is unplugged.
        let mut r = InputState::new();
        r.command(BenchCmd::Start, T0);
        let start = T0 + COUNTDOWN_NS;
        r.tick(start);
        let mut t = start;
        while !r.bench.frozen() {
            r.on_wakeup(t, &batch(3, 4));
            t += 4_000_000;
        }
        let snap = r.stats.numbers(t);
        let gen = r.bench.run_gen();
        assert!(r.device_removed(3));
        assert_eq!(r.locked, None);
        assert!(r.bench.complete() && r.bench.frozen());
        assert_eq!(r.stats.numbers(t), snap);
        assert_eq!(r.bench.run_gen(), gen, "the proof's validation still belongs to it");
        // The replacement mouse is picked up but nothing enters the locked run.
        assert!(!r.on_wakeup(t + 1_000_000, &batch(4, 4)));
        assert_eq!(r.locked, Some(4));
        assert_eq!(r.stats.numbers(t), snap);
    }

    const T0: u64 = 10_000_000_000;

    fn batch(device: usize, k: usize) -> Vec<Packet> {
        vec![Packet { device, dx: 4, dy: -3 }; k]
    }

    #[test]
    fn the_first_mouse_that_moves_is_followed_and_batches_are_measured_once() {
        let mut s = InputState::new();
        assert!(!s.on_wakeup(T0, &[Packet { device: 5, dx: 0, dy: 0 }]), "a still mouse is not chosen");
        assert_eq!(s.locked, None);
        let mut t = T0;
        for _ in 0..2_000 {
            t += 4_000_000;
            let mut pk = batch(7, 4);
            pk.push(Packet { device: 8, dx: 9, dy: 9 });
            s.on_wakeup(t, &pk);
        }
        assert_eq!(s.locked, Some(7));
        let n = s.stats.numbers(t);
        assert_eq!(n.packets, 8_000);
        assert_eq!(n.missing, 0, "four reports every 4 ms is a complete 1 kHz stream");
        assert_eq!(n.events_per_wakeup, Some(4.0));
        assert_eq!(s.stats.intervals.count(), 1_999, "one interval per wakeup, never 0 µs");
        assert_eq!(s.last_packet, t);
    }

    #[test]
    fn a_benchmark_ends_inside_a_batch_and_never_measures_the_tail() {
        let mut s = InputState::new();
        s.on_wakeup(T0 - 1_000_000, &batch(1, 4));
        assert_eq!(s.command(BenchCmd::Start, T0), Effect::Reset);
        assert_eq!(s.stats.packets, 0);
        // Countdown: nothing.
        assert!(!s.on_wakeup(T0 + 1_000_000_000, &batch(1, 4)));
        // 1 kHz in batches of 4 every 4 ms with an empty 4 ms every 80 ms: 19 000 in 20 s.
        let start = T0 + COUNTDOWN_NS;
        let mut t = start;
        while t < start + TARGET_NS {
            if !(t - start).is_multiple_of(80_000_000) {
                s.on_wakeup(t, &batch(1, 4));
            }
            t += 4_000_000;
        }
        assert_eq!(s.stats.packets, 19_000);
        while !s.bench.frozen() {
            s.on_wakeup(t, &batch(1, 3));
            t += 3_000_000;
        }
        assert_eq!(s.stats.packets, 20_000, "the run locks at its 20 000th report, inside a batch");
        assert!(s.bench.complete());
        assert!(matches!(s.bench.state(t), BenchState::Locked { run: true, .. }));
        let locked = s.stats.numbers(t);
        assert!(!s.on_wakeup(t + 1_000_000, &batch(1, 4)), "nothing after the lock");
        assert_eq!(s.stats.numbers(t), locked);
        // `Live` after the run: fresh numbers, not the run plus the hand afterwards.
        let gen = s.bench.run_gen();
        assert_eq!(s.command(BenchCmd::Live, t + 2_000_000), Effect::Reset);
        assert_eq!(s.stats.packets, 0);
        assert!(s.bench.run_gen() > gen);
    }

    #[test]
    fn a_validation_answer_only_attaches_to_the_numbers_it_was_sent_for() {
        let mut s = InputState::new();
        let mut t = T0;
        for _ in 0..100 {
            t += 1_000_000;
            s.on_wakeup(t, &batch(1, 1));
        }
        // `Validate online` in live mode: freeze, remember the generation, send.
        s.command(BenchCmd::Freeze, t);
        let sent = s.bench.run_gen();
        assert!(answer_belongs(sent, &s.bench), "nothing changed: the id is attached");
        // Live (or Space) before the answer came: the answer is about numbers no longer shown.
        let mut live = s.clone();
        live.command(BenchCmd::Live, t + 1);
        assert!(!answer_belongs(sent, &live.bench));
        let mut reset = s.clone();
        reset.restart();
        assert!(!answer_belongs(sent, &reset.bench));
        let mut other = s.clone();
        other.choose(Some(2));
        assert!(!answer_belongs(sent, &other.bench));
        let mut rerun = s.clone();
        rerun.command(BenchCmd::Start, t + 1);
        assert!(!answer_belongs(sent, &rerun.bench));
        // Packets after the freeze change nothing.
        s.on_wakeup(t + 5_000_000, &batch(1, 3));
        assert!(answer_belongs(sent, &s.bench));
    }

    #[test]
    fn reset_and_another_pointer_cancel_a_run_and_bump_the_generation() {
        let mut s = InputState::new();
        s.command(BenchCmd::Start, T0);
        s.tick(T0 + COUNTDOWN_NS);
        s.on_wakeup(T0 + COUNTDOWN_NS + 1_000_000, &batch(3, 2));
        assert!(s.bench.running());
        let g = s.bench.run_gen();
        s.choose(Some(4));
        assert!(s.bench.live() && s.bench.run_gen() > g, "a pointer change cancels the run");
        assert_eq!((s.stats.packets, s.locked, s.choose), (0, None, Some(4)));
        assert!(!s.on_wakeup(T0 + 5_000_000_000, &batch(3, 2)), "only the chosen mouse counts");
        assert!(s.on_wakeup(T0 + 5_001_000_000, &batch(4, 2)));
        let g = s.bench.run_gen();
        s.restart();
        assert!(s.bench.run_gen() > g);
        assert_eq!(s.stats.packets, 0);
        // A failed read breaks the stream: nothing is measured across it.
        s.on_wakeup(T0 + 6_000_000_000, &batch(4, 1));
        s.read_error();
        s.on_wakeup(T0 + 6_050_000_000, &batch(4, 1));
        assert_eq!(s.stats.intervals.count(), 0);
        assert_eq!(s.read_errors, 1);
    }
}
