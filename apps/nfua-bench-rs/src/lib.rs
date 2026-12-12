//! NFUA Performance Index (`nfua-bench`, NFUA-IDX v3.0) — 1:1 native Rust drop-in rewrite.

mod assets;
mod bench_core;
mod benchmarks;
mod card;
mod graphics;
mod history;
mod privacy;
mod proof_card;
mod safety;
mod scoring;
mod settings;
mod sha256;
mod sysinfo;
mod textinput;
mod ui;
mod upload;

use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};
use std::env;
use std::path::Path;
use std::process;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use settings::{APP, INDEX_VERSION, SEASON, VERSION};

const HELP_TEXT: &str = "\
NFUA Performance Index (`nfua-bench`, NFUA-IDX v3.0).

    nfua-bench                               open the window
    nfua-bench --run --json [--quick] [--mount PATH] [--no-save]
                                             run all 6 benchmarks headlessly and print JSON
    nfua-bench --compare [--json]            compare latest run vs previous run in history
    nfua-bench --export-card OUT.png [--run-id ID]
                                             export privacy-safe 1200x675 PNG Flex Card
    nfua-bench --export-proof-card OUT.png [--run-id ID] [--json]
                                             export privacy-safe 1600x900 lossless PNG Proof Card
    nfua-bench --export-json OUT.json [--run-id ID]
                                             export sanitized leaderboard JSON (zero network)
    nfua-bench --status | --get KEY | --set KEY=VALUE | --keys [--json]
    nfua-bench --quit | --version | --help";

fn dump(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
    );
}

fn fail(text: &str, rc: i32, as_json: bool) -> i32 {
    if as_json {
        dump(&json!({"error": text, "ok": false}));
    } else {
        eprintln!("{APP}: {text}");
    }
    rc
}

fn opt(args: &[String], name: &str, as_json: bool) -> Result<Option<String>, i32> {
    if let Some(i) = args.iter().position(|a| a == name) {
        if i + 1 >= args.len() || args[i + 1].starts_with('-') {
            return Err(fail(&format!("{name} needs a value"), 2, as_json));
        }
        return Ok(Some(args[i + 1].clone()));
    }
    Ok(None)
}

fn unknown_flag<'a>(
    args: &'a [String],
    allowed_flags: &[&str],
    allowed_opts: &[&str],
) -> Option<&'a str> {
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if allowed_opts.contains(&a.as_str()) {
            skip_next = true;
            continue;
        }
        if allowed_flags.contains(&a.as_str()) {
            continue;
        }
        return Some(a.as_str());
    }
    None
}

fn stopped_state() -> Map<String, Value> {
    let runs = history::load();
    let latest = runs.last();
    let score = latest.map(history::run_elo);
    let tier = latest.and_then(|r| r.get("tier")).cloned().unwrap_or(Value::Null);
    let wp = latest
        .and_then(|r| r.get("world_percentile"))
        .cloned()
        .unwrap_or(Value::Null);

    let snap = theme::current_theme();
    let setting = settings::load_theme();
    let eff_mode = match setting.as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => snap.mode(ThemeTarget::Apps).as_str(),
    };

    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    st.insert("index_version".into(), json!(INDEX_VERSION));
    st.insert("season".into(), json!(SEASON));
    st.insert("history_count".into(), json!(runs.len()));
    st.insert("latest_score".into(), json!(score));
    st.insert("latest_tier".into(), tier);
    st.insert("world_percentile".into(), wp);
    st.insert("theme_mode".into(), json!(eff_mode));
    st.insert("theme_setting".into(), json!(setting));
    st.insert(
        "theme_source".into(),
        json!(if setting == "follow" { "shell" } else { "app" }),
    );
    st.insert("theme_has_light".into(), json!(true));
    st.insert("accent".into(), json!(snap.accent));
    st
}

