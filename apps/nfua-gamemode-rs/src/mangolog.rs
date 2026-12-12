//! MangoHud frame-time log parser, statistics, Welch's t-test with Holm-Bonferroni
//! adjustment, labels, typed results, and guided comparison (1:1 port of `mangolog.py`).

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::sys;

pub const BUILTIN: &[&str] = &["normal", "game"];
pub const RESERVED: &[&str] = &["hidden", "auto"];
pub const MAX_LABEL: usize = 40;
pub const FIELDS: &[&str] = &["avg_fps", "low1_fps", "low01_fps", "worst_ms", "stutters"];
pub const MIN_RUNS: usize = 5;
pub const ALPHA: f64 = 0.05;

fn higher_better(field: &str) -> bool {
    matches!(field, "avg_fps" | "low1_fps" | "low01_fps")
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub fn read_frames(path: &Path) -> Vec<f64> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&raw);
    let mut out = Vec::new();
    let mut col: Option<usize> = None;
    for line in text.lines() {
        let cells: Vec<&str> = line.split(',').map(str::trim).collect();
        if col.is_none() {
            if cells.first() == Some(&"fps") {
                if let Some(pos) = cells.iter().position(|&c| c == "frametime") {
                    col = Some(pos);
                }
            }
            continue;
        }
        if let Some(c) = col {
            if let Some(val_s) = cells.get(c) {
                if let Ok(v) = val_s.parse::<f64>() {
                    if v.is_finite() && v > 0.0 {
                        out.push(v);
                    }
                }
            }
        }
    }
    out
}

pub fn stats(frames: &[f64]) -> Option<Map<String, Value>> {
    if frames.len() < 10 {
        return None;
    }
    let total_ms: f64 = frames.iter().sum();
    if total_ms <= 0.0 {
        return None;
    }
    let mut s = frames.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();

    let low = |share: f64| -> f64 {
        let k = ((n as f64 * share).round() as usize).max(1).min(n);
        let worst = &s[n - k..];
        let sum: f64 = worst.iter().sum();
        1000.0 * (worst.len() as f64) / sum
    };

    let med = if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    };
    let mean = total_ms / (n as f64);
    let var = s.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / (n as f64);
    let stdev = var.sqrt();
    let stutters = s.iter().filter(|&&v| v > 2.0 * med).count();

    let mut m = Map::new();
    m.insert("frames".into(), json!(n));
    m.insert("seconds".into(), json!(round1(total_ms / 1000.0)));
    m.insert("avg_fps".into(), json!(round1((n as f64) * 1000.0 / total_ms)));
    m.insert("low1_fps".into(), json!(round1(low(0.01))));
    m.insert("low01_fps".into(), json!(round1(low(0.001))));
    m.insert("median_ms".into(), json!(round2(med)));
    m.insert("worst_ms".into(), json!(round1(s[n - 1])));
    m.insert("stdev_ms".into(), json!(round2(stdev)));
    m.insert("stutters".into(), json!(stutters));
    Some(m)
}

type NameTime = (usize, (i32, i32, i32, i32, i32, i32));
type FieldStats<'a> = HashMap<&'a str, (Option<f64>, Option<f64>, usize)>;

/// Find `YYYY-MM-DD_HH-MM-SS` inside `name`, returning `(byte_start, (y, m, d, hh, mm, ss))`.
fn find_name_time(name: &str) -> Option<NameTime> {
    let bytes = name.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    for i in 0..=bytes.len() - 19 {
        let sub = &bytes[i..i + 19];
        if sub[4] == b'-'
            && sub[7] == b'-'
            && sub[10] == b'_'
            && sub[13] == b'-'
            && sub[16] == b'-'
            && sub[0..4].iter().all(u8::is_ascii_digit)
            && sub[5..7].iter().all(u8::is_ascii_digit)
            && sub[8..10].iter().all(u8::is_ascii_digit)
            && sub[11..13].iter().all(u8::is_ascii_digit)
            && sub[14..16].iter().all(u8::is_ascii_digit)
            && sub[17..19].iter().all(u8::is_ascii_digit)
        {
            let s = &name[i..i + 19];
            let y = s[0..4].parse().ok()?;
            let mo = s[5..7].parse().ok()?;
            let d = s[8..10].parse().ok()?;
            let hh = s[11..13].parse().ok()?;
            let mm = s[14..16].parse().ok()?;
            let ss = s[17..19].parse().ok()?;
            return Some((i, (y, mo, d, hh, mm, ss)));
        }
    }
    None
}

