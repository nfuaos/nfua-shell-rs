//! The standard benchmark of both probes: `3 · 2 · 1 → 20 s → locked`.
//!
//! * **Live** (on start): every report is measured, the numbers move with the hand.
//! * **Countdown** (3 s): nothing is recorded; the hand gets up to speed. At its end the numbers
//!   are cleared, so the run starts with the mouse already circling.
//! * **Recording**: at least 20 s *and* at least 20 000 reports. A 1 kHz mouse that reaches 20 s
//!   a few hundred reports short keeps recording until it has them; after 30 s it gives up
//!   (**Incomplete**). 4 kHz and 8 kHz mice get the same 20 s.
//! * **Locked**: the run is frozen the moment both targets are met. Every later report is
//!   ignored, so taking the hand off the mouse to press `Validate online` changes nothing.
//!
//! `Space` freezes / resumes the live view (and cancels a run), `Esc` cancels a run. `Live` after
//! a finished (or incomplete) run starts fresh numbers: nothing measured after a lock is ever
//! added to it.
//!
//! Every change of what the numbers mean (a run starts, `Live`, `Esc`, `Reset`, another pointer)
//! bumps the **run generation** ([`Benchmark::run_gen`]). A validation remembers the generation
//! it was started on and its answer is only attached while the generation is still the same.
//!
//! The machine is pure: the platform feeds it its own monotonic clock (ns) and the number of
//! reports measured so far, and asks [`Benchmark::admit`] before measuring each report.

use crate::card::fmt_count;
use crate::strings::is_uk;

/// The 3 · 2 · 1 before recording.
pub const COUNTDOWN_NS: u64 = 3_000_000_000;
/// The recording time every tier gets.
pub const TARGET_NS: u64 = 20_000_000_000;
/// Reports a run needs: the online validation floor.
pub const TARGET_PACKETS: u64 = crate::validate::MIN_PACKETS;
/// A run still short of [`TARGET_PACKETS`] after this long ends incomplete.
pub const CAP_NS: u64 = 30_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    Live,
    Countdown { start_ns: u64 },
    Recording { start_ns: u64 },
    /// `run`: the end of a benchmark (else a manual freeze of the live view).
    Locked { run: bool, elapsed_ns: u64 },
    Incomplete { packets: u64 },
}

/// What a window shows of the benchmark.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BenchState {
    Live,
    Countdown { remaining_s: f64 },
    Recording { elapsed_s: f64, target_s: f64, target_packets: u64 },
    /// `run`: a finished 20 s benchmark; else the live view frozen by hand.
    Locked { run: bool, elapsed_s: f64 },
    /// 30 s were not enough for 20 000 reports.
    Incomplete { packets: u64 },
}

/// What the platform must do before (not) measuring the next report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admit {
    /// Clear every number first (the countdown just ended).
    pub reset: bool,
    /// Measure the report.
    pub record: bool,
}

/// A command from a button or a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchCmd {
    /// `20s Benchmark` / `Run again`: a new countdown (clear the numbers).
    Start,
    /// `Esc`: a countdown or a recording back to live.
    Cancel,
    /// `Space`: freeze ↔ resume the live view; cancels a run.
    Toggle,
    /// Freeze the live view (`Validate online` in live mode).
    Freeze,
    /// `Live`: back to live from a lock.
    Live,
}

/// What a command means for the numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    None,
    /// Clear every number (a run starts).
    Reset,
    /// The numbers are frozen now: publish them.
    Locked,
}

/// The tone of the status strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchTone {
    Muted,
    /// Amber: the countdown.
    Countdown,
    /// Cyan: recording.
    Recording,
    /// Emerald: locked.
    Locked,
    /// Red: incomplete.
    Bad,
}

