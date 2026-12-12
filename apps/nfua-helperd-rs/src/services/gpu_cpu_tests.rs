//! Processor clocks of `io.github.nfuaos.Gpu1`: fake sysfs trees in a temporary root only.

use super::*;
use crate::testing::{refusals, temp_root, Bench, MockRunner, TempRoot};

const AMD_GOVS: &str = "performance powersave";
const EPPS: &str = "default performance balance_performance balance_power power";
const ACPI_GOVS: &str = "conservative ondemand userspace powersave performance schedutil";

/// No card tool at all: the processor part never needs one.
fn no_tool() -> Arc<MockRunner> {
    MockRunner::new(|t, a| match t {
        Tool::Systemctl => crate::testing::ok(""),
        _ => Err(format!("{t:?} {a:?} could not be started")),
    })
}

fn bench(r: &TempRoot) -> Bench {
    Bench::new(&r.config(), Arc::new(Gpu::new(r.config(), no_tool())))
}

fn gpu(r: &TempRoot) -> Gpu {
    Gpu::new(r.config(), no_tool())
}

fn f(n: u32, attr: &str) -> String {
    format!("{CPU_DIR}/cpu{n}/cpufreq/{attr}")
}

/// Cores `(number, highest kHz)`, lowest 400 MHz, now running 400 MHz..`old_max` kHz.
fn cpu_tree(r: &TempRoot, driver: &str, govs: &str, epps: &str, cores: &[(u32, u32)], old_max: u32) {
    for (i, (n, hw_max)) in cores.iter().enumerate() {
        r.write(&f(*n, "cpuinfo_min_freq"), "400000\n");
        r.write(&f(*n, "cpuinfo_max_freq"), &format!("{hw_max}\n"));
        r.write(&f(*n, "scaling_min_freq"), "400000\n");
        r.write(&f(*n, "scaling_max_freq"), &format!("{}\n", old_max.min(*hw_max)));
        r.write(&f(*n, "scaling_cur_freq"), &format!("{}\n", 1_000_000 + 1_000_000 * i as u32));
        r.write(&f(*n, "scaling_driver"), &format!("{driver}\n"));
        r.write(&f(*n, "scaling_governor"), "powersave\n");
        r.write(&f(*n, "scaling_available_governors"), &format!("{govs}\n"));
        if !epps.is_empty() {
            r.write(&f(*n, "energy_performance_preference"), "balance_performance\n");
            r.write(&f(*n, "energy_performance_available_preferences"), &format!("{epps}\n"));
        }
    }
    // Folders that are not cores, and an offline core without cpufreq.
    r.write(&format!("{CPU_DIR}/cpuidle/current_driver"), "acpi_idle\n");
    r.write(&format!("{CPU_DIR}/cpufreq/policy0/scaling_driver"), "x\n");
    r.write(&format!("{CPU_DIR}/cpu99/online"), "0\n");
}

/// A 16-core desktop processor on amd-pstate-epp, 0.4..5.0 GHz, with the global boost switch.
fn amd(tag: &str, old_max: u32) -> TempRoot {
    let r = temp_root(tag);
    let cores: Vec<(u32, u32)> = [0, 1, 2, 10].iter().map(|n| (*n, 5_000_000)).collect();
    cpu_tree(&r, "amd-pstate-epp", AMD_GOVS, EPPS, &cores, old_max);
    r.write(CPUFREQ_BOOST, "1\n");
    r
}

fn laptop(r: &TempRoot, plugged: bool) {
    r.write("/sys/class/power_supply/BAT0/type", "Battery\n");
    r.write("/sys/class/power_supply/ADP1/type", "Mains\n");
    r.write("/sys/class/power_supply/ADP1/online", if plugged { "1\n" } else { "0\n" });
}

fn wireless_mouse(r: &TempRoot) {
    r.write("/sys/class/power_supply/hidpp_battery_0/type", "Battery\n");
    r.write("/sys/class/power_supply/hidpp_battery_0/scope", "Device\n");
    r.write("/sys/class/power_supply/hidpp_battery_0/online", "1\n");
}

fn bios_locked(tag: &str) -> TempRoot {
    let r = temp_root(tag);
    for n in 0..2 {
        r.write(&format!("{CPU_DIR}/cpu{n}/topology/core_id"), &format!("{n}\n"));
    }
    r.write(
        "/proc/cpuinfo",
        "processor\t: 0\nmodel name\t: Test 16-Core Processor\ncpu MHz\t\t: 3999.000\n\n\
         processor\t: 1\nmodel name\t: Test 16-Core Processor\ncpu MHz\t\t: 4001.000\n",
    );
    r
}

