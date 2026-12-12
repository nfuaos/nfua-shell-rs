//! The Linux side of the shared 1200×630 proof card: a hard-pixel FreeType canvas over a
//! [`ShmSurface`], and the [`ProbeSummary`] of a scrubbed [`crate::card_state`] copy.

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_probe_core::card::{self, Canvas, Rgb};
use nfua_probe_core::stats::WakeupBins;
use nfua_probe_core::summary::{ClockSource, DisplayStackKind, FrameSummary, InputNumbers, Platform, ProbeSummary, SystemRow};

use crate::display_stack::DisplayStack;
use crate::input_thread::Source;
use crate::strings::tr_in;
use crate::ui::{monitor_fact, UiState};
use crate::vblank::{Verdict, PROOF_MIN_NS};

/// Draws the core card with the probe's own text engine.
pub struct ShmCanvas<'a> {
    pub surf: &'a mut ShmSurface,
    pub text: &'a mut TextEngine,
}

fn role(bold: bool) -> FontRole {
    if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    }
}

impl Canvas for ShmCanvas<'_> {
    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        self.surf.fill_rect(x, y, w, h, c);
    }

    fn measure(&mut self, text: &str, px: u32, bold: bool) -> i32 {
        // Sizes come in physical pixels: scale 1 keeps FreeType at exactly `px`.
        self.text.measure_width(text, px as f32, 1.0, role(bold))
    }

    fn draw(&mut self, x: i32, baseline: i32, clip_x1: i32, text: &str, px: u32, bold: bool, c: Rgb) -> i32 {
        self.surf.draw_text(self.text, x, baseline, clip_x1, text, px as f32, 1.0, role(bold), c)
    }
}

pub fn stack_kind(d: DisplayStack) -> DisplayStackKind {
    match d {
        DisplayStack::X11Direct => DisplayStackKind::X11Uncomposited,
        DisplayStack::X11Composited => DisplayStackKind::X11Composited,
        DisplayStack::XWayland => DisplayStackKind::WaylandComposited,
    }
}

/// The resolution of `CLOCK_MONOTONIC` in µs (1 ns on any high-resolution kernel).
pub fn timer_res_us() -> Option<f64> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out-pointer.
    let r = unsafe { libc::clock_getres(libc::CLOCK_MONOTONIC, &mut ts) };
    (r == 0).then(|| ts.tv_sec as f64 * 1e6 + ts.tv_nsec as f64 / 1000.0)
}

/// The input numbers of a card, a validation and the live readiness line: the headline source's
/// numbers (kernel stamps when on), delivery latency only with kernel stamps.
pub fn input_numbers(inp: &crate::input_thread::InputStats) -> InputNumbers {
    let src = inp.headline();
    let target_us = src.poll.target_ns().map_or(1000, |t| (t / 1000).max(1));
    let lat = &inp.matcher.latency;
    let delivery = inp.source() == Source::Kernel && lat.count() > 0;
    InputNumbers {
        // The rate the run sustained: slowing down to press a button changes nothing.
        polling_hz: src.sustained_hz(),
        polling_tier_hz: src.poll.tier(),
        target_us,
        packets: src.packets,
        missing: src.missing.missing,
        miss_rate: nfua_probe_core::stats::missing_share(src.missing.missing, src.packets),
        overflow: inp.overflow,
        sustained_s: src.missing.sustained_ns as f64 / 1e9,
        // A finished 20 s run submits its own length.
        run_s: inp.bench.run_elapsed_s(),
        stability: src.stability(),
        jitter_sigma_us: src.intervals.stddev(),
        p50_us: src.intervals.percentile(0.5),
        p99_us: src.intervals.percentile(0.99),
        p999_us: src.intervals.percentile(0.999),
        delivery_p50_us: delivery.then(|| lat.percentile(0.5)).flatten(),
        delivery_p99_us: delivery.then(|| lat.percentile(0.99)).flatten(),
        delivery_p999_us: delivery.then(|| lat.percentile(0.999)).flatten(),
        events_per_wakeup: inp.events_per_wakeup(),
        histogram: src.intervals.compact(target_us),
        wakeup_bins: WakeupBins::from_counts(&inp.bursts).0,
    }
}

