//! Benchmark runner orchestrating all 6 NFUA-IDX v3.0 stages, background CPU check,
//! build_hash, and compiler metadata.

use crate::settings::{INDEX_VERSION, SEASON};
use crate::sha256::Sha256;
use crate::{bench_core, graphics, scoring, sysinfo};
use nfua_common_rs::{i18n, paths};
use serde_json::{json, Map, Value};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub fn resolve_mount_dir(mount_path: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(mp) = mount_path {
        let expanded = if let Ok(s) = mp.to_str().ok_or(()) {
            if let Some(rest) = s.strip_prefix("~/") {
                paths::home_dir().join(rest)
            } else if s == "~" {
                paths::home_dir()
            } else {
                mp.to_path_buf()
            }
        } else {
            mp.to_path_buf()
        };
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("/"))
                .join(expanded)
        };
        if !sysinfo::is_writable_dir(&abs) {
            return Err(format!(
                "Benchmark target directory is not writable: {}",
                abs.display()
            ));
        }
        return Ok(abs);
    }
    let cache = paths::ensure_app_dir(paths::XdgKind::Cache, "bench")
        .map_err(|e| format!("Could not create cache dir: {e}"))?;
    Ok(cache)
}

fn read_proc_stat_cpu() -> Option<(u64, u64)> {
    let raw = fs::read_to_string(sysinfo::sysroot_path("/proc/stat")).ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("cpu ") {
            let vals: Vec<u64> = rest
                .split_whitespace()
                .take(8)
                .filter_map(|x| x.parse::<u64>().ok())
                .collect();
            if vals.len() >= 4 {
                let total: u64 = vals.iter().sum();
                let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
                return Some((total, idle));
            }
        }
    }
    None
}

pub fn measure_background_cpu(quick: bool) -> Option<f64> {
    if quick {
        return None;
    }
    let (t1, i1) = read_proc_stat_cpu()?;
    thread::sleep(Duration::from_millis(130));
    let (t2, i2) = read_proc_stat_cpu()?;
    let dt_total = t2.saturating_sub(t1);
    let dt_idle = i2.saturating_sub(i1);
    if dt_total == 0 {
        return None;
    }
    let busy = ((1.0 - (dt_idle as f64 / dt_total as f64)) * 100.0).clamp(0.0, 100.0);
    Some((busy * 10.0).round() / 10.0)
}

pub fn load_warning_for(bg_pct: Option<f64>) -> Option<String> {
    let pct = bg_pct?;
    if pct > 15.0 {
        Some(format!(
            "High background CPU load ({pct:.1}%) detected — close heavy apps for best accuracy."
        ))
    } else {
        None
    }
}

pub fn compiler_version() -> String {
    format!("rustc (nfua-bench-rs {})", crate::settings::VERSION)
}

/// Public SHA-256 digest of the running benchmark binary + INDEX_VERSION.
pub fn build_hash() -> String {
    let mut h = Sha256::new();
    if let Ok(exe) = env::current_exe() {
        if let Ok(mut f) = File::open(&exe) {
            let mut buf = [0u8; 65536];
            while let Ok(n) = f.read(&mut buf) {
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
        }
    }
    h.update(INDEX_VERSION.as_bytes());
    h.finalize_hex()
}

pub fn run_all<F>(
    quick: bool,
    mount_path: Option<&Path>,
    cancel: &Arc<AtomicBool>,
    mut progress_cb: F,
) -> Result<Value, String>
where
    F: FnMut(usize, usize, &str, &str),
{
    let mount_dir = resolve_mount_dir(mount_path)?;
    let bg_pct = measure_background_cpu(quick);
    let t0 = Instant::now();

    let mut raw = Map::new();

    progress_cb(1, 6, "cpu_single", i18n::tr("CPU Single-Core"));
    let cpu_s = bench_core::run_cpu_single(quick, cancel);
    let s_mops = cpu_s.get("mops").and_then(Value::as_f64).unwrap_or(0.0);
    raw.insert("cpu_single".into(), Value::Object(cpu_s));
    if cancel.load(Ordering::Relaxed) {
        return Err(i18n::tr("Cancelled").into());
    }

    progress_cb(2, 6, "cpu_multi", i18n::tr("CPU Multi-Core"));
    let cpu_m = bench_core::run_cpu_multi(quick, s_mops, cancel);
    raw.insert("cpu_multi".into(), Value::Object(cpu_m));
    if cancel.load(Ordering::Relaxed) {
        return Err(i18n::tr("Cancelled").into());
    }

    progress_cb(3, 6, "memory", i18n::tr("Memory (RAM)"));
    let mem = bench_core::run_memory(quick, cancel);
    raw.insert("memory".into(), Value::Object(mem));
    if cancel.load(Ordering::Relaxed) {
        return Err(i18n::tr("Cancelled").into());
    }

    progress_cb(4, 6, "storage", i18n::tr("Primary Storage"));
    let st = bench_core::run_storage(quick, &mount_dir, cancel)?;
    raw.insert("storage".into(), Value::Object(st));
    if cancel.load(Ordering::Relaxed) {
        return Err(i18n::tr("Cancelled").into());
    }

    progress_cb(5, 6, "graphics_3d", i18n::tr("GPU"));
    let g3d = graphics::run_graphics_3d(quick);
    let gl_renderer = g3d
        .get("renderer")
        .and_then(Value::as_str)
        .map(String::from);
    raw.insert("graphics_3d".into(), Value::Object(g3d));
    if cancel.load(Ordering::Relaxed) {
        return Err(i18n::tr("Cancelled").into());
    }

    progress_cb(6, 6, "desktop_media", i18n::tr("Desktop & Media"));
    let dm = graphics::run_desktop_media(quick);
    raw.insert("desktop_media".into(), Value::Object(dm));
    if cancel.load(Ordering::Relaxed) {
        return Err(i18n::tr("Cancelled").into());
    }

    let specs = sysinfo::collect(Some(&mount_dir), gl_renderer.as_deref());
    let scored = scoring::evaluate(&raw, Some(&specs), None);
    let elapsed_s = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;

    let mut out = Map::new();
    out.insert("index_version".into(), json!(INDEX_VERSION));
    out.insert("season".into(), json!(SEASON));
    out.insert("quick".into(), json!(quick));
    out.insert("elapsed_s".into(), json!(elapsed_s));
    out.insert("background_cpu_pct".into(), json!(bg_pct));
    out.insert("load_warning".into(), json!(load_warning_for(bg_pct)));
    out.insert("build_hash".into(), json!(build_hash()));
    out.insert("compiler".into(), json!(compiler_version()));
    out.insert("specs".into(), Value::Object(specs));
    for (k, v) in scored {
        out.insert(k, v);
    }
    Ok(Value::Object(out))
}