/// The status strip: a bold first line, a second line and the progress (0..1).
#[derive(Debug, Clone, PartialEq)]
pub struct BenchView {
    pub title: String,
    pub detail: String,
    pub tone: BenchTone,
    pub progress: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Benchmark {
    phase: Phase,
    /// Bumped whenever the numbers start meaning something else.
    gen: u64,
}

fn secs(ns: u64) -> f64 {
    ns as f64 / 1e9
}

impl Benchmark {
    pub fn new() -> Self {
        Self::default()
    }

    /// The state at `now_ns` (the countdown and the recording run on the clock).
    pub fn state(&self, now_ns: u64) -> BenchState {
        match self.phase {
            Phase::Live => BenchState::Live,
            Phase::Countdown { start_ns } => {
                BenchState::Countdown { remaining_s: secs(COUNTDOWN_NS.saturating_sub(now_ns.saturating_sub(start_ns))) }
            }
            Phase::Recording { start_ns } => BenchState::Recording {
                elapsed_s: secs(now_ns.saturating_sub(start_ns)),
                target_s: secs(TARGET_NS),
                target_packets: TARGET_PACKETS,
            },
            Phase::Locked { run, elapsed_ns } => BenchState::Locked { run, elapsed_s: secs(elapsed_ns) },
            Phase::Incomplete { packets } => BenchState::Incomplete { packets },
        }
    }

    /// A countdown or a recording runs.
    pub fn running(&self) -> bool {
        matches!(self.phase, Phase::Countdown { .. } | Phase::Recording { .. })
    }

    /// Reports are measured now (live or recording).
    pub fn records(&self) -> bool {
        matches!(self.phase, Phase::Live | Phase::Recording { .. })
    }

    /// Reports are ignored (locked or incomplete).
    pub fn frozen(&self) -> bool {
        matches!(self.phase, Phase::Locked { .. } | Phase::Incomplete { .. })
    }

    /// The live view (reports measured, no run).
    pub fn live(&self) -> bool {
        self.phase == Phase::Live
    }

    /// A finished 20 s run is locked.
    pub fn complete(&self) -> bool {
        matches!(self.phase, Phase::Locked { run: true, .. })
    }

    /// The run generation: a validation's answer belongs to the numbers only while it is the
    /// one the validation started on.
    pub fn run_gen(&self) -> u64 {
        self.gen
    }

    /// `Reset` or another pointer: back to live with new numbers (the platform clears them),
    /// cancelling any run.
    pub fn restart(&mut self) {
        self.phase = Phase::Live;
        self.gen += 1;
    }

    /// Elapsed seconds of a finished 20 s run (the submitted `duration_s`).
    pub fn run_elapsed_s(&self) -> Option<f64> {
        match self.phase {
            Phase::Locked { run: true, elapsed_ns } => Some(secs(elapsed_ns)),
            _ => None,
        }
    }

    /// Apply a command at `now_ns`.
    pub fn command(&mut self, cmd: BenchCmd, now_ns: u64) -> Effect {
        match cmd {
            BenchCmd::Start => {
                self.phase = Phase::Countdown { start_ns: now_ns };
                self.gen += 1;
                Effect::Reset
            }
            BenchCmd::Cancel => {
                if self.running() {
                    self.phase = Phase::Live;
                    self.gen += 1;
                }
                Effect::None
            }
            BenchCmd::Toggle => match self.phase {
                Phase::Live => self.command(BenchCmd::Freeze, now_ns),
                Phase::Countdown { .. } | Phase::Recording { .. } => self.command(BenchCmd::Cancel, now_ns),
                Phase::Locked { .. } | Phase::Incomplete { .. } => self.command(BenchCmd::Live, now_ns),
            },
            BenchCmd::Freeze => {
                if self.live() {
                    self.phase = Phase::Locked { run: false, elapsed_ns: 0 };
                    Effect::Locked
                } else {
                    Effect::None
                }
            }
            BenchCmd::Live => match self.phase {
                // A manual freeze resumes the same live view.
                Phase::Locked { run: false, .. } => {
                    self.phase = Phase::Live;
                    self.gen += 1;
                    Effect::None
                }
                // After a run: new numbers, never the run plus whatever the hand did since.
                Phase::Locked { run: true, .. } | Phase::Incomplete { .. } => {
                    self.phase = Phase::Live;
                    self.gen += 1;
                    Effect::Reset
                }
                _ => Effect::None,
            },
        }
    }

