//! Hybrid laptops, Intel and AMD integrated graphics of `io.github.nfuaos.Gpu1`: fake sysfs trees in a
//! temporary root only.

use super::*;
use crate::testing::{ok, temp_root, Bench, MockRunner, TempRoot};

const I915: &str = "/sys/class/drm/card0";
const XE: &str = "/sys/class/drm/card0/device/tile0/gt0/freq0";
const AMD_LEVEL_FILE: &str = "/sys/class/drm/card1/device/power_dpm_force_performance_level";
const DGPU: &str = "/sys/bus/pci/devices/0000:01:00.0";

/// Every call is recorded; a card tool that answers would be an NVIDIA card that is awake.
fn no_card_tool() -> Arc<MockRunner> {
    MockRunner::new(|t, a| match t {
        Tool::Systemctl => ok(""),
        _ => Err(format!("{t:?} {a:?} could not be started")),
    })
}

fn bench(r: &TempRoot, run: &Arc<MockRunner>) -> Bench {
    Bench::new(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())))
}

fn smi_calls(run: &MockRunner) -> Vec<String> {
    run.lines().into_iter().filter(|l| l.starts_with("GpuSmi")).collect()
}

/// Intel `i915`: RPn 300, RP0 1300, now 300..1300 MHz.
fn i915(r: &TempRoot) {
    r.write(&format!("{I915}/device/vendor"), "0x8086\n");
    r.write(&format!("{I915}/gt_RPn_freq_mhz"), "300\n");
    r.write(&format!("{I915}/gt_RP0_freq_mhz"), "1300\n");
    r.write(&format!("{I915}/gt_min_freq_mhz"), "300\n");
    r.write(&format!("{I915}/gt_max_freq_mhz"), "1300\n");
}

/// Intel `xe`: RPn 400, RP0 2000, now 400..2000 MHz.
fn xe(r: &TempRoot) {
    r.write(&format!("{I915}/device/vendor"), "0x8086\n");
    r.write(&format!("{XE}/rpn_freq"), "400\n");
    r.write(&format!("{XE}/rp0_freq"), "2000\n");
    r.write(&format!("{XE}/min_freq"), "400\n");
    r.write(&format!("{XE}/max_freq"), "2000\n");
}

fn amd(r: &TempRoot) {
    r.write("/sys/class/drm/card1/device/vendor", "0x1002\n");
    r.write(AMD_LEVEL_FILE, "auto\n");
}

/// A laptop with a charger online or not.
fn laptop(r: &TempRoot, plugged: bool) {
    r.write("/sys/class/power_supply/BAT0/type", "Battery\n");
    r.write("/sys/class/power_supply/AC/type", "Mains\n");
    r.write("/sys/class/power_supply/AC/online", if plugged { "1\n" } else { "0\n" });
}

/// The NVIDIA card of a hybrid laptop, sleeping or awake.
fn dgpu(r: &TempRoot, status: &str) {
    r.write("/sys/class/drm/card1/device/vendor", "0x10de\n");
    r.write("/sys/class/drm/card1/device/power/runtime_status", &format!("{status}\n"));
    r.write(&format!("{DGPU}/vendor"), "0x10de\n");
    r.write(&format!("{DGPU}/class"), "0x030200\n");
    r.write(&format!("{DGPU}/power/runtime_status"), &format!("{status}\n"));
    // Its sound function never counts.
    r.write("/sys/bus/pci/devices/0000:01:00.1/vendor", "0x10de\n");
    r.write("/sys/bus/pci/devices/0000:01:00.1/class", "0x040300\n");
    r.write("/sys/bus/pci/devices/0000:01:00.1/power/runtime_status", "active\n");
}

#[test]
fn the_intel_floor_of_each_plan() {
    for (plan, desktop_ac, laptop_ac, battery) in [
        ("power-saver", 300, 300, 300),
        ("balanced", 800, 300, 300),
        ("performance", 1000, 1000, 300),
        ("max-performance", 1300, 1300, 300),
    ] {
        assert_eq!(intel_floor(plan, false, false, 300, 1300), desktop_ac, "{plan} desktop");
        assert_eq!(intel_floor(plan, true, false, 300, 1300), laptop_ac, "{plan} laptop");
        assert_eq!(intel_floor(plan, true, true, 300, 1300), battery, "{plan} battery");
        assert_eq!(intel_floor(plan, false, true, 300, 1300), battery, "{plan} desktop+bat");
    }
    assert_eq!(intel_floor("balanced", false, false, 500, 500), 500);
    // Iris Xe (RPn 300 .. RP0 1500) & HD 4000 (RPn 350 .. RP0 1050) stay at RPn on laptop balanced!
    assert_eq!(intel_floor("balanced", true, false, 300, 1500), 300);
    assert_eq!(intel_floor("balanced", true, false, 350, 1050), 350);
}