/// What a core holds now: `(min, max, governor, preference)`.
fn core(r: &TempRoot, n: u32) -> (String, String, String, String) {
    let t = |a: &str| r.read(&f(n, a)).trim().to_string();
    (t("scaling_min_freq"), t("scaling_max_freq"), t("scaling_governor"), t("energy_performance_preference"))
}

fn want(min: u32, max: u32, gov: &str, epp: &str) -> (String, String, String, String) {
    (min.to_string(), max.to_string(), gov.into(), epp.into())
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
}

// ---- Desktop or laptop ----

#[test]
fn desktop_and_laptop_are_told_apart() {
    // Nothing at all: a desktop.
    let r = temp_root("cpu-ff-none");
    assert!(!gpu(&r).is_laptop() && !gpu(&r).on_battery());
    // A wireless mouse battery (scope=Device) never makes a laptop, even with a desktop chassis.
    let r = temp_root("cpu-ff-mouse");
    wireless_mouse(&r);
    r.write("/sys/class/dmi/id/chassis_type", "3\n");
    assert!(!gpu(&r).is_laptop() && !gpu(&r).on_battery());
    assert_eq!(gpu(&r).form_factor(), "desktop");
    // The computer's own battery: a laptop; on battery only without a charger online.
    for (plugged, battery) in [(true, false), (false, true)] {
        let r = temp_root("cpu-ff-bat");
        laptop(&r, plugged);
        wireless_mouse(&r);
        assert!(gpu(&r).is_laptop());
        assert_eq!(gpu(&r).on_battery(), battery, "plugged {plugged}");
    }
    // A USB-C charger counts as a charger.
    let r = temp_root("cpu-ff-usbc");
    r.write("/sys/class/power_supply/BAT1/type", "Battery\n");
    r.write("/sys/class/power_supply/ucsi-source-psy-1/type", "USB\n");
    r.write("/sys/class/power_supply/ucsi-source-psy-1/online", "1\n");
    assert!(gpu(&r).is_laptop() && !gpu(&r).on_battery());
    // No battery entry: the chassis type of the firmware decides.
    for (chassis, is_laptop) in
        [("3", false), ("4", false), ("8", true), ("9", true), ("10", true), ("11", true), ("14", true), ("30", true), ("31", true), ("32", true), ("x", false)]
    {
        let r = temp_root("cpu-ff-dmi");
        r.write("/sys/class/dmi/id/chassis_type", &format!("{chassis}\n"));
        assert_eq!(gpu(&r).is_laptop(), is_laptop, "chassis {chassis}");
        r.write("/sys/class/power_supply/AC/type", "Mains\n");
        r.write("/sys/class/power_supply/AC/online", "1\n");
        assert!(!gpu(&r).on_battery(), "chassis {chassis}");
    }
}

// ---- GetCpuClockInfo ----