pub fn start_time(path: &Path) -> f64 {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if let Some((_, (y, mo, d, hh, mm, ss))) = find_name_time(fname) {
        if let Some(t) = sys::mktime_local(y, mo, d, hh, mm, ss) {
            return t;
        }
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn game_of(name: &str) -> String {
    if let Some((pos, _)) = find_name_time(name) {
        let trimmed = name[..pos].trim_end_matches('_');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if stem.is_empty() {
        "unknown".to_string()
    } else {
        stem.to_string()
    }
}

pub fn clean_label(label: Option<&str>) -> Option<String> {
    let raw = label?;
    let collapsed: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_LABEL)
        .collect();
    if collapsed.is_empty() {
        return None;
    }
    let lower = collapsed.to_ascii_lowercase();
    if RESERVED.contains(&lower.as_str()) {
        return None;
    }
    if lower == "normal" {
        return Some("normal".into());
    }
    if lower == "game" || lower == "game mode" {
        return Some("game".into());
    }
    Some(collapsed)
}

#[allow(dead_code)]
pub fn label_title(label: &str) -> &str {
    match label {
        "normal" => "Normal",
        "game" => "Game Mode",
        other => other,
    }
}

fn read_json_default(path: &Path, default: Value) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(default)
}

pub fn runs<F>(folder: &Path, mode_between: F) -> Vec<Value>
where
    F: Fn(f64, f64) -> String,
{
    let labels_val = read_json_default(&folder.join("labels.json"), json!({}));
    let labels_map = labels_val.as_object();
    let mut out: Vec<Value> = Vec::new();

    if let Ok(rd) = fs::read_dir(folder) {
        for entry in rd.flatten() {
            let name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(_) => continue,
            };
            if !name.ends_with(".csv") || name.ends_with("_summary.csv") {
                continue;
            }
            if labels_map
                .and_then(|m| m.get(&name))
                .and_then(Value::as_str)
                == Some("hidden")
            {
                continue;
            }
            let path = folder.join(&name);
            let Some(mut s) = stats(&read_frames(&path)) else {
                continue;
            };
            let t = start_time(&path);
            let dur = s.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
            let (t0, t1) = if find_name_time(&name).is_some() {
                let a = t + (dur * 0.25).min(1.0);
                (a, a.max(t + dur))
            } else {
                ((t - dur).max(0.0), t)
            };
            let auto_mode = mode_between(t0, t1);
            if auto_mode == "mixed" {
                continue;
            }
            let lab = clean_label(labels_map.and_then(|m| m.get(&name)).and_then(Value::as_str));
            let mode = match lab.as_deref() {
                Some(l) if BUILTIN.contains(&l) => l.to_string(),
                _ => auto_mode.clone(),
            };
            let label = lab.clone().unwrap_or(auto_mode);
            s.insert("id".into(), json!(name));
            s.insert("t".into(), json!(t));
            s.insert("mode".into(), json!(mode));
            s.insert("label".into(), json!(label));
            s.insert("auto".into(), json!(lab.is_none()));
            s.insert("source".into(), json!("log"));
            s.insert("game".into(), json!(game_of(&name)));
            s.insert("path".into(), json!(path.to_string_lossy().to_string()));
            out.push(Value::Object(s));
        }
    }

    if let Some(arr) = read_json_default(&folder.join("manual.json"), json!([])).as_array() {
        for r in arr {
            let Some(id) = r.get("id").and_then(Value::as_str) else {
                continue;
            };
            let t = r.get("t").and_then(Value::as_f64).unwrap_or(0.0);
            let mode = r.get("mode").and_then(Value::as_str).unwrap_or("normal");
            let label = clean_label(r.get("label").and_then(Value::as_str))
                .unwrap_or_else(|| mode.to_string());
            let note = r.get("note").and_then(Value::as_str).unwrap_or("");
            let game = r
                .get("game")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or(if !note.is_empty() { Some(note) } else { None })
                .unwrap_or("typed");
            out.push(json!({
                "id": id,
                "t": t,
                "mode": mode,
                "label": label,
                "auto": false,
                "source": "typed",
                "avg_fps": r.get("avg_fps").cloned().unwrap_or(Value::Null),
                "low1_fps": r.get("low1_fps").cloned().unwrap_or(Value::Null),
                "low01_fps": Value::Null,
                "frames": Value::Null,
                "seconds": Value::Null,
                "worst_ms": Value::Null,
                "stutters": Value::Null,
                "game": game,
                "note": note,
                "path": Value::Null,
            }));
        }
    }

    out.sort_by(|a, b| {
        let ta = a.get("t").and_then(Value::as_f64).unwrap_or(0.0);
        let tb = b.get("t").and_then(Value::as_f64).unwrap_or(0.0);
        tb.total_cmp(&ta)
    });
    out
}