#[test]
fn a_sleeping_nvidia_card_of_a_hybrid_laptop_is_never_woken() {
    for plugged in [true, false] {
        let r = temp_root("gpu-rtd3");
        laptop(&r, plugged);
        dgpu(&r, "suspended");
        i915(&r);
        // A card tool that would answer: it must still never be started (neither GetInfo nor ApplyPowerPlan!).
        let run = MockRunner::new(|t, _| match t {
            Tool::GpuSmi => ok("0, 00000000:01:00.0, Card\n"),
            _ => ok(""),
        });
        let info = bench(&r, &run).json("GetInfo", &());
        assert!(smi_calls(&run).is_empty(), "GetInfo woke RTD3 card: {:?}", run.lines());
        assert_eq!((&info["nvidia_rtd3_suspended"], &info["card"]), (&json!(true), &Value::Null));
        let v = bench(&r, &run).json("ApplyPowerPlan", &("balanced",));
        assert!(smi_calls(&run).is_empty(), "{:?}", run.lines());
        assert_eq!((&v["nvidia_rtd3_suspended"], &v["vendor"]), (&json!(true), &json!("intel")));
        assert_eq!(r.read(&format!("{I915}/gt_min_freq_mhz")), "300");
        assert_eq!(v["intel"][0]["min_freq_mhz"], json!(300));
        // The boot job leaves it asleep as well (on AC power) and keeps i915 at RPn.
        let said = Mutex::new(Vec::<String>::new());
        let say = |t: &str| said.lock().unwrap().push(t.to_string());
        assert_eq!(boot_apply(r.config(), run.clone(), &say), 0);
        assert!(smi_calls(&run).is_empty());
        if plugged {
            assert!(said.lock().unwrap().iter().any(|l| l.contains("runtime D3")));
        }
    }
    // Tablet chassis 30 counts as a laptop too.
    let r = temp_root("gpu-rtd3-tablet");
    r.write("/sys/class/dmi/id/chassis_type", "30\n");
    dgpu(&r, "suspended");
    i915(&r);
    let run = MockRunner::new(|t, _| match t {
        Tool::GpuSmi => ok("0, 00000000:01:00.0, Card\n"),
        _ => ok(""),
    });
    assert_eq!(boot_apply(r.config(), run.clone(), &|_| {}), 0);
    assert!(smi_calls(&run).is_empty(), "chassis 30 must treat as laptop");

    // Awake, the card tool is used as before.
    let r = temp_root("gpu-rtd3-awake");
    laptop(&r, true);
    dgpu(&r, "active");
    let run = no_card_tool();
    let v = bench(&r, &run).json("ApplyPowerPlan", &("balanced",));
    assert!(!smi_calls(&run).is_empty());
    assert!(v.get("nvidia_rtd3_suspended").is_none());
    // A desktop never skips the card tool on ApplyPowerPlan, even with a sleeping card.
    let r = temp_root("gpu-rtd3-desktop");
    dgpu(&r, "suspended");
    let run = no_card_tool();
    bench(&r, &run).json("ApplyPowerPlan", &("balanced",));
    assert!(!smi_calls(&run).is_empty());
}

#[test]
fn intel_i915_and_xe_follow_all_four_plans() {
    let cases: [(&str, [u32; 2], [u32; 2]); 4] = [
        // (plan, [i915 laptop AC, xe laptop AC]); on battery & laptop balanced always RPn.
        ("power-saver", [300, 400], [300, 400]),
        ("balanced", [300, 400], [300, 400]),
        ("performance", [1000, 1520], [300, 400]),
        ("max-performance", [1300, 2000], [300, 400]),
    ];
    for (plan, ac, battery) in cases {
        for (i, (setup, file)) in
            [(i915 as fn(&TempRoot), format!("{I915}/gt_min_freq_mhz")), (xe, format!("{XE}/min_freq"))]
                .into_iter()
                .enumerate()
        {
            for plugged in [true, false] {
                let r = temp_root("gpu-intel");
                setup(&r);
                laptop(&r, plugged);
                let run = no_card_tool();
                let v = bench(&r, &run).json("ApplyPowerPlan", &(plan,));
                let want = if plugged { ac[i] } else { battery[i] };
                assert_eq!(r.read(&file), want.to_string(), "{plan} {i} {plugged}");
                assert_eq!((&v["vendor"], &v["on_battery"]), (&json!("intel"), &json!(!plugged)));
                assert_eq!(v["intel"][0]["driver"], if i == 0 { "i915" } else { "xe" });
            }
        }
    }
    // Desktop Intel balanced still raises the floor to 50%.
    let r = temp_root("gpu-intel-desktop-bal");
    i915(&r);
    let v = bench(&r, &no_card_tool()).json("ApplyPowerPlan", &("balanced",));
    assert_eq!(r.read(&format!("{I915}/gt_min_freq_mhz")), "800");
    assert_eq!(v["intel"][0]["min_freq_mhz"], 800);

    // A floor never passes the user's lower upper limit.
    let r = temp_root("gpu-intel-max");
    i915(&r);
    r.write(&format!("{I915}/gt_max_freq_mhz"), "900\n");
    bench(&r, &no_card_tool()).json("ApplyPowerPlan", &("max-performance",));
    assert_eq!(r.read(&format!("{I915}/gt_min_freq_mhz")), "900");
}