    /// Advance the clock to `now_ns` with `packets` measured so far; returns [`Effect::Reset`]
    /// when the countdown ended (clear the numbers) and [`Effect::Locked`] when the run ended.
    pub fn tick(&mut self, now_ns: u64, packets: u64) -> Effect {
        match self.phase {
            Phase::Countdown { start_ns } if now_ns.saturating_sub(start_ns) >= COUNTDOWN_NS => {
                // The run starts when the countdown ends, not at the first report after it.
                self.phase = Phase::Recording { start_ns: start_ns + COUNTDOWN_NS };
                self.gen += 1;
                // A late tick may already be past the end of the run.
                match self.tick(now_ns, 0) {
                    Effect::Locked => Effect::Locked,
                    _ => Effect::Reset,
                }
            }
            Phase::Recording { start_ns } => {
                let elapsed = now_ns.saturating_sub(start_ns);
                if elapsed >= TARGET_NS && packets >= TARGET_PACKETS {
                    self.phase = Phase::Locked { run: true, elapsed_ns: elapsed };
                    Effect::Locked
                } else if elapsed >= CAP_NS {
                    self.phase = Phase::Incomplete { packets };
                    Effect::Locked
                } else {
                    Effect::None
                }
            }
            _ => Effect::None,
        }
    }

    /// Ask before measuring a report stamped `t_ns` (`packets` measured so far).
    pub fn admit(&mut self, t_ns: u64, packets: u64) -> Admit {
        let reset = self.tick(t_ns, packets) == Effect::Reset;
        Admit { reset, record: self.records() }
    }

    /// When the clock alone changes the state next: the end of the countdown, of the 20 s, or the
    /// 30 s cap (`None` when nothing is running).
    pub fn next_deadline_ns(&self, now_ns: u64) -> Option<u64> {
        match self.phase {
            Phase::Countdown { start_ns } => Some(start_ns + COUNTDOWN_NS),
            Phase::Recording { start_ns } if now_ns < start_ns + TARGET_NS => Some(start_ns + TARGET_NS),
            Phase::Recording { start_ns } => Some(start_ns + CAP_NS),
            _ => None,
        }
    }