fn betacf(a: f64, b: f64, x: f64) -> f64 {
    let eps = 3e-14;
    let fpmin = 1e-300;
    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < fpmin {
        d = fpmin;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=200 {
        let mf = m as f64;
        let m2 = 2.0 * mf;
        let aa = mf * (b - mf) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < fpmin {
            d = fpmin;
        }
        c = 1.0 + aa / c;
        if c.abs() < fpmin {
            c = fpmin;
        }
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + mf) * (qab + mf) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        if d.abs() < fpmin {
            d = fpmin;
        }
        c = 1.0 + aa / c;
        if c.abs() < fpmin {
            c = fpmin;
        }
        d = 1.0 / d;
        let delta = d * c;
        h *= delta;
        if (delta - 1.0).abs() < eps {
            break;
        }
    }
    h
}

fn betainc(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let bt = (sys::c_lgamma(a + b) - sys::c_lgamma(a) - sys::c_lgamma(b)
        + a * x.ln()
        + b * (1.0 - x).ln())
    .exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        bt * betacf(a, b, x) / a
    } else {
        1.0 - bt * betacf(b, a, 1.0 - x) / b
    }
}

pub fn t_pvalue(t_stat: f64, df: f64) -> f64 {
    if df <= 0.0 {
        return 1.0;
    }
    let x = df / (df + t_stat * t_stat);
    betainc(df / 2.0, 0.5, x).clamp(0.0, 1.0)
}

