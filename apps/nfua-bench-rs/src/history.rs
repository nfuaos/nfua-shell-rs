//! Local benchmark history & before/after Elo delta comparison (`~/.local/share/nfua/bench/history.json`).

use crate::scoring;
use crate::settings::DATA_APP;
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_RUNS: usize = 100;

pub fn path() -> PathBuf {
    paths::app_dir(paths::XdgKind::Data, DATA_APP)
        .unwrap_or_else(|_| paths::xdg_base(paths::XdgKind::Data).join("nfua").join(DATA_APP))
        .join("history.json")
}

fn is_valid_run(v: &Value) -> bool {
    v.as_object()
        .map(|m| m.contains_key("total_elo") || m.contains_key("total_points"))
        .unwrap_or(false)
}

fn is_elo_run(v: &Value) -> bool {
    let Some(m) = v.as_object() else {
        return false;
    };
    if m.contains_key("total_elo") {
        return true;
    }
    if let Some(ver) = m.get("index_version").and_then(Value::as_str) {
        if ver.starts_with("NFUA-IDX v3") {
            return true;
        }
    }
    m.get("total_points")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        <= 4500
}

pub fn load() -> Vec<Value> {
    let p = path();
    let Ok(raw_text) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw_text) else {
        return Vec::new();
    };
    if let Some(arr) = val.get("runs").and_then(Value::as_array) {
        return arr.iter().filter(|r| is_valid_run(r)).cloned().collect();
    }
    if let Some(arr) = val.as_array() {
        return arr.iter().filter(|r| is_valid_run(r)).cloned().collect();
    }
    Vec::new()
}

fn write_runs(runs: &[Value]) -> Result<(), String> {
    let p = path();
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut doc = Map::new();
    doc.insert("format".into(), json!(1));
    doc.insert("runs".into(), Value::Array(runs.to_vec()));
    let mut text = serde_json::to_string_pretty(&Value::Object(doc)).map_err(|e| e.to_string())?;
    text.push('\n');
    let tmp = PathBuf::from(format!("{}.tmp.{}", p.display(), std::process::id()));
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

fn gen_run_id() -> String {
    let mut bytes = [0u8; 5];
    // SAFETY: `getrandom` fills 5 random bytes.
    let rc = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if rc != bytes.len() as isize {
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes = (t as u64).to_le_bytes()[..5].try_into().unwrap();
    }
    let mut out = String::with_capacity(10);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn format_local_iso(ts: i64) -> String {
    let t = ts as libc::time_t;
    // SAFETY: `localtime_r` writes into local `tm`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t, &mut tm).is_null() {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
    }
    format!("{ts}")
}

pub fn save_run(result: &Value) -> Result<Value, String> {
    let mut entry = result.as_object().cloned().unwrap_or_default();
    if !entry.contains_key("id") {
        entry.insert("id".into(), json!(gen_run_id()));
    }
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let ts = entry
        .get("timestamp")
        .and_then(Value::as_i64)
        .unwrap_or(now_ts);
    entry.entry("timestamp").or_insert_with(|| json!(ts));
    entry
        .entry("iso_time")
        .or_insert_with(|| json!(format_local_iso(ts)));

    let entry_val = Value::Object(entry);
    let mut runs = load();
    runs.push(entry_val.clone());
    if runs.len() > MAX_RUNS {
        let drop_n = runs.len() - MAX_RUNS;
        runs.drain(0..drop_n);
    }
    write_runs(&runs)?;
    Ok(entry_val)
}

pub fn update_run(run_id: &str, updates: &Map<String, Value>) -> Option<Value> {
    if run_id.is_empty() {
        return None;
    }
    let mut runs = load();
    let mut updated = None;
    for r in runs.iter_mut().rev() {
        if r.get("id").and_then(Value::as_str) == Some(run_id) {
            if let Some(obj) = r.as_object_mut() {
                for (k, v) in updates {
                    obj.insert(k.clone(), v.clone());
                }
                updated = Some(Value::Object(obj.clone()));
            }
            break;
        }
    }
    if updated.is_some() {
        let _ = write_runs(&runs);
    }
    updated
}

pub fn clear() -> Result<(), String> {
    write_runs(&[])
}

pub fn latest() -> Option<Value> {
    load().pop()
}

pub fn find_run(run_id: &str) -> Option<Value> {
    load()
        .into_iter()
        .rev()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(run_id))
}

