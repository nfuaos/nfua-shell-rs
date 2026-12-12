//! A realistic run (measured on an NFUA OS desktop: 1 kHz mouse, 144 Hz monitor) for screenshots,
//! layout tests and the offline validation tests.
//!
//! The sample hardware carries generic names, never a vendor's product or trademark; a Ukrainian
//! card gets them in Ukrainian ([`localize`]).

use crate::accel::MouseAccelState;
use crate::summary::{ClockSource, DisplayStackKind, FrameSummary, InputNumbers, Platform, ProbeSummary, SystemRow};

/// The sample run's hardware and settings: generic names only.
pub const CPU: &str = "16-core desktop processor";
pub const GPU: &str = "Desktop graphics card";
pub const MOUSE: &str = "Wireless gaming mouse";
pub const POWER_PLAN: &str = "High performance";

/// The 64-bin interval histogram of a 1 kHz mouse: a tight spike at `T`, a few USB micro-frame
/// neighbours and rare late reports.
fn histogram() -> Vec<u32> {
    let mut h = vec![0u32; crate::hist::COMPACT_BINS];
    // Bins are 62.5 µs wide and centred: bin 16 is 1000 µs, 18 is 1125, 32 is 2000, 48 is 3000.
    for (bin, n) in [(12, 4), (16, 21_105), (18, 120), (20, 30), (24, 25), (32, 10), (48, 24)] {
        h[bin] = n;
    }
    h
}

pub fn summary(platform: Platform) -> ProbeSummary {
    let (clock, stack) = match platform {
        Platform::Linux => (ClockSource::KernelEvdevUs, DisplayStackKind::X11Uncomposited),
        Platform::Windows => (ClockSource::Win32RawInputQpcUs, DisplayStackKind::WindowsDwm),
    };
    let mut s = ProbeSummary::new(platform, clock);
    s.demo = true;
    s.display_stack = Some(stack);
    s.cpu = CPU.into();
    s.gpu = GPU.into();
    s.monitor = "3840×2160 · 144 Hz".into();
    s.mouse = MOUSE.into();
    s.input = InputNumbers {
        polling_hz: 1000.0,
        polling_tier_hz: Some(1000),
        target_us: 1000,
        packets: 21_319,
        // 10 intervals of 2T and 24 of 3T.
        missing: 58,
        miss_rate: 58.0 / (21_319.0 + 58.0),
        overflow: 0,
        sustained_s: 19.6,
        run_s: Some(20.0),
        stability: Some(0.9956),
        jitter_sigma_us: Some(109.4),
        p50_us: Some(1000),
        p99_us: Some(1003),
        p999_us: Some(2999),
        delivery_p50_us: Some(18),
        delivery_p99_us: Some(725),
        delivery_p999_us: Some(1669),
        events_per_wakeup: Some(1.0),
        histogram: histogram(),
        wakeup_bins: [21_319, 0, 0, 0, 0, 0, 0, 0],
    };
    match platform {
        Platform::Linux => {
            s.os_name = "NFUA OS 26.04".into();
            s.kernel = "7.3.8-nfua3".into();
            s.scheduler = "nfua-sched · esports".into();
            s.timer_res_us = Some(0.001);
            s.frames = Some(FrameSummary {
                refresh_hz: 144.0,
                measured_hz: 144.0,
                frame_count: 792,
                dropped_frames: 0,
                p99_frametime_ms: Some(6.944),
                sync_mode: "XPresent · FLIP".into(),
            });
            s.system_rows = vec![
                SystemRow { key: "Scheduler", value: "nfua-sched · esports".into() },
                SystemRow { key: "Timer slack", value: "1 ns".into() },
                SystemRow { key: "Xorg input thread", value: "CPU 3 · CCD0".into() },
            ];
            s.mouse_accel = Some(MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(0.0)));
        }
        Platform::Windows => {
            s.os_name = "Windows 11 Pro 24H2".into();
            s.kernel = "10.0.26100".into();
            s.scheduler = POWER_PLAN.into();
            s.timer_res_us = Some(500.0);
            s.input.delivery_p50_us = None;
            s.input.delivery_p99_us = None;
            s.input.delivery_p999_us = None;
            s.input.events_per_wakeup = Some(1.02);
            s.input.wakeup_bins = [20_899, 210, 0, 0, 0, 0, 0, 0];
            s.frames = Some(FrameSummary {
                refresh_hz: 144.0,
                measured_hz: 143.99,
                frame_count: 1440,
                dropped_frames: 2,
                p99_frametime_ms: Some(7.02),
                sync_mode: "DXGI · FLIP_DISCARD".into(),
            });
            s.system_rows = vec![
                SystemRow { key: "Timer resolution", value: "0.50 ms".into() },
                SystemRow { key: "Power plan", value: POWER_PLAN.into() },
                SystemRow { key: "Logical cores", value: "16".into() },
            ];
            s.mouse_accel = Some(MouseAccelState::from_windows(false, 10));
        }
    }
    s
}

/// The sample's generic texts in `lang` (its units and decimals too): a Ukrainian demo card
/// shows no English hardware names.
pub fn localize(s: &mut ProbeSummary, lang: &str) {
    let t = |en: &'static str| crate::strings::tr(lang, en);
    for v in [&mut s.cpu, &mut s.gpu, &mut s.mouse, &mut s.scheduler] {
        if let Some(&en) = [CPU, GPU, MOUSE, POWER_PLAN].iter().find(|&&e| e == v.as_str()) {
            *v = t(en).to_string();
        }
    }
    for row in &mut s.system_rows {
        if row.value == POWER_PLAN {
            row.value = t(POWER_PLAN).to_string();
        } else if let Some(ms) = row.value.strip_suffix(" ms").and_then(|v| v.parse::<f64>().ok()) {
            row.value = format!("{} {}", crate::strings::fmt_dec(lang, ms, 2), t("ms"));
        } else if let Some(ns) = row.value.strip_suffix(" ns") {
            row.value = format!("{ns} {}", t("ns"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sample_names_no_brand_and_reads_in_ukrainian() {
        for p in [Platform::Linux, Platform::Windows] {
            let s = summary(p);
            let text = format!("{} {} {} {}", s.cpu, s.gpu, s.mouse, s.monitor);
            for brand in ["AMD", "Ryzen", "NVIDIA", "GeForce", "RTX", "Intel", "Endgame", "Logitech", "Razer"] {
                assert!(!text.contains(brand), "{p:?}: {brand} in {text}");
            }
            let mut uk = s.clone();
            localize(&mut uk, "uk");
            for v in [&uk.cpu, &uk.gpu, &uk.mouse] {
                assert!(!v.chars().any(|c| c.is_ascii_alphabetic()), "{p:?}: {v}");
            }
            let mut en = s.clone();
            localize(&mut en, "en");
            assert_eq!((en.cpu, en.gpu, en.mouse), (s.cpu.clone(), s.gpu.clone(), s.mouse.clone()));
        }
        let mut w = summary(Platform::Windows);
        localize(&mut w, "uk");
        assert!(w.system_rows.iter().any(|r| r.value == "0,50 мс"), "{:?}", w.system_rows);
        assert_eq!(w.scheduler, "Висока продуктивність");
    }
}