#[allow(dead_code)]
pub fn t_crit(alpha: f64, df: f64) -> f64 {
    let mut lo = 0.0;
    let mut hi = 1.0;
    while t_pvalue(hi, df) > alpha && hi < 1e9 {
        hi *= 2.0;
    }
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if t_pvalue(mid, df) > alpha {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    hi
}

fn welch_test(
    mg: Option<f64>,
    mn: Option<f64>,
    sg: Option<f64>,
    sn: Option<f64>,
    ng: usize,
    nn: usize,
) -> Option<(f64, f64, f64)> {
    let (mg, mn, sg, sn) = (mg?, mn?, sg?, sn?);
    if ng < MIN_RUNS || nn < MIN_RUNS {
        return None;
    }
    let diff = mg - mn;
    let vg = sg * sg / (ng as f64);
    let vn = sn * sn / (nn as f64);
    let se2 = vg + vn;
    if se2 <= 0.0 {
        return Some((diff, if diff == 0.0 { 1.0 } else { 0.0 }, (ng + nn - 2) as f64));
    }
    let denom = (vg * vg / ((ng - 1) as f64)) + (vn * vn / ((nn - 1) as f64));
    let df = if denom > 0.0 {
        se2 * se2 / denom
    } else {
        (ng + nn - 2) as f64
    };
    let t_stat = diff.abs() / se2.sqrt();
    Some((diff, t_pvalue(t_stat, df), df))
}

pub fn compare(run_list: &[Value], game: Option<&str>, a: &str, b: &str) -> Value {
    let a = clean_label(Some(a)).unwrap_or_else(|| "normal".into());
    let b = clean_label(Some(b)).unwrap_or_else(|| "game".into());
    let filtered: Vec<&Value> = run_list
        .iter()
        .filter(|r| match game {
            Some(g) => r.get("game").and_then(Value::as_str) == Some(g),
            None => true,
        })
        .collect();

    let mut by: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    by.insert(b.clone(), Vec::new());
    by.insert(a.clone(), Vec::new());
    for r in filtered {
        if r.get("mixed").and_then(Value::as_bool).unwrap_or(false)
            || r.get("mode").and_then(Value::as_str) == Some("mixed")
        {
            continue;
        }
        let lab = r
            .get("label")
            .and_then(Value::as_str)
            .or_else(|| r.get("mode").and_then(Value::as_str))
            .unwrap_or("");
        if let Some(v) = by.get_mut(lab) {
            v.push(r);
        }
    }

    let mut counts = Map::new();
    let mut spread = Map::new();
    let mut n_map = Map::new();
    let mut groups = Map::new();
    let mut raw: HashMap<String, FieldStats<'_>> = HashMap::new();

    for (k, rs) in &by {
        counts.insert(k.clone(), json!(rs.len()));
        let mut g = Map::new();
        let mut sp = Map::new();
        let mut nm = Map::new();
        let mut rm = HashMap::new();
        for &f in FIELDS {
            let vals: Vec<f64> = rs
                .iter()
                .filter_map(|r| r.get(f).and_then(Value::as_f64))
                .collect();
            let mean = if !vals.is_empty() {
                Some(vals.iter().sum::<f64>() / (vals.len() as f64))
            } else {
                None
            };
            let stdev = if let (Some(m), true) = (mean, vals.len() >= 2) {
                let var = vals.iter().map(|v| (v - m) * (v - m)).sum::<f64>()
                    / ((vals.len() - 1) as f64);
                Some(var.sqrt())
            } else {
                None
            };
            rm.insert(f, (mean, stdev, vals.len()));
            g.insert(f.into(), mean.map(round1).map(|v| json!(v)).unwrap_or(Value::Null));
            sp.insert(f.into(), stdev.map(round2).map(|v| json!(v)).unwrap_or(Value::Null));
            nm.insert(f.into(), json!(vals.len()));
        }
        raw.insert(k.clone(), rm);
        groups.insert(k.clone(), Value::Object(g));
        spread.insert(k.clone(), Value::Object(sp));
        n_map.insert(k.clone(), Value::Object(nm));
    }

    let empty_group = || {
        let mut m = Map::new();
        for &f in FIELDS {
            m.insert(f.into(), Value::Null);
        }
        Value::Object(m)
    };

    let mut change = Map::new();
    let mut verdict = Map::new();
    let mut tested: Vec<(f64, &str, f64)> = Vec::new();

    for &f in FIELDS {
        let gb = groups
            .get(&b)
            .and_then(|v| v.get(f))
            .and_then(Value::as_f64);
        let ga = groups
            .get(&a)
            .and_then(|v| v.get(f))
            .and_then(Value::as_f64);
        let ch = match (gb, ga) {
            (Some(vb), Some(va)) if va != 0.0 => json!(round1((vb - va) * 100.0 / va)),
            _ => Value::Null,
        };
        change.insert(f.into(), ch);
        let (mg, sg, ng) = raw[&b][f];
        let (mn, sn, nn) = raw[&a][f];
        match welch_test(mg, mn, sg, sn, ng, nn) {
            None => {
                verdict.insert(f.into(), json!("more runs"));
            }
            Some((diff, p, _df)) => {
                tested.push((p, f, diff));
            }
        }
    }

    let m = tested.len();
    if m > 0 {
        tested.sort_by(|x, y| x.0.total_cmp(&y.0));
        let mut rejected = true;
        for (idx, (p, f, diff)) in tested.into_iter().enumerate() {
            if rejected && p <= ALPHA / ((m - idx) as f64) && diff != 0.0 {
                let good = if higher_better(f) { diff > 0.0 } else { diff < 0.0 };
                verdict.insert(f.into(), json!(if good { "better" } else { "worse" }));
            } else {
                rejected = false;
                verdict.insert(f.into(), json!("noise"));
            }
        }
    }

    let mut out = Map::new();
    out.insert("counts".into(), Value::Object(counts));
    out.insert(
        "game".into(),
        groups.get("game").cloned().unwrap_or_else(empty_group),
    );
    out.insert(
        "normal".into(),
        groups.get("normal").cloned().unwrap_or_else(empty_group),
    );
    out.insert(
        "game_name".into(),
        game.map(|g| json!(g)).unwrap_or(Value::Null),
    );
    out.insert("spread".into(), Value::Object(spread));
    out.insert("n".into(), Value::Object(n_map));
    out.insert("verdict".into(), Value::Object(verdict));
    out.insert("change".into(), Value::Object(change));
    out.insert("a".into(), json!(a));
    out.insert("b".into(), json!(b));
    out.insert("groups".into(), Value::Object(groups));
    Value::Object(out)
}

pub fn next_mode(run_list: &[Value], game: &str, per_mode: usize, since: f64) -> Option<&'static str> {
    let mut ng = 0usize;
    let mut nn = 0usize;
    for r in run_list {
        if r.get("game").and_then(Value::as_str) != Some(game) {
            continue;
        }
        if r.get("t").and_then(Value::as_f64).unwrap_or(0.0) < since {
            continue;
        }
        if r.get("source").and_then(Value::as_str) != Some("log") {
            continue;
        }
        if r.get("mixed").and_then(Value::as_bool).unwrap_or(false)
            || r.get("mode").and_then(Value::as_str) == Some("mixed")
        {
            continue;
        }
        let lab = r
            .get("label")
            .and_then(Value::as_str)
            .or_else(|| r.get("mode").and_then(Value::as_str))
            .unwrap_or("");
        if lab == "game" {
            ng += 1;
        } else if lab == "normal" {
            nn += 1;
        }
    }
    if ng >= per_mode && nn >= per_mode {
        return None;
    }
    if nn <= ng && nn < per_mode {
        Some("normal")
    } else if ng < per_mode {
        Some("game")
    } else {
        Some("normal")
    }
}

pub fn launch_option(folder: &str, seconds: u64, wrapper: &str) -> String {
    let cfg = format!(
        "read_cfg,output_folder={folder},log_duration={seconds},toggle_logging=Shift_L+F2,log_interval=0"
    );
    if wrapper.is_empty() {
        format!("MANGOHUD=1 MANGOHUD_CONFIG={cfg} %command%")
    } else {
        format!("MANGOHUD=1 MANGOHUD_CONFIG={cfg} {wrapper} %command%")
    }
}