    /// The status strip at `now_ns` with `packets` measured, in `lang`.
    pub fn view(&self, now_ns: u64, packets: u64, lang: &str) -> BenchView {
        let uk = is_uk(lang);
        let counts = |have: u64| {
            let (have, need) = (fmt_count(have, lang), fmt_count(TARGET_PACKETS, lang));
            if uk {
                format!("{have} / {need} пак.")
            } else {
                format!("{have} / {need} pkts")
            }
        };
        match self.state(now_ns) {
            BenchState::Live => BenchView {
                title: (if uk { "Наживо" } else { "Live" }).into(),
                detail: (if uk { "Пробіл: пауза · Esc: скасувати тест" } else { "Space: freeze · Esc: cancel a run" }).into(),
                tone: BenchTone::Muted,
                progress: None,
            },
            BenchState::Countdown { remaining_s } => {
                let n = remaining_s.ceil().clamp(1.0, 3.0) as u32;
                BenchView {
                    title: if uk { format!("Старт через {n}… (рухайте мишею)") } else { format!("Starting in {n}… (move mouse now)") },
                    detail: (if uk { "Рухайте мишею рівними колами!" } else { "Keep moving mouse in steady circles!" }).into(),
                    tone: BenchTone::Countdown,
                    progress: Some(1.0 - remaining_s / secs(COUNTDOWN_NS)),
                }
            }
            BenchState::Recording { elapsed_s, target_s, target_packets } => {
                let left = (target_s - elapsed_s).max(0.0);
                let title = match (left > 0.0, uk) {
                    (true, true) => format!("Запис 20 с тесту · ще {} с", crate::strings::fmt_dec("uk", left, 1)),
                    (true, false) => format!("Recording 20s benchmark · {left:.1} s left"),
                    (false, true) => "Запис 20 с тесту · рухайте далі".to_string(),
                    (false, false) => "Recording 20s benchmark · keep moving".to_string(),
                };
                let progress = (elapsed_s / target_s).min(packets as f64 / target_packets as f64).clamp(0.0, 1.0);
                BenchView { title, detail: counts(packets), tone: BenchTone::Recording, progress: Some(progress) }
            }
            BenchState::Locked { run: true, .. } => BenchView {
                title: (if uk { "ЗАФІКСОВАНО · 20 с ТЕСТ ЗАВЕРШЕНО" } else { "LOCKED · 20s BENCHMARK COMPLETE" }).into(),
                detail: (if uk { "Можна підтвердити онлайн або зберегти картку" } else { "Ready to Validate online or Export proof card" }).into(),
                tone: BenchTone::Locked,
                progress: Some(1.0),
            },
            BenchState::Locked { run: false, .. } => BenchView {
                title: (if uk { "Зафіксовано вручну" } else { "Locked · manual freeze" }).into(),
                detail: (if uk { "Пробіл: знову наживо" } else { "Space: back to live" }).into(),
                tone: BenchTone::Locked,
                progress: None,
            },
            BenchState::Incomplete { packets } => BenchView {
                title: (if uk { "Рухайте мишею рівно —" } else { "Keep moving mouse steadily —" }).into(),
                detail: if uk { format!("є {}", counts(packets)) } else { format!("got {}", counts(packets)) },
                tone: BenchTone::Bad,
                progress: Some((packets as f64 / TARGET_PACKETS as f64).clamp(0.0, 1.0)),
            },
        }
    }

    /// The one-line message of an incomplete run, for a window's message bar.
    pub fn incomplete_message(packets: u64, lang: &str) -> String {
        let (have, need) = (fmt_count(packets, lang), fmt_count(TARGET_PACKETS, lang));
        if is_uk(lang) {
            format!("Рухайте мишею рівно — є {have} / {need} пакетів")
        } else {
            format!("Keep moving mouse steadily — got {have} / {need} packets")
        }
    }

    /// The label of the primary button: `20s Benchmark`, `Cancel` while a run is on, `Run again`
    /// after one.
    pub fn primary_label(&self, lang: &str) -> &'static str {
        let uk = is_uk(lang);
        match self.phase {
            Phase::Live | Phase::Locked { run: false, .. } => if uk { "20 с Тест" } else { "20s Benchmark" },
            Phase::Countdown { .. } | Phase::Recording { .. } => if uk { "Скасувати" } else { "Cancel" },
            Phase::Locked { run: true, .. } | Phase::Incomplete { .. } => if uk { "Ще раз" } else { "Run again" },
        }
    }

    /// The command of the primary button.
    pub fn primary_cmd(&self) -> BenchCmd {
        if self.running() {
            BenchCmd::Cancel
        } else {
            BenchCmd::Start
        }
    }

    /// The second button (`Live`), shown only while the numbers are frozen.
    pub fn live_label(&self, lang: &str) -> Option<&'static str> {
        self.frozen().then(|| if is_uk(lang) { "Наживо" } else { "Live" })
    }

    /// Why `Validate online` waits while a run is on.
    pub fn busy_message(lang: &str) -> &'static str {
        if is_uk(lang) {
            "Дочекайтеся кінця 20 с тесту (Esc — скасувати)"
        } else {
            "Wait for the 20s benchmark to finish (Esc cancels)"
        }
    }
}