#[test]
fn the_boot_job_tunes_amd_only_and_intel_only_computers() {
    let said = Mutex::new(Vec::<String>::new());
    let say = |t: &str| said.lock().unwrap().push(t.to_string());
    // AMD only: the level of the kept mode (snappy by default).
    for (file, want) in [
        (None, "auto"),
        (Some(r#"{"mode": "max"}"#), "high"),
        (Some(r#"{"mode": "stock"}"#), "low"),
        (Some(r#"{"mode": "snappy", "plan": "performance"}"#), "auto"),
    ] {
        let r = temp_root("gpu-boot-amd");
        amd(&r);
        if let Some(f) = file {
            r.write(CLOCK_FILE, f);
        }
        assert_eq!(boot_apply(r.config(), no_card_tool(), &say), 0, "{file:?}");
        assert_eq!(r.read(AMD_LEVEL_FILE), want, "{file:?}");
    }
    // Intel only, i915 and xe: hardware default (RPn) when no explicit user plan is saved!
    for (setup, min, want_default) in [
        (i915 as fn(&TempRoot), format!("{I915}/gt_min_freq_mhz"), "300"),
        (xe, format!("{XE}/min_freq"), "400"),
    ] {
        let r = temp_root("gpu-boot-intel");
        setup(&r);
        assert_eq!(boot_apply(r.config(), no_card_tool(), &say), 0);
        assert_eq!(r.read(&min), want_default);
        r.write(CLOCK_FILE, r#"{"mode": "max", "plan": "max-performance"}"#);
        assert_eq!(boot_apply(r.config(), no_card_tool(), &say), 0);
        assert!(r.read(&min) == "1300" || r.read(&min) == "2000");
    }
    // ApplyPowerPlan on an AMD-only computer is runtime-only (never overwrites CLOCK_FILE).
    let r = temp_root("gpu-boot-amd-plan");
    amd(&r);
    let v = bench(&r, &no_card_tool()).json("ApplyPowerPlan", &("max-performance",));
    assert_eq!(v["saved"], json!(false));
    assert!(!r.path(CLOCK_FILE).exists());
    assert_eq!(r.read(AMD_LEVEL_FILE), "high");
    // Without a saved persistent CLOCK_FILE, boot_apply applies the safe snappy/balanced default ("auto").
    r.write(AMD_LEVEL_FILE, "high\n");
    assert_eq!(boot_apply(r.config(), no_card_tool(), &say), 0);
    assert_eq!(r.read(AMD_LEVEL_FILE), "auto");
    // Nothing at all (a virtual machine): exit 0, nothing written.
    let r = temp_root("gpu-boot-vm");
    assert_eq!(boot_apply(r.config(), no_card_tool(), &say), 0);
    assert!(said.lock().unwrap().last().unwrap().contains("nothing to do"));
    assert!(!r.path(CLOCK_FILE).exists());
}

#[test]
fn hybrid_laptop_igpu_still_tuned_on_custom_nvidia_override_and_failed_nvidia_step() {
    // Custom NVIDIA clock override active on a hybrid laptop: switching to battery must STILL drop
    // the Intel iGPU GT min floor back to RPn instead of returning early!
    let r = temp_root("gpu-hybrid-custom");
    laptop(&r, false);
    dgpu(&r, "active");
    i915(&r);
    r.write(&format!("{I915}/gt_min_freq_mhz"), "1000\n");
    r.write(CLOCK_FILE, r#"{"mode": "custom", "vram_floor_mhz": 810, "follow_power_plan": false}"#);
    let run = MockRunner::new(|t, a| match (t, a) {
        (Tool::GpuSmi, [q, ..]) if q.starts_with("--query-gpu=index") => ok("0, 00000000:01:00.0, Card\n"),
        _ => ok(""),
    });
    let v = bench(&r, &run).json("ApplyPowerPlan", &("performance",));
    assert_eq!((&v["skipped"], &v["reason"]), (&json!(true), &json!("custom_override_active")));
    assert_eq!(r.read(&format!("{I915}/gt_min_freq_mhz")), "300", "iGPU dropped to RPn on battery");
    assert_eq!(v["integrated"]["intel"][0]["min_freq_mhz"], json!(300));

    // Failed NVIDIA -rmc on battery: Intel iGPU still gets dropped to RPn before error returns.
    let r2 = temp_root("gpu-hybrid-nvfail");
    laptop(&r2, false);
    dgpu(&r2, "active");
    i915(&r2);
    r2.write(&format!("{I915}/gt_min_freq_mhz"), "1000\n");
    let fail_rmc = MockRunner::new(|t, a| match (t, a) {
        (Tool::GpuSmi, [q, ..]) if q.starts_with("--query-gpu=index") => ok("0, 00000000:01:00.0, Card\n"),
        (Tool::GpuSmi, ["-i", _, "-rmc"]) => crate::testing::fail("GPU fell off the bus"),
        _ => ok(""),
    });
    assert_eq!(bench(&r2, &fail_rmc).error("ApplyPowerPlan", &("performance",)), "Failed");
    assert_eq!(r2.read(&format!("{I915}/gt_min_freq_mhz")), "300", "iGPU still dropped to RPn despite NVIDIA error");
}