#[test]
fn cpu_info_reads_an_amd_pstate_epp_tree() {
    let r = amd("cpu-info", 5_000_000);
    wireless_mouse(&r);
    let b = bench(&r);
    let i = b.json("GetCpuClockInfo", &());
    assert_eq!((&i["available"], &i["driver"], &i["cpu_count"]), (&json!(true), &json!("amd-pstate-epp"), &json!(4)));
    assert_eq!((&i["hw_min_mhz"], &i["hw_max_mhz"]), (&json!(400), &json!(5000)));
    assert_eq!((&i["cur_min_mhz"], &i["cur_max_mhz"]), (&json!(400), &json!(5000)));
    assert_eq!((&i["cur_mhz_min"], &i["cur_mhz_avg"], &i["cur_mhz_max"]), (&json!(1000), &json!(2500), &json!(4000)));
    assert_eq!((&i["governor"], &i["available_governors"]), (&json!("powersave"), &json!(["performance", "powersave"])));
    assert_eq!(i["epp"], "balance_performance");
    assert_eq!(strs(&i["available_epp"]).len(), 5);
    assert_eq!((&i["turbo_supported"], &i["turbo_on"]), (&json!(true), &json!(true)));
    assert_eq!((&i["form_factor"], &i["on_battery"]), (&json!("desktop"), &json!(false)));
    assert_eq!((&i["mode"], &i["policy_saved"], &i["follow_power_plan"]), (&json!("balanced"), &json!(false), &json!(true)));
    assert_eq!((&i["boot_persisted"], &i["bios_locked_note"]), (&json!(false), &Value::Null));
    assert_eq!(i["plan_presets"]["max-performance"]["min_mhz"], 400);
    assert_eq!(i["plan_presets"]["balanced"]["min_mhz"], 400);
    // Open: no prompt, nothing written.
    assert!(b.auth.asked.lock().unwrap().is_empty());
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    // The kept policy is reported.
    r.write(CPU_FILE, r#"{"mode": "custom", "min_floor_mhz": 1200, "max_cap_mhz": 3000, "follow_power_plan": false}"#);
    let i = b.json("GetCpuClockInfo", &());
    assert_eq!((&i["mode"], &i["min_floor_mhz"], &i["max_cap_mhz"]), (&json!("custom"), &json!(1200), &json!(3000)));
    assert_eq!((&i["follow_power_plan"], &i["policy_saved"]), (&json!(false), &json!(true)));
    // Intel: no_turbo = 1 is turbo off.
    let r = temp_root("cpu-info-intel");
    cpu_tree(&r, "intel_pstate", AMD_GOVS, EPPS, &[(0, 5_400_000), (1, 3_800_000)], 5_400_000);
    r.write(INTEL_NO_TURBO, "1\n");
    let i = bench(&r).json("GetCpuClockInfo", &());
    assert_eq!((&i["driver"], &i["hw_max_mhz"], &i["turbo_on"]), (&json!("intel_pstate"), &json!(5400), &json!(false)));
}

#[test]
fn cpu_info_reports_a_clock_locked_in_the_firmware() {
    let r = bios_locked("cpu-info-locked");
    let i = bench(&r).json("GetCpuClockInfo", &());
    assert_eq!((&i["available"], &i["cpu_count"]), (&json!(false), &json!(0)));
    assert_eq!(i["bios_locked_note"], BIOS_LOCKED);
    assert_eq!((&i["model_name"], &i["cur_mhz_avg"]), (&json!("Test 16-Core Processor"), &json!(4000)));
    assert_eq!((&i["cur_mhz_min"], &i["cur_mhz_max"], &i["logical_cpus"]), (&json!(3999), &json!(4001), &json!(2)));
    assert_eq!((&i["driver"], &i["available_governors"], &i["turbo_supported"]), (&Value::Null, &json!([]), &json!(false)));
    assert_eq!(i["form_factor"], "desktop");
    // Nothing to read at all: still an answer.
    let i = bench(&temp_root("cpu-info-empty")).json("GetCpuClockInfo", &());
    assert_eq!((&i["available"], &i["cur_mhz_avg"]), (&json!(false), &Value::Null));
}

// ---- ApplyCpuPowerPlan ----

#[test]
fn plans_on_a_desktop_write_the_ac_presets_to_every_core() {
    let cases = [
        ("power-saver", 400_000, 5_000_000, "powersave", "power", "1"),
        ("balanced", 400_000, 5_000_000, "powersave", "balance_performance", "1"),
        ("performance", 400_000, 5_000_000, "performance", "performance", "1"),
        ("max-performance", 400_000, 5_000_000, "performance", "performance", "1"),
    ];
    for (plan, min, max, gov, epp, boost) in cases {
        let r = amd("cpu-plan-desktop", 5_000_000);
        r.write(CPUFREQ_BOOST, "0\n");
        wireless_mouse(&r);
        let b = bench(&r);
        let v = b.json("ApplyCpuPowerPlan", &(plan,));
        assert_eq!((&v["form_factor"], &v["profile"], &v["saved"]), (&json!("desktop"), &json!("ac"), &json!(false)), "{plan}");
        for n in [0, 1, 2, 10] {
            assert_eq!(core(&r, n), want(min, max, gov, epp), "{plan} cpu{n}");
        }
        assert_eq!(r.read(CPUFREQ_BOOST), boost, "{plan}");
        // The offline core and the non-core folders are not touched.
        assert_eq!(r.read(&format!("{CPU_DIR}/cpufreq/policy0/scaling_driver")), "x\n");
        assert!(!r.path(&format!("{CPU_DIR}/cpu99/cpufreq")).exists());
        // Requires polkit authorization; runtime-only (never overwrites persistent CPU_FILE under allow_active=yes).
        assert_eq!(b.auth.asked.lock().unwrap().last().map(|a| a.0.as_str()), Some(PLAN_ACTION));
        assert!(!r.path(CPU_FILE).exists(), "ApplyCpuPowerPlan must not write persistent {CPU_FILE}");
        assert!(v["warnings"].as_array().unwrap().is_empty());
    }
    // Unknown plans never reach the processor.
    let r = amd("cpu-plan-bad", 5_000_000);
    for plan in ["turbo", "", "custom", "balanced "] {
        assert_eq!(bench(&r).error("ApplyCpuPowerPlan", &(plan,)), "Invalid", "{plan:?}");
    }
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    assert!(!r.path(CPU_FILE).exists());
}

#[test]
fn plans_on_a_laptop_follow_the_charger() {
    let battery = [
        ("power-saver", 400_000, 3_500_000, "powersave", "power", "0"),
        ("balanced", 400_000, 5_000_000, "powersave", "balance_power", "1"),
        ("performance", 1_500_000, 5_000_000, "powersave", "balance_performance", "1"),
        ("max-performance", 2_500_000, 5_000_000, "performance", "performance", "1"),
    ];
    for (plan, min, max, gov, epp, boost) in battery {
        let r = amd("cpu-plan-battery", 5_000_000);
        laptop(&r, false);
        let v = bench(&r).json("ApplyCpuPowerPlan", &(plan,));
        assert_eq!((&v["form_factor"], &v["on_battery"], &v["profile"]), (&json!("laptop"), &json!(true), &json!("battery")));
        assert_eq!(core(&r, 10), want(min, max, gov, epp), "{plan}");
        assert_eq!(r.read(CPUFREQ_BOOST), boost, "{plan}");
        // A battery choice is not kept for the boot job.
        assert_eq!(v["saved"], false);
        assert!(!r.path(CPU_FILE).exists());
    }
    // A laptop on AC power: thermal-safe raised floors (never hard-locks 100% turbo at idle!).
    let ac = [
        ("power-saver", 400_000, 5_000_000, "powersave", "power", "0"),
        ("balanced", 1_750_000, 5_000_000, "powersave", "balance_performance", "1"),
        ("performance", 2_750_000, 5_000_000, "performance", "performance", "1"),
        ("max-performance", 3_500_000, 5_000_000, "performance", "performance", "1"),
    ];
    for (plan, min, max, gov, epp, boost) in ac {
        let r = amd("cpu-plan-laptop-ac", 5_000_000);
        laptop(&r, true);
        let v = bench(&r).json("ApplyCpuPowerPlan", &(plan,));
        assert_eq!((&v["profile"], &v["saved"]), (&json!("ac"), &json!(false)));
        assert!(!r.path(CPU_FILE).exists());
        assert_eq!(core(&r, 0), want(min, max, gov, epp), "{plan}");
        assert_eq!(r.read(CPUFREQ_BOOST), boost, "{plan}");
    }
}

#[test]
fn raising_the_minimum_above_the_old_maximum_writes_the_maximum_first() {
    // The cores run 400..2000 MHz now; custom policy asks 5000..5000.
    let r = amd("cpu-order-up", 2_000_000);
    let v = bench(&r).json("SetCpuClockPolicy", &("custom", 5000u32, 5000u32, "performance", "performance", true, false));
    let w = strs(&v["writes"]);
    let pos = |s: &str| w.iter().position(|x| x == s).unwrap_or_else(|| panic!("{s} in {w:?}"));
    for c in ["cpu0", "cpu1", "cpu2", "cpu10"] {
        assert!(pos(&format!("{c}/scaling_max_freq=5000000")) < pos(&format!("{c}/scaling_min_freq=5000000")), "{c}");
        // Governor before the frequencies, the preference after the governor.
        assert!(pos(&format!("{c}/scaling_governor=performance")) < pos(&format!("{c}/scaling_max_freq=5000000")));
        assert!(pos(&format!("{c}/scaling_governor=performance")) < pos(&format!("{c}/energy_performance_preference=performance")));
    }
    // Turbo on comes first.
    assert_eq!(w[0], "boost=1");
    assert_eq!(core(&r, 0), want(5_000_000, 5_000_000, "performance", "performance"));
    // Lowering again: the minimum first (never above the new maximum on the way).
    let v = bench(&r).json("SetCpuClockPolicy", &("balanced", 0u32, 0u32, "", "", true, false));
    let w = strs(&v["writes"]);
    let pos = |s: &str| w.iter().position(|x| x == s).unwrap();
    assert!(pos("cpu0/scaling_min_freq=400000") < pos("cpu0/scaling_max_freq=5000000"));
    // Turbo off comes last.
    let r = amd("cpu-order-off", 5_000_000);
    laptop(&r, false);
    let w = strs(&bench(&r).json("ApplyCpuPowerPlan", &("power-saver",))["writes"]);
    assert_eq!(w.last().unwrap(), "boost=0");
}

#[test]
fn plans_fit_intel_hybrid_and_acpi_cpufreq_processors() {
    // Intel hybrid (active intel_pstate): keeps hw_min so idle P/E cores never burn TDP/boost headroom; no_turbo is inverted.
    let r = temp_root("cpu-intel");
    cpu_tree(&r, "intel_pstate", AMD_GOVS, EPPS, &[(0, 5_400_000), (1, 3_800_000)], 5_400_000);
    r.write(INTEL_NO_TURBO, "1\n");
    bench(&r).json("ApplyCpuPowerPlan", &("max-performance",));
    assert_eq!(core(&r, 0), want(400_000, 5_400_000, "performance", "performance"));
    assert_eq!(core(&r, 1), want(400_000, 3_800_000, "performance", "performance"));
    assert_eq!(r.read(INTEL_NO_TURBO), "0");
    laptop(&r, false);
    bench(&r).json("ApplyCpuPowerPlan", &("power-saver",));
    assert_eq!(core(&r, 0), want(400_000, 3_780_000, "powersave", "power"));
    assert_eq!(r.read(INTEL_NO_TURBO), "1");
    // acpi-cpufreq: no energy preference; the dynamic governor is schedutil (its powersave would pin
    // the lowest clock), and legacy acpi-cpufreq keeps a modest floor (30%/50%/100%).
    let r = temp_root("cpu-acpi");
    cpu_tree(&r, "acpi-cpufreq", ACPI_GOVS, "", &[(0, 3_400_000), (1, 3_400_000)], 3_400_000);
    r.write(CPUFREQ_BOOST, "1\n");
    for (plan, min, gov) in [("power-saver", 400_000, "schedutil"), ("balanced", 1_020_000, "schedutil"),
        ("performance", 1_700_000, "performance"), ("max-performance", 3_400_000, "performance")]
    {
        let v = bench(&r).json("ApplyCpuPowerPlan", &(plan,));
        assert_eq!(core(&r, 1), want(min, 3_400_000, gov, ""), "{plan}");
        assert_eq!(v["applied"]["epp"], Value::Null);
    }
    assert!(!r.path(&f(0, "energy_performance_preference")).exists());
}

#[test]
fn plans_skip_a_locked_clock_and_the_users_own_policy() {
    let r = bios_locked("cpu-plan-locked");
    for plan in PLANS {
        let v = bench(&r).json("ApplyCpuPowerPlan", &(*plan,));
        assert_eq!((&v["skipped"], &v["reason"]), (&json!(true), &json!("no_cpufreq")));
    }
    assert!(!r.path(CPU_FILE).exists());
    let r = amd("cpu-plan-custom", 5_000_000);
    r.write(CPU_FILE, r#"{"mode": "custom", "max_cap_mhz": 3000, "follow_power_plan": false}"#);
    let before = core(&r, 0);
    for plan in PLANS {
        let v = bench(&r).json("ApplyCpuPowerPlan", &(*plan,));
        assert_eq!((&v["skipped"], &v["reason"]), (&json!(true), &json!("custom_override_active")));
    }
    assert_eq!(core(&r, 0), before);
    assert_eq!(r.read(CPUFREQ_BOOST), "1\n");
}

// ---- SetCpuClockPolicy ----

#[test]
fn a_custom_policy_is_written_kept_and_protected_from_plans() {
    let r = amd("cpu-custom", 5_000_000);
    let b = bench(&r);
    let v = b.json("SetCpuClockPolicy", &("custom", 1200u32, 3000u32, "performance", "performance", false, true));
    assert_eq!(b.auth.asked.lock().unwrap()[0], (CLOCK_POLICY_ACTION.to_string(), true));
    for n in [0, 1, 2, 10] {
        assert_eq!(core(&r, n), want(1_200_000, 3_000_000, "performance", "performance"));
    }
    assert_eq!(r.read(CPUFREQ_BOOST), "0");
    assert_eq!((&v["persisted"], &v["follow_power_plan"]), (&json!(true), &json!(false)));
    let kept: Value = serde_json::from_str(&r.read(CPU_FILE)).unwrap();
    assert_eq!(kept, json!({
        "mode": "custom", "min_floor_mhz": 1200, "max_cap_mhz": 3000, "governor": "performance",
        "epp": "performance", "turbo_on": false, "follow_power_plan": false, "persist": true,
    }));
    // Its own boot unit, separate from the card's: works without an NVIDIA card.
    let unit = r.read(CPU_UNIT);
    for line in ["ConditionPathExists=/sys/devices/system/cpu/cpu0/cpufreq", "ConditionACPower=true",
        "ExecStart=/usr/libexec/nfua/nfua-helperd --cpu-boot-apply", "WantedBy=multi-user.target"] {
        assert!(unit.contains(&format!("\n{line}\n")), "{line}");
    }
    assert!(!unit.contains("nvidia"));
    assert!(!r.path(CLOCK_UNIT).exists());
    let calls = b.json("GetCpuClockInfo", &());
    assert_eq!((&calls["boot_persisted"], &calls["mode"]), (&json!(true), &json!("custom")));
    // The plans leave it alone.
    let v = b.json("ApplyCpuPowerPlan", &("max-performance",));
    assert_eq!(v["reason"], "custom_override_active");
    assert_eq!(core(&r, 0), want(1_200_000, 3_000_000, "performance", "performance"));
    // Zero = the processor's own range; empty governor / preference = leave as they are.
    b.json("SetCpuClockPolicy", &("custom", 0u32, 0u32, "", "", true, true));
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "performance", "performance"));
    assert_eq!(r.read(CPUFREQ_BOOST), "1");
    // A plan mode follows the plans again; without persist the unit goes.
    let v = b.json("SetCpuClockPolicy", &("balanced", 0u32, 0u32, "", "", true, false));
    assert_eq!((&v["persisted"], &v["follow_power_plan"]), (&json!(false), &json!(true)));
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    assert!(!r.path(CPU_UNIT).exists());
    assert!(b.json("ApplyCpuPowerPlan", &("performance",))["skipped"].is_null());
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "performance", "performance"));
    // A unit of that name that is not this helper's is left alone.
    r.write(CPU_UNIT, "[Service]\nExecStart=/usr/bin/true\n");
    assert_eq!(b.json("SetCpuClockPolicy", &("balanced", 0u32, 0u32, "", "", true, true))["persisted"], false);
    assert_eq!(r.read(CPU_UNIT), "[Service]\nExecStart=/usr/bin/true\n");
}