/// The card / validation summary of a [`crate::card_state`] copy, in `lang`.
pub fn summary(card: &UiState, lang: &str) -> ProbeSummary {
    let inp = &card.input;
    let clock = match inp.source() {
        Source::Kernel => ClockSource::KernelEvdevUs,
        Source::Delivery => ClockSource::Xinput2Us,
    };
    let mut s = ProbeSummary::new(Platform::Linux, clock);
    s.display_stack = card.display.map(stack_kind);
    s.os_name = card.system.os.clone();
    s.kernel = card.system.kernel.clone();
    s.cpu = card.system.cpu.clone();
    s.gpu = card.system.gpu.clone();
    let monitor = monitor_fact(&card.frames);
    s.monitor = if monitor == "—" { String::new() } else { monitor };
    let pointer = inp.source_id.and_then(|id| inp.pointers.iter().find(|p| p.id == id)).or_else(|| inp.pointers.iter().find(|p| p.enabled));
    s.mouse = pointer.map(|p| p.name.clone()).unwrap_or_default();
    let not_running = tr_in(lang, "not running");
    s.scheduler = card.system.sched.clone().unwrap_or_default();
    s.timer_res_us = timer_res_us();
    s.input = input_numbers(inp);
    // A frame proof counts only where the server gave real VBlank stamps, and only a completed
    // one without holes in its stamps (one that already proved skips shows them regardless).
    s.frames = card.frames.last.as_ref().filter(|o| o.stats.verdict(PROOF_MIN_NS) != Verdict::NoVblank && o.stats.frames > 0 && card_worthy(o)).map(|o| {
        let st = &o.stats;
        let hz = |p: Option<u64>| p.filter(|&p| p > 0).map_or(0.0, |p| 1e9 / p as f64);
        FrameSummary {
            refresh_hz: hz(o.randr_period_ns.or(Some(o.crtc.period_ns))),
            measured_hz: hz(o.measured_period_ns.or(o.randr_period_ns)),
            frame_count: st.frames,
            dropped_frames: st.skips().max(st.skip.confirmed_skips()),
            p99_frametime_ms: st.frametime.percentile(0.99).map(|us| us as f64 / 1000.0),
            sync_mode: format!("{} · {}", o.backend.label(), st.last_mode.map_or("—", |m| m.label())),
        }
    });
    let sys = &card.system;
    let thread = match sys.rows.iter().find(|r| r.comm == "InputThread") {
        Some(r) => format!("CPU {}{}", r.stat.cpu, r.ccd.map_or(String::new(), |c| format!(" · CCD{c}"))),
        None if sys.xorg_pid.is_some() => tr_in(lang, "n/a (virtual display)").to_string(),
        None => "—".to_string(),
    };
    s.system_rows = vec![
        SystemRow { key: "Scheduler", value: sys.sched.clone().unwrap_or_else(|| not_running.to_string()) },
        SystemRow { key: "Timer slack", value: format!("{} {}", sys.slack_ns, tr_in(lang, "ns")) },
        SystemRow { key: "Xorg input thread", value: thread },
    ];
    s.validated_id = card.validated.as_ref().map(|v| v.id.clone());
    s.replay = card.replay_name.is_some();
    // The OS setting of now says nothing about a recorded stream.
    s.mouse_accel = if s.replay { None } else { card.accel.clone() };
    s
}

/// Render the card of `sum` at `s` into a new surface of exactly [`card::card_size`].
pub fn render(text: &mut TextEngine, sum: &ProbeSummary, lang: &str, s: f32) -> ShmSurface {
    let (w, h) = card::card_size(s);
    let mut surf = ShmSurface::new_offscreen(w, h);
    card::render(&mut ShmCanvas { surf: &mut surf, text }, s, sum, lang);
    surf
}

/// A proof the card may show: one with confirmed skips, or a completed one whose stamps had no
/// hole (a clean-looking but cut-short or gapped proof certifies nothing).
pub fn card_worthy(o: &crate::proof::ProofOutcome) -> bool {
    let skips = o.stats.skips().max(o.stats.skip.confirmed_skips());
    skips > 0 || (o.complete() && o.stats.skip.gaps == 0)
}