pub fn run_elo(r: &Value) -> i64 {
    r.get("total_elo")
        .or_else(|| r.get("total_points"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

fn cat_elo(row: &Map<String, Value>) -> i64 {
    row.get("elo")
        .or_else(|| row.get("points"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

pub fn is_compatible(current: &Value, baseline: &Value) -> bool {
    if !current.is_object() || !baseline.is_object() {
        return false;
    }
    if is_elo_run(current) != is_elo_run(baseline) {
        return false;
    }
    let cq = current
        .get("quick")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bq = baseline
        .get("quick")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    cq == bq
}

pub fn compare_runs(current: &Value, baseline: &Value) -> Option<Value> {
    if !is_compatible(current, baseline) {
        return None;
    }
    let cur_elo = run_elo(current);
    let base_elo = run_elo(baseline);
    let diff = cur_elo - base_elo;

    let empty = Map::new();
    let cur_c = current
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let base_c = baseline
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let cur_specs = current.get("specs").and_then(Value::as_object);
    let base_specs = baseline.get("specs").and_then(Value::as_object);

    let mut cats = Map::new();
    let mut weighted_log_sum = 0.0f64;
    let mut weight_sum = 0.0f64;
    let mut all_raw = true;

    for (k, cur_val) in cur_c {
        let cur_row = cur_val.as_object().unwrap_or(&empty);
        let base_row = base_c.get(k).and_then(Value::as_object).unwrap_or(&empty);
        let cs = cat_elo(cur_row);
        let bs = cat_elo(base_row);
        let cd = cs - bs;
        let cur_raw = scoring::channel_raw_metric(k, cur_row, cur_specs);
        let base_raw = scoring::channel_raw_metric(k, base_row, base_specs);

        let (cp, raw_ratio) = match (cur_raw, base_raw) {
            (Some(cr), Some(br)) if cr > 0.0 && br > 0.0 => {
                let ratio = cr / br;
                let w = scoring::channel_weight(k);
                if w > 0.0 {
                    weighted_log_sum += w * ratio.ln();
                    weight_sum += w;
                }
                ((ratio - 1.0) * 100.0, Some(scoring::round_dec(ratio, 4)))
            }
            _ => {
                all_raw = false;
                (scoring::elo_delta_pct(cd as f64, Some(k)), None)
            }
        };

        let slope = scoring::channel_params(k).map(|_| scoring::round_dec(scoring::channel_elo_per_doubling(k), 2));
        cats.insert(
            k.clone(),
            json!({
                "delta_elo": cd,
                "delta_points": cd,
                "delta_pct": scoring::round_dec(cp, 1),
                "delta_text": scoring::format_elo_delta(cd as f64, Some(k), Some(cp)),
                "elo_per_doubling": slope,
                "raw_ratio": raw_ratio,
            }),
        );
    }

    let pct = if all_raw && weight_sum > 0.0 && cats.len() == scoring::CATEGORY_ORDER.len() {
        ((weighted_log_sum / weight_sum).exp() - 1.0) * 100.0
    } else {
        scoring::elo_delta_pct(diff as f64, None)
    };

    let cur_bh = current
        .get("build_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_bh = baseline
        .get("build_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cur_cc = current
        .get("compiler")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_cc = baseline
        .get("compiler")
        .and_then(Value::as_str)
        .unwrap_or("");

    let build_mismatch = !cur_bh.is_empty() && !base_bh.is_empty() && cur_bh != base_bh;
    let compiler_mismatch = !cur_cc.is_empty() && !base_cc.is_empty() && cur_cc != base_cc;
    let mut notes: Vec<String> = Vec::new();
    if build_mismatch {
        notes.push(format!(
            "native binary build_hash changed ({} vs {})",
            &base_bh[..base_bh.len().min(8)],
            &cur_bh[..cur_bh.len().min(8)]
        ));
    }
    if compiler_mismatch {
        notes.push(format!("compiler changed ({base_cc} vs {cur_cc})"));
    }

    Some(json!({
        "current_id": current.get("id").cloned().unwrap_or(Value::Null),
        "baseline_id": baseline.get("id").cloned().unwrap_or(Value::Null),
        "baseline_time": baseline.get("iso_time").and_then(Value::as_str).unwrap_or(""),
        "quick": current.get("quick").and_then(Value::as_bool).unwrap_or(false),
        "delta_elo": diff,
        "delta_points": diff,
        "delta_pct": scoring::round_dec(pct, 1),
        "delta_text": scoring::format_elo_delta(diff as f64, None, Some(pct)),
        "build_mismatch": build_mismatch,
        "compiler_mismatch": compiler_mismatch,
        "notes": notes,
        "categories": Value::Object(cats),
    }))
}

pub fn compare_latest(run_id: Option<&str>) -> Option<Value> {
    let runs = load();
    if runs.len() < 2 {
        return None;
    }
    let (cur, preceding) = if let Some(rid) = run_id {
        let target_idx = runs
            .iter()
            .rposition(|r| r.get("id").and_then(Value::as_str) == Some(rid))?;
        if target_idx == 0 {
            return None;
        }
        (&runs[target_idx], &runs[..target_idx])
    } else {
        (&runs[runs.len() - 1], &runs[..runs.len() - 1])
    };
    for prev in preceding.iter().rev() {
        if is_compatible(cur, prev) {
            return compare_runs(cur, prev);
        }
    }
    None
}