#[test]
fn bad_cpu_values_never_change_the_processor() {
    let r = amd("cpu-range", 5_000_000);
    let b = bench(&r);
    // Syntactically invalid mode / inverted bounds are rejected before Polkit without touching sysfs.
    for (mode, lo, hi, gov, epp) in [
        ("turbo", 0u32, 0u32, "", ""),
        ("", 0, 0, "", ""),
        ("custom", 3000, 2000, "", ""),
    ] {
        assert_eq!(b.error("SetCpuClockPolicy", &(mode, lo, hi, gov, epp, true, true)), "Invalid", "{mode} {lo} {hi}");
    }
    assert!(b.auth.asked.lock().unwrap().is_empty());
    // Hardware-dependent checks run post-auth and never write sysfs or files on invalid values.
    let cases: [(&str, u32, u32, &str, &str); 6] = [
        ("custom", 399, 0, "", ""),
        ("custom", 0, 5001, "", ""),
        ("custom", u32::MAX, 0, "", ""),
        ("custom", 0, 0, "schedutil", ""),
        ("custom", 0, 0, "", "bogus"),
        ("balanced", 0, 9000, "", ""),
    ];
    for (mode, lo, hi, gov, epp) in cases {
        assert_eq!(b.error("SetCpuClockPolicy", &(mode, lo, hi, gov, epp, true, true)), "Invalid", "{mode} {lo} {hi} {gov} {epp}");
    }
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    assert!(!r.path(CPU_FILE).exists() && !r.path(CPU_UNIT).exists());
    // A preference on a driver without any.
    let r2 = temp_root("cpu-range-acpi");
    cpu_tree(&r2, "acpi-cpufreq", ACPI_GOVS, "", &[(0, 3_400_000)], 3_400_000);
    assert_eq!(bench(&r2).error("SetCpuClockPolicy", &("custom", 0u32, 0u32, "", "power", true, false)), "Invalid");
    // A clock fixed in the firmware: refused with a clear reason.
    let r3 = bios_locked("cpu-range-locked");
    let b3 = bench(&r3);
    assert_eq!(b3.error("SetCpuClockPolicy", &("balanced", 0u32, 0u32, "", "", true, true)), "Invalid");
    let err = gpu(&r3).cpu_check("balanced", 0, 0, "", "", true).unwrap_err();
    assert!(err.to_string().contains("locked in BIOS/firmware"), "{err}");
    assert!(!r3.path(CPU_FILE).exists());
    // Refused callers change nothing.
    for (answer, gate, kind) in refusals() {
        let b = Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), no_tool())), answer, gate);
        assert_eq!(b.error("SetCpuClockPolicy", &("custom", 1200u32, 3000u32, "", "", true, true)), kind);
        assert_eq!(b.error("ApplyCpuPowerPlan", &("balanced",)), kind);
    }
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    assert!(!r.path(CPU_FILE).exists() && !r.path(CPU_UNIT).exists());
}