fn run_main(args: &[String]) -> i32 {
    i18n::reload_active_locale();
    let as_json = args.iter().any(|a| a == "--json");

    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        return 0;
    }
    if matches!(args.first().map(String::as_str), Some("--version")) {
        println!("{APP} {VERSION} ({INDEX_VERSION})");
        return 0;
    }

    let sock = ipc::socket_path(APP, false);
    if let Some(first) = args.first().map(String::as_str) {
        if cli::HOOKS.contains(&first) {
            if matches!(first, "--set" | "--do") {
                if let Some(why) = safety::gate() {
                    dump(&json!({"done": false, "why": why}));
                    return cli::REFUSED;
                }
            }
            let kt = settings::keys();
            let cfg_path = settings::path();
            let mut out = std::io::stdout();
            let mut err = std::io::stderr();
            if let Some(rc) = cli::run_hooks(
                args,
                APP,
                &kt,
                Some(&sock),
                &cfg_path,
                true,
                stopped_state,
                || ipc::lock_pid(APP),
                &mut out,
                &mut err,
            ) {
                return rc;
            }
        }
    }

    if args.iter().any(|a| a == "--run") {
        if !as_json {
            return fail("--run requires --json", 2, false);
        }
        if let Some(bad) = unknown_flag(args, &["--run", "--json", "--quick", "--no-save"], &["--mount"]) {
            return fail(&format!("unknown argument {bad}"), 2, true);
        }
        let quick = args.iter().any(|a| a == "--quick");
        let no_save = args.iter().any(|a| a == "--no-save");
        let mount_path = match opt(args, "--mount", true) {
            Ok(v) => v,
            Err(rc) => return rc,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let res = match benchmarks::run_all(
            quick,
            mount_path.as_deref().map(Path::new),
            &cancel,
            |_, _, _, _| {},
        ) {
            Ok(r) => r,
            Err(e) => return fail(&e, 1, true),
        };
        let out_val = if !no_save && safety::can_save_history(&history::path()) {
            match history::save_run(&res) {
                Ok(saved) => saved,
                Err(e) => return fail(&e, 1, true),
            }
        } else {
            res
        };
        dump(&out_val);
        return 0;
    }

    if args.iter().any(|a| a == "--compare") {
        if let Some(bad) = unknown_flag(args, &["--compare", "--json"], &[]) {
            return fail(&format!("unknown argument {bad}"), 2, as_json);
        }
        match history::compare_latest(None) {
            None => {
                let runs = history::load();
                let reason = if runs.len() >= 2 {
                    "no_compatible_baseline"
                } else {
                    "insufficient_runs"
                };
                if as_json {
                    dump(&json!({"comparable": false, "runs": runs.len(), "reason": reason}));
                } else if runs.len() >= 2 {
                    println!(
                        "{}",
                        i18n::tr("Quick vs Full runs cannot be compared.")
                    );
                } else {
                    println!("{}", i18n::tr("Need at least 2 runs in history to compare."));
                }
                return 1;
            }
            Some(delta) => {
                if as_json {
                    dump(&delta);
                } else {
                    let notes: Vec<&str> = delta
                        .get("notes")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let note = if notes.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", notes.join("; "))
                    };
                    println!(
                        "Compare vs {}: {}{note}",
                        delta.get("baseline_time").and_then(Value::as_str).unwrap_or(""),
                        delta.get("delta_text").and_then(Value::as_str).unwrap_or(""),
                    );
                }
                return 0;
            }
        }
    }

    if args.iter().any(|a| a == "--export-card") {
        if let Some(bad) = unknown_flag(args, &[], &["--export-card", "--run-id"]) {
            return fail(&format!("unknown argument {bad}"), 2, false);
        }
        let out_path = match opt(args, "--export-card", false) {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--export-card needs an output path", 2, false),
            Err(rc) => return rc,
        };
        let run_id = match opt(args, "--run-id", false) {
            Ok(v) => v,
            Err(rc) => return rc,
        };
        let run = match run_id.as_deref() {
            Some(id) => history::find_run(id),
            None => history::latest(),
        };
        let Some(run) = run else {
            return fail(
                i18n::tr("no benchmark run available to export (run --run --json first)"),
                1,
                false,
            );
        };
        let delta = history::compare_latest(run_id.as_deref());
        if let Err(e) = card::save_png(&run, Path::new(&out_path), delta.as_ref(), &[]) {
            return fail(&e, 1, false);
        }
        println!("{out_path}");
        return 0;
    }

    if args.iter().any(|a| a == "--export-proof-card") {
        if let Some(bad) = unknown_flag(args, &["--json"], &["--export-proof-card", "--run-id"]) {
            return fail(&format!("unknown argument {bad}"), 2, as_json);
        }
        let out_path = match opt(args, "--export-proof-card", as_json) {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--export-proof-card needs an output path", 2, as_json),
            Err(rc) => return rc,
        };
        let run_id = match opt(args, "--run-id", as_json) {
            Ok(v) => v,
            Err(rc) => return rc,
        };
        let run = match run_id.as_deref() {
            Some(id) => history::find_run(id),
            None => history::latest(),
        };
        let data = proof_card::collect_proof_data(run.as_ref(), &[]);
        match proof_card::save_proof_png(&data, Path::new(&out_path), &[]) {
            Ok(saved) => {
                if as_json {
                    let avg_ms = if data.cold_launches.is_empty() {
                        0.0
                    } else {
                        data.cold_launches.iter().map(|c| c.ms).sum::<f64>()
                            / data.cold_launches.len() as f64
                    };
                    dump(&json!({
                        "ok": true,
                        "path": saved.display().to_string(),
                        "width": proof_card::PROOF_W,
                        "height": proof_card::PROOF_H,
                        "grade": data.grade.as_str(),
                        "score": data.score,
                        "avg_cold_launch_ms": (avg_ms * 100.0).round() / 100.0,
                        "compositor_off": data.compositor_off,
                        "cpu": data.cpu,
                        "gpu": data.gpu,
                        "ram": data.ram,
                        "display": data.display,
                    }));
                } else {
                    println!("{}", saved.display());
                }
                return 0;
            }
            Err(e) => return fail(&e, 1, as_json),
        }
    }

    if args.iter().any(|a| a == "--export-json") {
        if let Some(bad) = unknown_flag(args, &[], &["--export-json", "--run-id"]) {
            return fail(&format!("unknown argument {bad}"), 2, false);
        }
        let out_path = match opt(args, "--export-json", false) {
            Ok(Some(p)) => p,
            Ok(None) => return fail("--export-json needs an output path", 2, false),
            Err(rc) => return rc,
        };
        let run_id = match opt(args, "--run-id", false) {
            Ok(v) => v,
            Err(rc) => return rc,
        };
        let run = match run_id.as_deref() {
            Some(id) => history::find_run(id),
            None => history::latest(),
        };
        let Some(run) = run else {
            return fail(
                i18n::tr("no benchmark run available to export (run --run --json first)"),
                1,
                false,
            );
        };
        match privacy::save_export_json(&run, Path::new(&out_path), &[]) {
            Ok(saved) => {
                println!("{}", saved.display());
                return 0;
            }
            Err(e) => return fail(&e, 1, false),
        }
    }

    if matches!(args.first().map(String::as_str), Some("--quit")) {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        return 0;
    }

    let quick_ui = args.iter().any(|a| a == "--quick");
    if let Some(bad) = unknown_flag(args, &["--quick"], &[]) {
        return fail(&format!("unknown argument {bad} (see --help)"), 2, as_json);
    }

    match ipc::ask(&sock, "SHOW", Duration::from_secs(5)) {
        AskResult::Reply(r) if !r.is_empty() => return 0,
        AskResult::NoReply => {
            return fail(&format!("the open {APP} window does not answer"), 1, false);
        }
        _ => {}
    }

    ui::run_gui(quick_ui)
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    process::exit(run_main(&args));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let p = env::temp_dir().join(format!(
            "nfua-rust-lab-bench-test-{tag}-{}-{}",
            process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn test_sha256_vectors() {
        assert_eq!(
            sha256::sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_tiers_and_log_bell_elo_parity() {
        assert_eq!(scoring::category_label("graphics_3d"), "GPU");
        let names: Vec<&str> = scoring::TIER_DEFS.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            vec![
                "Potato PC",
                "Wooden PC",
                "Toaster",
                "Office PC",
                "Gaming PC",
                "Esports PC",
                "Supercomputer"
            ]
        );
        assert_eq!(scoring::tier_for(999), "Potato PC");
        assert_eq!(scoring::tier_for(1000), "Wooden PC");
        assert_eq!(scoring::tier_for(1500), "Toaster");
        assert_eq!(scoring::tier_for(1900), "Office PC");
        assert_eq!(scoring::tier_for(2300), "Gaming PC");
        assert_eq!(scoring::tier_for(2650), "Esports PC");
        assert_eq!(scoring::tier_for(3000), "Supercomputer");

        assert_eq!(
            scoring::format_elo_delta(65.0, None, None),
            "+65 ELO (+11.9%)"
        );

        // Desktop & Media: zero free bonus for VA-API
        let dm_hw = scoring::score_desktop_media(
            json!({"fps_1080p_eq": 876.0, "vaapi_available": true, "hw_decode": "NVDEC / VA-API Bridge"})
                .as_object()
                .unwrap(),
        );
        let dm_sw = scoring::score_desktop_media(
            json!({"fps_1080p_eq": 876.0, "vaapi_available": false, "hw_decode": "Software Decode Only"})
                .as_object()
                .unwrap(),
        );
        assert_eq!(dm_hw["elo"], dm_sw["elo"]);

        // Software GL capped <= 850 ELO
        let sw_gpu = scoring::score_graphics_3d(
            json!({"gl_available": true, "software_renderer": true, "fps": 90.0, "mpix_s": 500.0, "renderer": "llvmpipe"})
                .as_object()
                .unwrap(),
        );
        assert!(sw_gpu["elo"].as_i64().unwrap() <= 850);

        // 2026 OC Flagship anchors at 3,000 ELO
        let raw_flag = json!({
            "cpu_single": {"mops": 12000.0},
            "cpu_multi": {"threads": 32, "mops": 205000.0, "throttle_pct": 0.0},
            "memory": {"bandwidth_gb_s": 140.0, "latency_ns": 42.0},
            "graphics_3d": {"gl_available": true, "software_renderer": false, "fps": 800.0, "mpix_s": scoring::ANCHOR_3D_MPIX_S},
            "storage": {
                "seq_read_mb_s": 14500.0, "seq_write_mb_s": 13000.0,
                "qd1_rand_read_iops": 100000.0, "qd1_rand_write_iops": 85000.0,
                "qd32_rand_read_iops": 450000.0, "qd32_rand_write_iops": 350000.0,
                "direct_io": true
            },
            "desktop_media": {"fps_1080p_eq": 1600.0, "vaapi_available": true, "hw_decode": "NVDEC / VA-API Bridge"}
        });
        let specs = json!({"ram_gb": 64});
        let flagship = scoring::evaluate(raw_flag.as_object().unwrap(), specs.as_object(), None);
        assert_eq!(flagship["categories"]["cpu_single"]["elo"], 3000);
        assert_eq!(flagship["categories"]["cpu_multi"]["elo"], 3000);
        assert_eq!(flagship["categories"]["graphics_3d"]["elo"], 3000);
        assert_eq!(flagship["categories"]["desktop_media"]["elo"], 3000);
        assert!(flagship["categories"]["storage"]["elo"].as_i64().unwrap() >= 2850);
    }

    #[test]
    fn test_memory_elo_and_storage_direct_clamp() {
        // 28 GB/s @ 70 ns @ 32 GB anchors at 2,100 ELO
        let med = scoring::score_memory(
            json!({"bandwidth_gb_s": 28.0, "latency_ns": 70.0}).as_object().unwrap(),
            Some(32.0),
        );
        assert_eq!(med["elo"], 2100);

        // Latency clamps at 30.0 ns
        let l20 = scoring::score_memory(
            json!({"bandwidth_gb_s": 62.5, "latency_ns": 20.0}).as_object().unwrap(),
            Some(32.0),
        );
        let l30 = scoring::score_memory(
            json!({"bandwidth_gb_s": 62.5, "latency_ns": 30.0}).as_object().unwrap(),
            Some(32.0),
        );
        assert_eq!(l20["elo"], l30["elo"]);

        // Monotonic across 16/32/64/128 GB
        let sample = json!({"bandwidth_gb_s": 62.5, "latency_ns": 58.0});
        let e16 = scoring::score_memory(sample.as_object().unwrap(), Some(16.0))["elo"].as_i64().unwrap();
        let e32 = scoring::score_memory(sample.as_object().unwrap(), Some(32.0))["elo"].as_i64().unwrap();
        let e64 = scoring::score_memory(sample.as_object().unwrap(), Some(64.0))["elo"].as_i64().unwrap();
        let e128 = scoring::score_memory(sample.as_object().unwrap(), Some(128.0))["elo"].as_i64().unwrap();
        assert!(e128 > e64 && e64 > e32 && e32 > e16);

        // Buffered O_DIRECT spoof clamp stays < 2100
        let spoof = scoring::score_storage(
            json!({
                "seq_read_mb_s": 18000.0, "seq_write_mb_s": 18000.0,
                "qd1_rand_read_iops": 2_000_000.0, "qd32_rand_read_iops": 5_000_000.0,
                "direct_io": false
            })
            .as_object()
            .unwrap(),
        );
        assert!(spoof["elo"].as_i64().unwrap() < 2100);
    }

    #[test]
    fn test_world_percentile_and_flex_tags() {
        assert_eq!(scoring::world_percentile(3200), 1);
        assert_eq!(scoring::world_percentile(600), 99);
        assert!(
            scoring::world_percentile(2800) < scoring::world_percentile(2200)
                && scoring::world_percentile(2200) < scoring::world_percentile(1500)
        );

        let high = json!({
            "cpu_single": {"elo": 2500, "raw": {}},
            "cpu_multi": {"elo": 2500, "raw": {"threads": 16}},
            "memory": {"elo": 2500, "raw": {}},
            "graphics_3d": {"elo": 3050, "raw": {}},
            "storage": {"elo": 2700, "direct_io": true, "raw": {}},
            "desktop_media": {"elo": 2500, "raw": {}}
        });
        let tags: HashSet<String> = scoring::compute_flex_tags(
            high.as_object().unwrap(),
            json!({"ram_gb": 64}).as_object(),
        )
        .into_iter()
        .filter_map(|v| v.get("label").and_then(Value::as_str).map(String::from))
        .collect();
        for expected in [
            "RAM Millionaire",
            "Sold a Kidney",
            "Zero Load Screens",
            "Core Hoarder",
        ] {
            assert!(tags.contains(expected), "missing {expected} in {tags:?}");
        }

        let low = json!({
            "cpu_single": {"elo": 2650, "raw": {}},
            "cpu_multi": {"elo": 2650, "raw": {"threads": 4}},
            "memory": {"elo": 2100, "raw": {}},
            "graphics_3d": {"elo": 900, "raw": {}},
            "storage": {"elo": 1200, "direct_io": true, "raw": {}},
            "desktop_media": {"elo": 2200, "raw": {}}
        });
        let tags_low: HashSet<String> = scoring::compute_flex_tags(
            low.as_object().unwrap(),
            json!({"ram_gb": 8}).as_object(),
        )
        .into_iter()
        .filter_map(|v| v.get("label").and_then(Value::as_str).map(String::from))
        .collect();
        for expected in [
            "Swap Survivor",
            "CPU Carrying the Team",
            "Coffee Break Drive",
            "Bottleneck Alert",
        ] {
            assert!(tags_low.contains(expected), "missing {expected} in {tags_low:?}");
        }
    }

    #[test]
    fn test_privacy_redaction_and_share_url() {
        let dirty = json!({
            "cpu": "Ryzen 9 5950X SecretGamer99 (AMD Pro CPU)",
            "gpu": "RTX 4070 Ti 0000:03:00.0 on my-private-rig (203.0.113.42 ::1 2001:db8:: ::ffff:203.0.113.42)",
            "ram": "64 GB RAM",
            "ram_gb": 64,
            "storage": "NVMe SSD at /mnt/private-vault/games /opt/vault/disk SN:ZX99887766",
            "display": "3840x2160 @ 160 Hz",
            "os": "NFUA OS"
        });
        let clean = privacy::sanitize_specs(
            dirty.as_object().unwrap(),
            &["SecretGamer99", "my-private-rig", "ram", "amd", "cpu"],
        );
        let joined = serde_json::to_string(&clean).unwrap();
        for secret in [
            "SecretGamer99",
            "my-private-rig",
            "/mnt/private-vault/games",
            "/opt/vault/disk",
            "203.0.113.42",
            "0000:03:00.0",
            "::1",
            "2001:db8::",
            "::ffff:203.0.113.42",
            "ZX99887766",
        ] {
            assert!(!joined.contains(secret), "leaked {secret} in {joined}");
        }
        assert!(clean["ram"].as_str().unwrap().contains("64 GB RAM"));

        assert_eq!(
            upload::sanitize_share_url(Some("HTTPS://nfuaos.org/leaderboard?rig=1")),
            "https://nfuaos.org/leaderboard?rig=1"
        );
        for bad in [
            "",
            "http://nfuaos.org/leaderboard?rig=1",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://",
            "https:///path",
            "https://:443/path",
            "https://[invalid",
            "https://nfuaos.org/with space",
            "https://nfuaos.org/with\nnewline",
        ] {
            assert_eq!(upload::sanitize_share_url(Some(bad)), "", "should reject {bad:?}");
        }
    }

    #[test]
    fn test_compare_raw_metric_and_quick_vs_full_refusal() {
        let base_raw = json!({
            "cpu_single": {"mops": 5000.0},
            "cpu_multi": {"threads": 8, "mops": 40000.0, "throttle_pct": 0.0},
            "memory": {"bandwidth_gb_s": 40.0, "latency_ns": 70.0},
            "graphics_3d": {"gl_available": true, "software_renderer": false, "fps": 200.0, "mpix_s": 300.0},
            "storage": {"seq_read_mb_s": 3000.0, "seq_write_mb_s": 2500.0, "qd1_rand_read_iops": 40000.0, "direct_io": true},
            "desktop_media": {"fps_1080p_eq": 800.0}
        });
        let mut double_gpu = base_raw.clone();
        double_gpu["graphics_3d"] = json!({"gl_available": true, "software_renderer": false, "fps": 400.0, "mpix_s": 600.0});
        let specs = json!({"ram_gb": 32});
        let mut r_base = scoring::evaluate(base_raw.as_object().unwrap(), specs.as_object(), None);
        r_base.insert("id".into(), json!("r_base"));
        r_base.insert("quick".into(), json!(false));
        r_base.insert("build_hash".into(), json!("aaa"));
        r_base.insert("compiler".into(), json!("rustc 1"));

        let mut r_2x = scoring::evaluate(double_gpu.as_object().unwrap(), specs.as_object(), None);
        r_2x.insert("id".into(), json!("r_2x"));
        r_2x.insert("quick".into(), json!(false));
        r_2x.insert("build_hash".into(), json!("bbb"));
        r_2x.insert("compiler".into(), json!("rustc 2"));

        let cmp = history::compare_runs(&Value::Object(r_2x.clone()), &Value::Object(r_base.clone())).unwrap();
        assert_eq!(cmp["categories"]["graphics_3d"]["delta_pct"], 100.0);
        assert_eq!(cmp["build_mismatch"], true);
        assert_eq!(cmp["compiler_mismatch"], true);

        let mut r_quick = r_2x;
        r_quick.insert("quick".into(), json!(true));
        assert!(history::compare_runs(&Value::Object(r_quick), &Value::Object(r_base)).is_none());
    }

    #[test]
    fn test_safety_gate_and_pid_fail_closed() {
        let mut env_m = HashMap::new();
        env_m.insert("ANTIGRAVITY_TEST".into(), "1".into());
        assert!(safety::gate_env(&env_m).is_some());
        assert!(!safety::can_save_history_env(
            &safety::real_home().join(".local/share/nfua/bench/history.json"),
            &env_m
        ));
        assert!(safety::can_save_history_env(
            Path::new("/tmp/sandbox-bench-test/history.json"),
            &env_m
        ));
        assert!(safety::gate_pid(0).is_some());
        assert!(safety::gate_pid(99_999_999).is_some());
    }

    #[test]
    fn test_share_url_multibyte_and_garbage_never_panics() {
        // A multi-byte char straddling byte 8 used to panic in `s[..8]`.
        for bad in ["https:/ж.example", "httpsж://x", "ґґґґґ", "https://", "€€€€€€€€€", ""] {
            assert_eq!(upload::sanitize_share_url(Some(bad)), "", "{bad:?}");
        }
        assert_eq!(
            upload::sanitize_share_url(Some("HTTPS://nfuaos.org/т")),
            "https://nfuaos.org/т"
        );
    }

    #[test]
    fn test_history_corrupt_files_load_empty() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = temp_dir("hist-chaos");
        let prev = env::var("XDG_DATA_HOME").ok();
        env::set_var("XDG_DATA_HOME", tmp.join("data"));
        let p = history::path();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let cases: [&[u8]; 7] = [
            b"",
            b"{",
            b"\xff\xfe\x00garbage",
            b"null",
            b"{\"runs\": 7}",
            b"{\"runs\": [1, \"x\", null, []]}",
            b"[{\"total_elo\": \"not a number\", \"id\": 5}]",
        ];
        for raw in cases {
            std::fs::write(&p, raw).unwrap();
            let runs = history::load();
            assert!(runs.len() <= 1, "{raw:?}");
            assert!(history::compare_latest(None).is_none());
            assert!(history::compare_latest(Some("missing")).is_none());
        }
        // A directory where the file should be: still no panic.
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir_all(&p).unwrap();
        assert!(history::load().is_empty());
        match prev {
            Some(v) => env::set_var("XDG_DATA_HOME", v),
            None => env::remove_var("XDG_DATA_HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_card_png_never_follows_planted_temp_symlink() {
        let tmp = temp_dir("card-symlink");
        let victim = tmp.join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let out = tmp.join("card.png");
        let planted = tmp.join(format!("card.png.tmp.{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        let res = json!({"total_elo": 1500, "categories": {}});
        card::save_png(&res, &out, None, &[]).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));
        assert!(!planted.exists() && std::fs::symlink_metadata(&planted).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_quick_bench_flex_card_and_mock_upload() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = temp_dir("e2e");
        let prev: Vec<(&str, Option<String>)> = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "NFUA_AUTOMATION",
            "ANTIGRAVITY_AGENT",
        ]
        .iter()
        .map(|&k| (k, env::var(k).ok()))
        .collect();

        env::set_var("HOME", &tmp);
        env::set_var("XDG_CONFIG_HOME", tmp.join("cfg"));
        env::set_var("XDG_DATA_HOME", tmp.join("data"));
        env::set_var("XDG_CACHE_HOME", tmp.join("cache"));
        env::set_var("XDG_STATE_HOME", tmp.join("state"));
        let mount = tmp.join("mount");
        std::fs::create_dir_all(&mount).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let res = benchmarks::run_all(true, Some(&mount), &cancel, |_, _, _, _| {}).unwrap();
        assert_eq!(res["index_version"], "NFUA-IDX v3.0");
        assert_eq!(res["season"], "Season 2026");
        assert!(res["total_elo"].as_i64().unwrap() > 0);
        assert_eq!(res["total_elo"], res["total_points"]);
        assert_eq!(res["build_hash"].as_str().unwrap().len(), 64);
        assert_eq!(res["categories"]["memory"]["raw"]["lat_mb"], 32);

        // Ensure zero leftover temp files in mount dir
        let leftovers: Vec<_> = std::fs::read_dir(&mount)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".nfua-bench-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        // Render 1200x675 Flex Card PNG with zero tEXt/iTXt chunks
        let out_png = tmp.join("card.png");
        card::save_png(&res, &out_png, None, &[]).unwrap();
        let png_raw = std::fs::read(&out_png).unwrap();
        assert_eq!(&png_raw[..8], b"\x89PNG\r\n\x1a\n");
        let w = u32::from_be_bytes(png_raw[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(png_raw[20..24].try_into().unwrap());
        assert_eq!((w, h), (1200, 675));
        assert!(!png_raw.windows(4).any(|w| w == b"tEXt" || w == b"iTXt"));

        // Export sanitized JSON
        let out_json = tmp.join("export.json");
        privacy::save_export_json(&res, &out_json, &[]).unwrap();
        let exp: Value = serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
        assert_eq!(exp["index_version"], "NFUA-IDX v3.0");
        assert_eq!(exp["categories"].as_object().unwrap().len(), 6);

        // Mock HTTP leaderboard upload test (using local TcpListener)
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_th = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 16384];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let resp = if req.starts_with("POST /api/leaderboard/nonce") {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true,\"nonce\":\"srv-nonce-42\"}"
                    } else {
                        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true,\"top_pct\":12,\"share_url\":\"https://nfuaos.org/leaderboard?rig=test1\"}"
                    };
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let mut full_mock = res.clone();
        full_mock["quick"] = json!(false);
        let saved = history::save_run(&full_mock).unwrap();
        let payload = upload::build_submit_payload(&saved, "Tester99", Some("desktop"), "abc", None, &[]).unwrap();
        assert_eq!(payload["handle"], "Tester99");
        assert_eq!(payload["index_version"], "3.0");
        assert_eq!(payload["season"], "2026");

        // Temporarily clear automation markers for the local loopback upload call
        let saved_auto: Vec<(String, String)> = env::vars()
            .filter(|(k, _)| safety::is_marker_key(k))
            .collect();
        for (k, _) in &saved_auto {
            env::remove_var(k);
        }
        let up = upload::submit(
            &saved,
            "Tester99",
            Some("desktop"),
            &format!("http://127.0.0.1:{port}"),
            5,
            None,
            &[],
        )
        .unwrap();
        for (k, v) in saved_auto {
            env::set_var(k, v);
        }
        let _ = server_th.join();
        assert_eq!(up["ok"], true);
        assert_eq!(up["top_pct"], 12);
        assert_eq!(up["share_url"], "https://nfuaos.org/leaderboard?rig=test1");

        // Restore env & cleanup temp dir
        for (k, v) in prev {
            match v {
                Some(val) => env::set_var(k, val),
                None => env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_vm_detection_sysroot() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = temp_dir("vm");
        let dmi = tmp.join("sys/class/dmi/id");
        std::fs::create_dir_all(&dmi).unwrap();
        std::fs::write(dmi.join("sys_vendor"), "QEMU\n").unwrap();
        std::fs::write(dmi.join("product_name"), "Standard PC (Q35)\n").unwrap();

        let old = env::var("NFUA_SYSROOT").ok();
        env::set_var("NFUA_SYSROOT", &tmp);
        let (is_vm, virt) = sysinfo::detect_virtualization();
        let ff = sysinfo::detect_form_factor(is_vm);
        match old {
            Some(v) => env::set_var("NFUA_SYSROOT", v),
            None => env::remove_var("NFUA_SYSROOT"),
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(is_vm);
        assert_eq!(virt, "qemu");
        assert_eq!(ff, "VM");
        assert_eq!(
            sysinfo::gpu_model(Some("NVIDIA GeForce RTX 4060 Laptop GPU/PCIe/SSE2")),
            "NVIDIA GeForce RTX 4060 Laptop GPU"
        );
    }

    #[test]
    fn test_cli_flags_errors_and_hooks() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = temp_dir("cli");
        let prev: Vec<(&str, Option<String>)> = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
        ]
        .iter()
        .map(|&k| (k, env::var(k).ok()))
        .collect();

        env::set_var("HOME", &tmp);
        env::set_var("XDG_CONFIG_HOME", tmp.join("cfg"));
        env::set_var("XDG_DATA_HOME", tmp.join("data"));
        env::set_var("XDG_CACHE_HOME", tmp.join("cache"));
        env::set_var("XDG_STATE_HOME", tmp.join("state"));
        env::set_var("XDG_RUNTIME_DIR", tmp.join("run"));
        std::fs::create_dir_all(tmp.join("run")).unwrap();

        assert_eq!(run_main(&["--version".into()]), 0);
        assert_eq!(run_main(&["--help".into()]), 0);
        assert_eq!(run_main(&["--status".into()]), 0);
        assert_eq!(run_main(&["--keys".into(), "--json".into()]), 0);
        assert_eq!(run_main(&["--run".into()]), 2);
        assert_eq!(
            run_main(&["--run".into(), "--json".into(), "--bogus".into()]),
            2
        );
        assert_eq!(run_main(&["--export-card".into(), "--quick".into()]), 2);
        assert_eq!(run_main(&["--export-proof-card".into(), "--quick".into()]), 2);
        assert_eq!(run_main(&["--compare".into(), "--json".into()]), 1);
        assert_eq!(
            run_main(&["--export-card".into(), tmp.join("x.png").to_string_lossy().into()]),
            1
        );

        let proof_out = tmp.join("cli-proof.png");
        assert_eq!(
            run_main(&[
                "--export-proof-card".into(),
                proof_out.to_string_lossy().into(),
                "--json".into(),
            ]),
            0
        );
        let proof_bytes = std::fs::read(&proof_out).unwrap();
        assert_eq!(&proof_bytes[..8], b"\x89PNG\r\n\x1a\n");
        let pw = u32::from_be_bytes(proof_bytes[16..20].try_into().unwrap());
        let ph = u32::from_be_bytes(proof_bytes[20..24].try_into().unwrap());
        assert_eq!((pw, ph), (1600, 900));

        let st = stopped_state();
        assert_eq!(st["index_version"], "NFUA-IDX v3.0");
        assert_eq!(st["season"], "Season 2026");
        assert_eq!(st["visible"], false);

        for (k, v) in prev {
            match v {
                Some(val) => env::set_var(k, val),
                None => env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_storage_refuses_symlink_and_nonexistent_dir() {
        let tmp = temp_dir("sym");
        let secret = tmp.join("victim.txt");
        std::fs::write(&secret, "DO-NOT-OVERWRITE").unwrap();
        let link = tmp.join("planted-link");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        assert!(bench_core::run_storage(true, &link, &cancel).is_err());
        assert!(bench_core::run_storage(true, &tmp.join("does-not-exist"), &cancel).is_err());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "DO-NOT-OVERWRITE");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_bench_i18n_uk_and_en_render_and_cards() {
        let _g = ENV_LOCK.lock().unwrap();
        let prev = i18n::current_locale();
        struct Reset(&'static str);
        impl Drop for Reset {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(self.0);
            }
        }
        let _reset = Reset(prev);

        let _ = i18n::set_active_locale("en");
        assert_eq!(i18n::tr(settings::DISPLAY_NAME), "NFUA Performance Index");
        assert_eq!(i18n::tr("Benchmark"), "Benchmark");

        let _ = i18n::set_active_locale("uk");
        assert_eq!(i18n::tr(settings::DISPLAY_NAME), "Індекс швидкодії NFUA");
        assert_eq!(i18n::tr("History & Compare"), "Історія та порівняння");
        assert_eq!(i18n::tr("Tiers & Guide"), "Рівні та довідник");

        // Render UI at minimum viewport size (1000x640 logical = 2000x1280 at 2x)
        // plus Flex Card + Proof Card in Ukrainian to verify zero panics and zero bounds issues.
        let sample_res = json!({
            "total_elo": 2680,
            "tier": "Esports PC",
            "world_percentile": 8,
            "specs": {
                "cpu": "Ryzen 9 5950X",
                "gpu": "RTX 4070 Ti",
                "ram": "64 GB RAM",
                "storage": "NVMe SSD",
                "display": "3840x2160 @ 160 Hz",
                "os": "NFUA OS"
            },
            "categories": {
                "cpu_single": {"elo": 2500, "summary": "5100 MOPS"},
                "cpu_multi": {"elo": 2700, "summary": "98000 MOPS"},
                "memory": {"elo": 2600, "summary": "62 GB/s"},
                "graphics_3d": {"elo": 2850, "summary": "950 MPix/s"},
                "storage": {"elo": 2700, "summary": "7200 MB/s"},
                "desktop_media": {"elo": 2550, "summary": "1100 fps"}
            },
            "flex_tags": [
                {"id": "ram-millionaire", "label": "RAM Millionaire", "tone": "flex"},
                {"id": "dedicated-breaker", "label": "Dedicated Breaker", "tone": "flex"}
            ],
            "weakest": {
                "balanced": true,
                "label": "Balanced System",
                "tip": "All 6 hardware channels are closely matched within a tight Elo band."
            }
        });
        let flex_pm = card::render_pixmap(&sample_res, None, &[]).expect("uk flex card");
        assert_eq!((flex_pm.width(), flex_pm.height()), (card::CARD_W, card::CARD_H));

        let proof_data = proof_card::collect_proof_data(Some(&sample_res), &[]);
        let proof_pm = proof_card::render_proof_pixmap(&proof_data, &[]).expect("uk proof card");
        assert_eq!((proof_pm.width(), proof_pm.height()), (proof_card::PROOF_W, proof_card::PROOF_H));
    }
}