/// Every button label and strip text of the benchmark in both languages, for layout fit tests.
pub fn fit_texts(lang: &str) -> Vec<(String, bool)> {
    let t0 = 1_000_000_000u64;
    let mut countdown = Benchmark::new();
    countdown.command(BenchCmd::Start, t0);
    let mut recording = countdown;
    recording.tick(t0 + COUNTDOWN_NS, 0);
    let mut locked = recording;
    locked.tick(t0 + COUNTDOWN_NS + TARGET_NS, 999_999);
    let mut incomplete = recording;
    incomplete.tick(t0 + COUNTDOWN_NS + CAP_NS, 19_999);
    let mut frozen = Benchmark::new();
    frozen.command(BenchCmd::Freeze, t0);
    let runs = [
        (Benchmark::new(), t0, 0),
        (countdown, t0, 0),
        (recording, t0 + COUNTDOWN_NS + 5_840_000_000, 199_999),
        (recording, t0 + COUNTDOWN_NS + 25_000_000_000, 19_750),
        (locked, t0, 999_999),
        (incomplete, t0, 19_999),
        (frozen, t0, 0),
    ];
    let mut out = Vec::new();
    for (b, now, packets) in runs {
        let v = b.view(now, packets, lang);
        out.push((v.title, true));
        out.push((v.detail, false));
    }
    out
}