// ---- --cpu-boot-apply ----

#[test]
fn the_cpu_boot_job_sets_the_kept_policy_or_the_snappy_default() {
    let said = Mutex::new(Vec::<String>::new());
    let say = |t: &str| said.lock().unwrap().push(t.to_string());
    let last = || said.lock().unwrap().last().cloned().unwrap_or_default();
    // Nothing chosen yet, AC power: balanced.
    let r = amd("cpu-boot", 5_000_000);
    laptop(&r, true);
    assert_eq!(cpu_boot_apply(r.config(), no_tool(), &say), 0);
    assert_eq!(core(&r, 0), want(1_750_000, 5_000_000, "powersave", "balance_performance"));
    assert!(last().contains("balanced"), "{}", last());
    // The kept plan or custom policy; values the processor no longer offers are left out.
    for (file, expect) in [
        (r#"{"mode": "max-performance"}"#, want(400_000, 5_000_000, "performance", "performance")),
        (r#"{"mode": "custom", "min_floor_mhz": 1200, "max_cap_mhz": 3000, "governor": "performance", "follow_power_plan": false}"#,
            want(1_200_000, 3_000_000, "performance", "balance_performance")),
        (r#"{"mode": "custom", "min_floor_mhz": 99999, "max_cap_mhz": 99999, "governor": "schedutil", "epp": "nope"}"#,
            want(400_000, 5_000_000, "powersave", "balance_performance")),
    ] {
        let r = amd("cpu-boot-kept", 5_000_000);
        r.write(CPU_FILE, file);
        assert_eq!(cpu_boot_apply(r.config(), no_tool(), &say), 0, "{file}");
        assert_eq!(core(&r, 0), expect, "{file}");
    }
    // Stored policy with persist == false is skipped on boot (falls back to boot_default: balanced).
    let r = amd("cpu-boot-nopersist", 5_000_000);
    r.write(CPU_FILE, r#"{"mode": "custom", "min_floor_mhz": 1200, "max_cap_mhz": 3000, "governor": "performance", "persist": false}"#);
    assert_eq!(cpu_boot_apply(r.config(), no_tool(), &say), 0);
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    // On battery: nothing at all.
    let r = amd("cpu-boot-battery", 5_000_000);
    laptop(&r, false);
    assert_eq!(cpu_boot_apply(r.config(), no_tool(), &say), 0);
    assert_eq!(core(&r, 0), want(400_000, 5_000_000, "powersave", "balance_performance"));
    assert!(last().contains("on battery"));
    // A clock fixed in the firmware: one line, exit 0.
    let r = bios_locked("cpu-boot-locked");
    assert_eq!(cpu_boot_apply(r.config(), no_tool(), &say), 0);
    assert!(last().contains("locked in firmware/BIOS"));
    assert!(!r.path(CPU_FILE).exists());
    // A refused clock is the only failure (here: the kernel file is missing).
    let r = amd("cpu-boot-refused", 5_000_000);
    std::fs::remove_file(r.path(&f(1, "scaling_min_freq"))).unwrap();
    assert_eq!(cpu_boot_apply(r.config(), no_tool(), &say), 1);
    assert!(last().contains("not set"));
    assert!(!r.path(&f(1, "scaling_min_freq")).exists());
}