/// Every button label of the benchmark in `lang`.
pub fn button_labels(lang: &str) -> [&'static str; 4] {
    let mut b = Benchmark::new();
    let start = b.primary_label(lang);
    b.command(BenchCmd::Start, 0);
    let cancel = b.primary_label(lang);
    b.tick(CAP_NS + COUNTDOWN_NS, 0);
    [start, cancel, b.primary_label(lang), b.live_label(lang).unwrap_or_default()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 5_000_000_000;

    /// Feed `hz` reports per second from `from` to `to` (ns) through `b`; returns
    /// `(recorded, ignored, resets)`.
    fn feed(b: &mut Benchmark, packets: &mut u64, from: u64, to: u64, hz: u64) -> (u64, u64, u64) {
        let step = 1_000_000_000 / hz;
        let (mut rec, mut ign, mut resets) = (0, 0, 0);
        let mut t = from;
        while t < to {
            let a = b.admit(t, *packets);
            if a.reset {
                *packets = 0;
                resets += 1;
            }
            if a.record {
                *packets += 1;
                rec += 1;
            } else {
                ign += 1;
            }
            t += step;
        }
        (rec, ign, resets)
    }

    #[test]
    fn countdown_records_nothing_then_clears_and_records_20_s() {
        let mut b = Benchmark::new();
        assert_eq!(b.state(T0), BenchState::Live);
        assert!(b.admit(T0, 0).record, "live measures from the start");
        assert_eq!(b.command(BenchCmd::Start, T0), Effect::Reset, "a run clears the live numbers");
        let mut packets = 0;
        assert_eq!(b.state(T0 + 500_000_000), BenchState::Countdown { remaining_s: 2.5 });
        assert_eq!(b.next_deadline_ns(T0), Some(T0 + COUNTDOWN_NS));
        // 3 s of circling: nothing recorded.
        let (rec, ign, _) = feed(&mut b, &mut packets, T0, T0 + COUNTDOWN_NS, 1000);
        assert_eq!((rec, ign, packets), (0, 3000, 0));
        // The first report at t = 0 clears the numbers and is the first one measured.
        let a = b.admit(T0 + COUNTDOWN_NS, 0);
        assert_eq!(a, Admit { reset: true, record: true });
        packets = 1;
        assert!(matches!(b.state(T0 + COUNTDOWN_NS + 1_000_000_000), BenchState::Recording { elapsed_s, .. } if (elapsed_s - 1.0).abs() < 1e-9));
        // 8 kHz: 20 000 reports after 2.5 s, still the full 20 s.
        let (rec, _, resets) = feed(&mut b, &mut packets, T0 + COUNTDOWN_NS + 125_000, T0 + COUNTDOWN_NS + TARGET_NS, 8000);
        assert_eq!(resets, 0);
        assert_eq!(rec, 159_999);
        assert!(!b.frozen(), "not before 20 s even with 160 000 reports");
        assert_eq!(b.next_deadline_ns(T0 + COUNTDOWN_NS), Some(T0 + COUNTDOWN_NS + TARGET_NS));
        // The first report at 20.0 s locks; it and everything after it are ignored.
        let (rec, ign, _) = feed(&mut b, &mut packets, T0 + COUNTDOWN_NS + TARGET_NS, T0 + COUNTDOWN_NS + TARGET_NS + 5_000_000_000, 8000);
        assert_eq!((rec, ign), (0, 40_000));
        assert!(b.complete() && b.frozen());
        assert_eq!(packets, 160_000);
        assert_eq!(b.state(u64::MAX), BenchState::Locked { run: true, elapsed_s: 20.0 });
        assert_eq!(b.next_deadline_ns(T0), None);
    }

    #[test]
    fn a_1khz_run_short_of_20_000_at_20_s_records_on_until_it_has_them() {
        let mut b = Benchmark::new();
        b.command(BenchCmd::Start, T0);
        let start = T0 + COUNTDOWN_NS;
        let mut packets = 0;
        // Hand reversals: 250 empty slots over the 20 s.
        let mut t = start;
        for i in 0..20_000u64 {
            if i % 80 == 0 {
                t += 1_000_000;
                continue;
            }
            let a = b.admit(t, packets);
            if a.reset {
                packets = 0;
            }
            assert!(a.record);
            packets += 1;
            t += 1_000_000;
        }
        assert_eq!(packets, 19_750);
        assert_eq!(b.tick(start + TARGET_NS, packets), Effect::None, "20 s but 250 short: keep recording");
        assert_eq!(b.next_deadline_ns(start + TARGET_NS), Some(start + CAP_NS));
        let (rec, _, _) = feed(&mut b, &mut packets, start + TARGET_NS, start + TARGET_NS + 1_000_000_000, 1000);
        assert_eq!(rec, 250, "exactly the missing 250, then locked");
        assert_eq!(packets, 20_000);
        assert!(b.complete());
        assert!(matches!(b.state(0), BenchState::Locked { run: true, elapsed_s } if (elapsed_s - 20.25).abs() < 1e-9));
    }

    #[test]
    fn a_hand_that_stops_ends_incomplete_after_30_s() {
        let mut b = Benchmark::new();
        b.command(BenchCmd::Start, T0);
        let start = T0 + COUNTDOWN_NS;
        let mut packets = 0;
        feed(&mut b, &mut packets, start, start + 12_400_000_000, 1000);
        assert_eq!(packets, 12_400);
        // No more reports: only the clock ends it.
        assert_eq!(b.tick(start + 29_999_000_000, packets), Effect::None);
        assert_eq!(b.tick(start + CAP_NS, packets), Effect::Locked);
        assert_eq!(b.state(0), BenchState::Incomplete { packets: 12_400 });
        assert!(!b.admit(start + CAP_NS + 1, packets).record, "an incomplete run is frozen too");
        assert_eq!(Benchmark::incomplete_message(12_400, "en"), "Keep moving mouse steadily — got 12,400 / 20,000 packets");
        assert_eq!(Benchmark::incomplete_message(12_400, "uk"), "Рухайте мишею рівно — є 12\u{a0}400 / 20\u{a0}000 пакетів");
        assert_eq!(b.primary_label("en"), "Run again");
        assert_eq!(b.live_label("uk"), Some("Наживо"));
        // A tick that comes late (the window slept through the run) still ends it once.
        let mut late = Benchmark::new();
        late.command(BenchCmd::Start, T0);
        assert_eq!(late.tick(T0 + COUNTDOWN_NS + CAP_NS, 0), Effect::Locked);
        assert_eq!(late.state(0), BenchState::Incomplete { packets: 0 });
    }

    #[test]
    fn space_and_esc_and_the_buttons() {
        let mut b = Benchmark::new();
        assert_eq!((b.primary_label("en"), b.primary_label("uk")), ("20s Benchmark", "20 с Тест"));
        assert_eq!(b.live_label("en"), None);
        // Space freezes the live view and resumes it.
        assert_eq!(b.command(BenchCmd::Toggle, T0), Effect::Locked);
        assert_eq!(b.state(T0), BenchState::Locked { run: false, elapsed_s: 0.0 });
        assert!(!b.admit(T0, 9).record && !b.complete());
        assert_eq!(b.primary_label("en"), "20s Benchmark");
        assert_eq!(b.live_label("en"), Some("Live"));
        assert_eq!(b.command(BenchCmd::Toggle, T0), Effect::None);
        assert!(b.live() && b.admit(T0, 9).record);
        // Freeze only from live; Esc does nothing in live.
        assert_eq!(b.command(BenchCmd::Cancel, T0), Effect::None);
        assert!(b.live());
        // A run: Cancel / Esc / Space all go back to live, no lock.
        for cmd in [BenchCmd::Cancel, BenchCmd::Toggle] {
            assert_eq!(b.command(BenchCmd::Start, T0), Effect::Reset);
            assert_eq!((b.primary_label("en"), b.primary_label("uk")), ("Cancel", "Скасувати"));
            assert_eq!(b.primary_cmd(), BenchCmd::Cancel);
            assert_eq!(b.command(BenchCmd::Freeze, T0), Effect::None, "no freeze in the middle of a run");
            assert_eq!(b.command(cmd, T0 + 1), Effect::None);
            assert!(b.live(), "{cmd:?}");
            b.command(BenchCmd::Start, T0);
            b.tick(T0 + COUNTDOWN_NS, 0);
            assert!(b.running());
            b.command(cmd, T0 + COUNTDOWN_NS + 1);
            assert!(b.live(), "{cmd:?} while recording");
        }
        // Run again after a lock; Live goes back.
        b.command(BenchCmd::Start, T0);
        b.tick(T0 + COUNTDOWN_NS, 0);
        b.tick(T0 + COUNTDOWN_NS + TARGET_NS, TARGET_PACKETS);
        assert_eq!((b.primary_label("en"), b.primary_label("uk")), ("Run again", "Ще раз"));
        assert_eq!(b.primary_cmd(), BenchCmd::Start);
        assert_eq!(b.run_elapsed_s(), Some(20.0));
        assert_eq!(b.command(BenchCmd::Live, T0), Effect::Reset, "Live after a run clears it");
        assert!(b.live());
        assert_eq!(b.run_elapsed_s(), None);
    }

    #[test]
    fn live_after_a_lock_starts_fresh_and_every_change_bumps_the_generation() {
        let mut b = Benchmark::new();
        let mut packets = 0;
        let g0 = b.run_gen();
        b.command(BenchCmd::Start, T0);
        let g1 = b.run_gen();
        assert!(g1 > g0, "Start");
        feed(&mut b, &mut packets, T0, T0 + COUNTDOWN_NS + TARGET_NS + 1_000_000, 1000);
        assert!(b.run_gen() > g1, "the countdown's end clears the numbers");
        assert!(b.complete());
        let locked = b.run_gen();
        // Moving the mouse after the lock changes nothing, not even the generation.
        let (rec, _, _) = feed(&mut b, &mut packets, T0 + 30_000_000_000, T0 + 31_000_000_000, 1000);
        assert_eq!((rec, b.run_gen()), (0, locked));
        // Space or `Live`: a fresh live view (the platform clears every number).
        let mut space = b;
        assert_eq!(space.command(BenchCmd::Toggle, T0), Effect::Reset);
        assert!(space.live() && space.run_gen() > locked);
        assert_eq!(b.command(BenchCmd::Live, T0), Effect::Reset);
        assert!(b.run_gen() > locked);
        // An incomplete run too.
        let mut inc = Benchmark::new();
        inc.command(BenchCmd::Start, T0);
        inc.tick(T0 + COUNTDOWN_NS + CAP_NS, 10);
        assert_eq!(inc.command(BenchCmd::Live, T0), Effect::Reset);
        // A manual freeze resumes the same view, but a validation of the frozen numbers is void.
        let mut m = Benchmark::new();
        m.command(BenchCmd::Freeze, T0);
        let frozen = m.run_gen();
        assert_eq!(m.command(BenchCmd::Live, T0), Effect::None);
        assert!(m.run_gen() > frozen);
        // Esc mid-run, Reset and another pointer.
        let mut r = Benchmark::new();
        r.command(BenchCmd::Start, T0);
        let g = r.run_gen();
        r.command(BenchCmd::Cancel, T0 + 1);
        assert!(r.run_gen() > g);
        r.command(BenchCmd::Start, T0 + 2);
        let g = r.run_gen();
        r.restart();
        assert!(r.live() && r.run_gen() > g, "Reset / pointer change cancels the run");
        // Freezing for a validation keeps the generation.
        let g = r.run_gen();
        r.command(BenchCmd::Freeze, T0 + 3);
        assert_eq!(r.run_gen(), g);
    }

    #[test]
    fn the_status_strip_reads_in_both_languages() {
        let mut b = Benchmark::new();
        b.command(BenchCmd::Start, T0);
        let v = b.view(T0 + 100_000_000, 0, "en");
        assert_eq!(v.title, "Starting in 3… (move mouse now)");
        assert_eq!(v.tone, BenchTone::Countdown);
        assert_eq!(b.view(T0 + 1_500_000_000, 0, "en").title, "Starting in 2… (move mouse now)");
        assert_eq!(b.view(T0 + 2_900_000_000, 0, "uk").title, "Старт через 1… (рухайте мишею)");
        b.tick(T0 + COUNTDOWN_NS, 0);
        let v = b.view(T0 + COUNTDOWN_NS + 5_800_000_000, 5_840, "en");
        assert_eq!(v.title, "Recording 20s benchmark · 14.2 s left");
        assert_eq!(v.detail, "5,840 / 20,000 pkts");
        assert_eq!(v.tone, BenchTone::Recording);
        assert!((v.progress.unwrap() - 0.29).abs() < 1e-9);
        let v = b.view(T0 + COUNTDOWN_NS + 5_800_000_000, 5_840, "uk");
        assert_eq!(v.title, "Запис 20 с тесту · ще 14,2 с");
        assert_eq!(v.detail, "5\u{a0}840 / 20\u{a0}000 пак.");
        assert_eq!(b.view(T0 + COUNTDOWN_NS + TARGET_NS + 1, 19_750, "en").title, "Recording 20s benchmark · keep moving");
        b.tick(T0 + COUNTDOWN_NS + TARGET_NS, TARGET_PACKETS);
        let v = b.view(0, TARGET_PACKETS, "en");
        assert_eq!((v.title.as_str(), v.detail.as_str(), v.tone), ("LOCKED · 20s BENCHMARK COMPLETE", "Ready to Validate online or Export proof card", BenchTone::Locked));
        assert_eq!(b.view(0, 0, "uk").title, "ЗАФІКСОВАНО · 20 с ТЕСТ ЗАВЕРШЕНО");
        for lang in ["en", "uk"] {
            let texts = fit_texts(lang);
            assert_eq!(texts.len(), 14);
            assert!(texts.iter().all(|(t, _)| !t.is_empty()));
        }
    }
}
