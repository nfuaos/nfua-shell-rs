//! NFUA-IDX v3.0 (Season 2026) Log-Bell Elo scoring, 7 Tiers, World Percentile,
//! Flex Tags, and Limiting Factor. 100% 1:1 parity with `nfua_bench/scoring.py`.

use serde_json::{json, Map, Value};

pub const CATEGORY_ORDER: [&str; 6] = [
    "cpu_single",
    "cpu_multi",
    "memory",
    "graphics_3d",
    "storage",
    "desktop_media",
];

pub const ELO_K: f64 = 400.0;
pub const ELO_MID: f64 = 2100.0;
pub const ELO_SCALE: f64 = 385.0;
pub const ELO_MIN: i64 = 100;
pub const ELO_MAX: i64 = 3999;
pub const ELO_SIGMA_Z: f64 = 2.3377;
pub const ELO_FLAGSHIP: i64 = 3000;
pub const ELO_BAR_MAX: i64 = 3400;
pub const ANCHOR_3D_MPIX_S: f64 = 1608.0;

#[derive(Debug, Clone, Copy)]
pub struct TierDef {
    pub id: &'static str,
    pub name: &'static str,
    pub elo_min: i64,
    pub elo_max: Option<i64>,
    pub range: &'static str,
    pub color: &'static str,
    pub highlight: &'static str,
    pub icon: &'static str,
}

pub const TIER_DEFS: [TierDef; 7] = [
    TierDef {
        id: "potato-pc",
        name: "Potato PC",
        elo_min: 0,
        elo_max: Some(999),
        range: "< 1,000",
        color: "#8B8163",
        highlight: "#B5AA88",
        icon: "potato-pc.png",
    },
    TierDef {
        id: "wooden-pc",
        name: "Wooden PC",
        elo_min: 1000,
        elo_max: Some(1499),
        range: "1,000–1,499",
        color: "#A45A2A",
        highlight: "#D98A4E",
        icon: "wooden-pc.png",
    },
    TierDef {
        id: "toaster",
        name: "Toaster",
        elo_min: 1500,
        elo_max: Some(1899),
        range: "1,500–1,899",
        color: "#F97316",
        highlight: "#FDBA74",
        icon: "toaster.png",
    },
    TierDef {
        id: "office-pc",
        name: "Office PC",
        elo_min: 1900,
        elo_max: Some(2299),
        range: "1,900–2,299",
        color: "#38BDF8",
        highlight: "#BAE6FD",
        icon: "office-pc.png",
    },
    TierDef {
        id: "gaming-pc",
        name: "Gaming PC",
        elo_min: 2300,
        elo_max: Some(2649),
        range: "2,300–2,649",
        color: "#E879F9",
        highlight: "#F5D0FE",
        icon: "gaming-pc.png",
    },
    TierDef {
        id: "esports-pc",
        name: "Esports PC",
        elo_min: 2650,
        elo_max: Some(2999),
        range: "2,650–2,999",
        color: "#FF4D6D",
        highlight: "#FF94A8",
        icon: "esports-pc.png",
    },
    TierDef {
        id: "supercomputer",
        name: "Supercomputer",
        elo_min: 3000,
        elo_max: None,
        range: "3,000+",
        color: "#F5B700",
        highlight: "#FFE066",
        icon: "supercomputer.png",
    },
];

#[derive(Debug, Clone, Copy)]
pub struct PartStyle {
    pub key: &'static str,
    pub title: &'static str,
    pub grad_start: &'static str,
    pub grad_end: &'static str,
    pub text_hex: &'static str,
    pub icon: &'static str,
}

pub const PART_STYLES: [PartStyle; 6] = [
    PartStyle {
        key: "cpu_single",
        title: "CPU Single-Core",
        grad_start: "#0284C7",
        grad_end: "#38BDF8",
        text_hex: "#7DD3FC",
        icon: "cpu-single.png",
    },
    PartStyle {
        key: "cpu_multi",
        title: "CPU Multi-Core",
        grad_start: "#4F46E5",
        grad_end: "#818CF8",
        text_hex: "#A5B4FC",
        icon: "cpu-multi.png",
    },
    PartStyle {
        key: "memory",
        title: "Memory (RAM)",
        grad_start: "#059669",
        grad_end: "#34D399",
        text_hex: "#6EE7B7",
        icon: "memory-ram.png",
    },
    PartStyle {
        key: "graphics_3d",
        title: "GPU",
        grad_start: "#E11D48",
        grad_end: "#FF4D6D",
        text_hex: "#FF94A8",
        icon: "graphics-3d.png",
    },
    PartStyle {
        key: "storage",
        title: "Primary Storage",
        grad_start: "#D97706",
        grad_end: "#FBBF24",
        text_hex: "#FDE68A",
        icon: "primary-storage.png",
    },
    PartStyle {
        key: "desktop_media",
        title: "Desktop & Media",
        grad_start: "#C026D3",
        grad_end: "#E879F9",
        text_hex: "#F5D0FE",
        icon: "desktop-media.png",
    },
];

pub const REFERENCE_PRIOR_ELOS: [i64; 50] = [
    780, 890, 960, 1080, 1180, 1260, 1340, 1410, 1480, 1540, 1600, 1660, 1710, 1760, 1810, 1850,
    1890, 1930, 1965, 2000, 2030, 2060, 2090, 2115, 2140, 2165, 2190, 2215, 2240, 2265, 2290,
    2315, 2345, 2375, 2405, 2435, 2465, 2495, 2525, 2560, 2590, 2620, 2655, 2695, 2740, 2790,
    2845, 2910, 2985, 3090,
];

pub const REFERENCE_RIGS: [(&str, i64); 4] = [
    ("Potato / Netbook", 850),
    ("Office Laptop", 2100),
    ("Gaming Rig", 2500),
    ("OC 2026 Flagship", 3000),
];

pub fn category_label(key: &str) -> &'static str {
    part_style(key).title
}

pub fn part_style(key: &str) -> &'static PartStyle {
    PART_STYLES
        .iter()
        .find(|p| p.key == key)
        .unwrap_or(&PART_STYLES[0])
}

pub fn channel_weight(key: &str) -> f64 {
    match key {
        "cpu_single" => 0.18,
        "cpu_multi" => 0.18,
        "memory" => 0.12,
        "graphics_3d" => 0.28,
        "storage" => 0.14,
        "desktop_media" => 0.10,
        _ => 0.0,
    }
}

pub fn channel_params(channel: &str) -> Option<(f64, f64)> {
    match channel {
        "cpu_single" => Some((4200.0, 12000.0)),
        "cpu_multi" => Some((36000.0, 205000.0)),
        "memory" => Some((28.0, 95.0)),
        "graphics_3d" => Some((135.0, ANCHOR_3D_MPIX_S)),
        "storage" => Some((18000.0, 115000.0)),
        "desktop_media" => Some((450.0, 1600.0)),
        _ => None,
    }
}

fn default_tip(key: &str) -> &'static str {
    match key {
        "cpu_single" => "Check CPU power plan, background bloat, or CPU mitigations settings for higher single-thread IPC.",
        "cpu_multi" => "Check thermal throttling, Game Mode core split, or cooling airflow under sustained all-core load.",
        "memory" => "Verify dual-channel RAM population and XMP/EXPO profile in firmware for higher bandwidth and lower latency.",
        "graphics_3d" => "Hardware OpenGL is active; check GPU power profile, thermal headroom, or driver settings for higher GPU throughput.",
        "storage" => "Use a low-latency NVMe SSD on PCIe Gen4/Gen5 with TRIM enabled and >=15% free space for top 4K IOPS.",
        "desktop_media" => "Desktop & Media measures 1080p CPU 2D raster pacing and hardware video decode availability.",
        _ => "",
    }
}

/// Python-compatible half-to-even rounding (`round(x)`).
pub fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

pub fn round_dec(x: f64, places: u32) -> f64 {
    let f = 10f64.powi(places as i32);
    (x * f).round_ties_even() / f
}

pub fn format_commas(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 + 1);
    for (i, ch) in s.chars().enumerate() {
        let rem = s.len() - i;
        if i > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

pub fn channel_elo_per_doubling(channel: &str) -> f64 {
    if let Some((med, flag)) = channel_params(channel) {
        let sigma = ((flag.ln() - med.ln()) / ELO_SIGMA_Z).max(0.05);
        ELO_SCALE * 2.0f64.ln() / sigma
    } else {
        ELO_K
    }
}

pub fn log_bell_elo(raw_val: f64, channel: &str) -> i64 {
    if !raw_val.is_finite() || raw_val <= 0.0 {
        return ELO_MIN;
    }
    let Some((med, flag)) = channel_params(channel) else {
        return ELO_MIN;
    };
    let sigma = ((flag.ln() - med.ln()) / ELO_SIGMA_Z).max(0.05);
    let z = (raw_val.ln() - med.ln()) / sigma;
    py_round(ELO_MID + ELO_SCALE * z).clamp(ELO_MIN, ELO_MAX)
}

pub fn elo_delta_pct(delta_elo: f64, channel: Option<&str>) -> f64 {
    let k_double = match channel {
        Some(ch) if channel_params(ch).is_some() => channel_elo_per_doubling(ch),
        _ => ELO_K,
    };
    (2.0f64.powf(delta_elo / k_double) - 1.0) * 100.0
}

pub fn format_elo_delta(delta_elo: f64, channel: Option<&str>, pct_override: Option<f64>) -> String {
    let d = py_round(delta_elo);
    let pct = pct_override.unwrap_or_else(|| elo_delta_pct(d as f64, channel));
    let sign = if d > 0 { "+" } else { "" };
    let psign = if pct > 0.0 { "+" } else { "" };
    format!("{sign}{d} ELO ({psign}{pct:.1}%)")
}

pub fn tier_info(tier_name: &str) -> &'static TierDef {
    TIER_DEFS
        .iter()
        .find(|t| t.name == tier_name)
        .unwrap_or(&TIER_DEFS[3]) // Office PC
}

pub fn tier_for(elo: i64) -> &'static str {
    for t in TIER_DEFS.iter().rev() {
        if elo >= t.elo_min {
            return t.name;
        }
    }
    "Potato PC"
}

pub fn world_percentile(total_elo: i64) -> i64 {
    let elo = total_elo as f64;
    let below = REFERENCE_PRIOR_ELOS
        .iter()
        .filter(|&&v| (v as f64) < elo)
        .count();
    let better_pct = py_round((below as f64 / REFERENCE_PRIOR_ELOS.len() as f64) * 100.0);
    (100 - better_pct).clamp(1, 99)
}

pub fn reference_comparison(total_elo: i64) -> String {
    let t = tier_info(tier_for(total_elo));
    let pct_top = world_percentile(total_elo);
    format!("{} Tier · Top {}% in the world", t.name, pct_top)
}

fn contains_word_ci(hay: &str, word: &str) -> bool {
    let h = hay.as_bytes();
    let w = word.as_bytes();
    if w.is_empty() || h.len() < w.len() {
        return false;
    }
    let is_w = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for i in 0..=h.len() - w.len() {
        if h[i..i + w.len()].eq_ignore_ascii_case(w) {
            let before = i == 0 || !is_w(h[i - 1]);
            let after = i + w.len() == h.len() || !is_w(h[i + w.len()]);
            if before && after {
                return true;
            }
        }
    }
    false
}

fn graphics_tip(g3d: &Map<String, Value>) -> &'static str {
    if !g3d
        .get("gl_available")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "OpenGL acceleration was unavailable; verify graphics drivers in Hardware Setup or run in a desktop session.";
    }
    if g3d
        .get("software_renderer")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "Running under software OpenGL fallback (no GPU acceleration). Use a hardware GPU session for full GPU Elo.";
    }
    let raw = g3d.get("raw").and_then(Value::as_object);
    let vendor = raw
        .and_then(|r| r.get("vendor"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let renderer = raw
        .and_then(|r| r.get("renderer"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ident = format!("{vendor} {renderer}");
    if contains_word_ci(&ident, "intel") {
        return "Integrated Intel graphics are active (Mesa); GPU throughput is limited by integrated execution units and shared memory bandwidth.";
    }
    if contains_word_ci(&ident, "amd")
        || contains_word_ci(&ident, "radeon")
        || contains_word_ci(&ident, "ati")
    {
        return "AMD Radeon graphics are active (Mesa); check power profile / Game Mode or reduce resolution for higher GPU frame rates.";
    }
    if contains_word_ci(&ident, "nvidia")
        || contains_word_ci(&ident, "geforce")
        || contains_word_ci(&ident, "rtx")
        || contains_word_ci(&ident, "gtx")
    {
        return "NVIDIA GPU is active; check power limit, thermal throttling, or driver settings in Hardware Setup.";
    }
    default_tip("graphics_3d")
}

fn with_elo_fields(mut row: Map<String, Value>) -> Value {
    let elo = row.get("elo").and_then(Value::as_i64).unwrap_or(0);
    row.insert("elo".into(), json!(elo));
    row.insert("points".into(), json!(elo));
    row.insert("tier".into(), json!(tier_for(elo)));
    let pct = round_dec(((elo as f64 / ELO_FLAGSHIP as f64) * 100.0).min(150.0), 1);
    row.insert("pct".into(), json!(pct));
    Value::Object(row)
}

fn parse_pos_f64(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    if v.is_boolean() || v.is_null() {
        return None;
    }
    let num = if let Some(f) = v.as_f64() {
        f
    } else if let Some(s) = v.as_str() {
        s.trim().parse::<f64>().ok()?
    } else {
        return None;
    };
    if num.is_finite() && num > 0.0 {
        Some(num)
    } else {
        None
    }
}

pub fn extract_ram_gb(specs: Option<&Map<String, Value>>) -> f64 {
    let Some(sp) = specs else { return 0.0 };
    if let Some(n) = parse_pos_f64(sp.get("ram_gb")) {
        return n;
    }
    if let Some(s) = sp.get("ram").and_then(Value::as_str) {
        let up = s.to_ascii_uppercase();
        if let Some(gb_idx) = up.find("GB") {
            let before = up[..gb_idx].trim_end();
            let num_str: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(n) = num_str.parse::<f64>() {
                if n.is_finite() && n > 0.0 {
                    return n;
                }
            }
        }
    }
    0.0
}

fn resolve_ram_gb(raw: &Map<String, Value>, ram_gb: Option<f64>) -> f64 {
    if let Some(r) = ram_gb {
        if r.is_finite() && r > 0.0 {
            return r;
        }
    }
    if let Some(r) = parse_pos_f64(raw.get("ram_gb")) {
        return r;
    }
    32.0
}

pub fn memory_composite(raw: &Map<String, Value>, ram_gb: Option<f64>) -> f64 {
    let bw = raw
        .get("bandwidth_gb_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let lat = raw.get("latency_ns").and_then(Value::as_f64).unwrap_or(0.0);
    if bw > 0.0 && lat > 0.0 {
        let ram_cap = resolve_ram_gb(raw, ram_gb).clamp(4.0, 128.0);
        bw * (70.0 / lat.max(30.0)).powf(0.4) * (ram_cap / 32.0).powf(0.14)
    } else {
        0.0
    }
}

pub fn score_cpu_single(raw: &Map<String, Value>) -> Value {
    let mops = raw.get("mops").and_then(Value::as_f64).unwrap_or(0.0);
    let elo = if mops > 0.0 {
        log_bell_elo(mops, "cpu_single")
    } else {
        0
    };
    let mut row = Map::new();
    row.insert("elo".into(), json!(elo));
    row.insert("summary".into(), json!(format!("{mops:.0} MOps/s single-thread")));
    row.insert("raw".into(), Value::Object(raw.clone()));
    with_elo_fields(row)
}

pub fn score_cpu_multi(raw: &Map<String, Value>) -> Value {
    let mops = raw.get("mops").and_then(Value::as_f64).unwrap_or(0.0);
    let threads = raw.get("threads").and_then(Value::as_i64).unwrap_or(1);
    let scaling = raw.get("scaling").and_then(Value::as_f64).unwrap_or(1.0);
    let throttle = raw
        .get("throttle_pct")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let elo = if mops > 0.0 {
        log_bell_elo(mops, "cpu_multi")
    } else {
        0
    };
    let note = if throttle > 12.0 {
        format!(" · Thermal throttle {throttle:.0}%")
    } else {
        String::new()
    };
    let mut row = Map::new();
    row.insert("elo".into(), json!(elo));
    row.insert(
        "summary".into(),
        json!(format!("{mops:.0} MOps/s · {threads}T ({scaling:.1}x){note}")),
    );
    row.insert("throttled".into(), json!(throttle > 12.0));
    row.insert("raw".into(), Value::Object(raw.clone()));
    with_elo_fields(row)
}

pub fn score_memory(raw: &Map<String, Value>, ram_gb: Option<f64>) -> Value {
    let bw = raw
        .get("bandwidth_gb_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let lat = raw.get("latency_ns").and_then(Value::as_f64).unwrap_or(0.0);
    let composite = memory_composite(raw, ram_gb);
    let elo = if composite > 0.0 {
        log_bell_elo(composite, "memory")
    } else {
        0
    };
    let mut row = Map::new();
    row.insert("elo".into(), json!(elo));
    row.insert(
        "summary".into(),
        json!(format!("{bw:.1} GB/s · {lat:.1} ns latency")),
    );
    row.insert("raw".into(), Value::Object(raw.clone()));
    with_elo_fields(row)
}

pub fn score_graphics_3d(raw: &Map<String, Value>) -> Value {
    let gl_ok = raw
        .get("gl_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sw = raw
        .get("software_renderer")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fps = raw.get("fps").and_then(Value::as_f64).unwrap_or(0.0);
    let mpix = raw.get("mpix_s").and_then(Value::as_f64).unwrap_or(0.0);

    let (elo, summary) = if !gl_ok {
        let note = raw
            .get("note")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("headless");
        (0, format!("OpenGL unavailable ({note})"))
    } else if sw {
        let raw_elo = log_bell_elo(mpix, "graphics_3d");
        let rend = raw
            .get("renderer")
            .and_then(Value::as_str)
            .unwrap_or("llvmpipe")
            .split('(')
            .next()
            .unwrap_or("llvmpipe")
            .trim();
        (raw_elo.min(850), format!("{fps:.1} FPS · Software GL ({rend})"))
    } else {
        (
            log_bell_elo(mpix, "graphics_3d"),
            format!("{fps:.1} FPS ({mpix:.0} MPix/s)"),
        )
    };
    let mut row = Map::new();
    row.insert("elo".into(), json!(elo));
    row.insert("summary".into(), json!(summary));
    row.insert("software_renderer".into(), json!(sw));
    row.insert("gl_available".into(), json!(gl_ok));
    row.insert("raw".into(), Value::Object(raw.clone()));
    with_elo_fields(row)
}

pub fn storage_composite(raw: &Map<String, Value>) -> (f64, bool, bool, f64, f64, f64, f64) {
    let seq_r = raw
        .get("seq_read_mb_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let seq_w = raw
        .get("seq_write_mb_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let qd1_r = raw
        .get("qd1_rand_read_iops")
        .and_then(Value::as_f64)
        .or_else(|| raw.get("rand_read_iops").and_then(Value::as_f64))
        .unwrap_or(0.0);
    let qd32_r = raw
        .get("qd32_rand_read_iops")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let direct = raw.get("direct_io").and_then(Value::as_bool) != Some(false);

    let eff_qd1 = if direct { qd1_r } else { qd1_r.min(15000.0) };
    let eff_qd32 = if direct { qd32_r } else { qd32_r.min(60000.0) };
    let avg_seq = (seq_r + seq_w) * 0.5;
    let eff_seq = if direct {
        avg_seq
    } else {
        avg_seq.min(1800.0)
    };

    let has_qd32 = qd32_r > 0.0;
    let composite = if eff_qd32 > 0.0 {
        eff_qd1 * 0.45 + (eff_qd32 * 0.14) * 0.30 + eff_seq * 7.5 * 0.25
    } else {
        eff_qd1 * 0.65 + eff_seq * 8.0 * 0.35
    };
    let has_io = seq_r > 0.0 || seq_w > 0.0 || qd1_r > 0.0 || qd32_r > 0.0;
    (
        if has_io { composite } else { 0.0 },
        direct,
        has_qd32,
        seq_r,
        seq_w,
        qd1_r,
        qd32_r,
    )
}

pub fn score_storage(raw: &Map<String, Value>) -> Value {
    let (composite, direct, has_qd32, seq_r, seq_w, qd1_r, qd32_r) = storage_composite(raw);
    let elo = if composite > 0.0 {
        log_bell_elo(composite, "storage")
    } else {
        0
    };
    let mode_tag = if direct { "O_DIRECT" } else { "Buffered" };
    let summary = if has_qd32 {
        format!(
            "{seq_r:.0} / {seq_w:.0} MB/s R/W · {} QD1 / {} QD32 4K IOPS ({mode_tag})",
            format_commas(py_round(qd1_r)),
            format_commas(py_round(qd32_r))
        )
    } else {
        format!(
            "{seq_r:.0} / {seq_w:.0} MB/s R/W · {} QD1 4K IOPS ({mode_tag})",
            format_commas(py_round(qd1_r))
        )
    };
    let mut row = Map::new();
    row.insert("elo".into(), json!(elo));
    row.insert("summary".into(), json!(summary));
    row.insert("direct_io".into(), json!(direct));
    row.insert("raw".into(), Value::Object(raw.clone()));
    with_elo_fields(row)
}

pub fn score_desktop_media(raw: &Map<String, Value>) -> Value {
    let fps = raw
        .get("fps_1080p_eq")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let va = raw
        .get("vaapi_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hw_dec = raw
        .get("hw_decode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Software Decode");
    let elo = if fps > 0.0 {
        log_bell_elo(fps, "desktop_media")
    } else {
        0
    };
    let mut row = Map::new();
    row.insert("elo".into(), json!(elo));
    row.insert(
        "summary".into(),
        json!(format!("{fps:.0} FPS 1080p UI · {hw_dec}")),
    );
    row.insert("vaapi_available".into(), json!(va));
    row.insert("raw".into(), Value::Object(raw.clone()));
    with_elo_fields(row)
}

pub fn channel_raw_metric(
    channel: &str,
    row: &Map<String, Value>,
    specs: Option<&Map<String, Value>>,
) -> Option<f64> {
    let raw = row.get("raw")?.as_object()?;
    match channel {
        "cpu_single" | "cpu_multi" => parse_pos_f64(raw.get("mops")),
        "memory" => {
            let ram = extract_ram_gb(specs);
            let comp = memory_composite(raw, if ram > 0.0 { Some(ram) } else { None });
            if comp > 0.0 && comp.is_finite() {
                Some(comp)
            } else {
                None
            }
        }
        "graphics_3d" => {
            let gl_ok = row
                .get("gl_available")
                .or_else(|| raw.get("gl_available"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !gl_ok {
                return None;
            }
            parse_pos_f64(raw.get("mpix_s"))
        }
        "storage" => {
            let comp = storage_composite(raw).0;
            if comp > 0.0 && comp.is_finite() {
                Some(comp)
            } else {
                None
            }
        }
        "desktop_media" => parse_pos_f64(raw.get("fps_1080p_eq")),
        _ => None,
    }
}

pub fn compute_flex_tags(cats: &Map<String, Value>, specs: Option<&Map<String, Value>>) -> Vec<Value> {
    let mut tags: Vec<Value> = Vec::new();
    let ram_gb = extract_ram_gb(specs);
    if ram_gb >= 64.0 {
        tags.push(json!({
            "id": "ram-millionaire",
            "label": "RAM Millionaire",
            "tone": "flex",
            "detail": format!("{ram_gb:.0} GB system memory"),
        }));
    } else if ram_gb >= 32.0 {
        tags.push(json!({
            "id": "tab-hoarder",
            "label": "Tab Hoarder",
            "tone": "flex",
            "detail": format!("{ram_gb:.0} GB RAM — tabs fear nothing"),
        }));
    } else if ram_gb > 0.0 && ram_gb <= 8.0 {
        tags.push(json!({
            "id": "swap-survivor",
            "label": "Swap Survivor",
            "tone": "roast",
            "detail": format!("{ram_gb:.0} GB RAM — living on swap"),
        }));
    }

    let get_elo = |k: &str| -> i64 {
        cats.get(k)
            .and_then(Value::as_object)
            .and_then(|r| r.get("elo").or_else(|| r.get("points")))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };

    let gpu_elo = get_elo("graphics_3d");
    if gpu_elo >= 3000 {
        tags.push(json!({
            "id": "sold-a-kidney",
            "label": "Sold a Kidney",
            "tone": "flex",
            "detail": format!("Flagship GPU Elo ({gpu_elo})"),
        }));
    } else if gpu_elo >= 2650 {
        tags.push(json!({
            "id": "dedicated-breaker",
            "label": "Dedicated Breaker",
            "tone": "flex",
            "detail": format!("Esports-class GPU Elo ({gpu_elo})"),
        }));
    } else if gpu_elo >= 2300 {
        tags.push(json!({
            "id": "room-heater",
            "label": "Room Heater",
            "tone": "flex",
            "detail": format!("Gaming-class GPU Elo ({gpu_elo})"),
        }));
    }

    let cpu_s_elo = get_elo("cpu_single");
    let cpu_m_elo = get_elo("cpu_multi");
    let cpu_avg = (cpu_s_elo + cpu_m_elo) as f64 / 2.0;
    if cpu_avg >= 2100.0 && gpu_elo > 0 && (cpu_avg - gpu_elo as f64) >= 350.0 {
        tags.push(json!({
            "id": "cpu-carrying",
            "label": "CPU Carrying the Team",
            "tone": "roast",
            "detail": format!("CPU outpaces GPU by +{} ELO", py_round(cpu_avg - gpu_elo as f64)),
        }));
    }

    let st_elo = get_elo("storage");
    let st_direct = cats
        .get("storage")
        .and_then(Value::as_object)
        .and_then(|r| r.get("direct_io"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if st_elo >= 2650 && st_direct {
        tags.push(json!({
            "id": "zero-load-screens",
            "label": "Zero Load Screens",
            "tone": "flex",
            "detail": format!("High-IOPS NVMe storage ({st_elo} ELO)"),
        }));
    } else if st_elo > 0 && st_elo < 1500 {
        tags.push(json!({
            "id": "coffee-break-drive",
            "label": "Coffee Break Drive",
            "tone": "roast",
            "detail": format!("Slow primary storage ({st_elo} ELO)"),
        }));
    }

    let threads = cats
        .get("cpu_multi")
        .and_then(Value::as_object)
        .and_then(|r| r.get("raw"))
        .and_then(Value::as_object)
        .and_then(|r| r.get("threads"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if threads >= 16 {
        tags.push(json!({
            "id": "core-hoarder",
            "label": "Core Hoarder",
            "tone": "flex",
            "detail": format!("{threads} logical CPU threads"),
        }));
    }

    let elos: Vec<i64> = CATEGORY_ORDER.iter().map(|k| get_elo(k)).collect();
    if let (Some(&mn), Some(&mx)) = (elos.iter().min(), elos.iter().max()) {
        if mx - mn >= 650 {
            tags.push(json!({
                "id": "bottleneck-alert",
                "label": "Bottleneck Alert",
                "tone": "warn",
                "detail": format!("{} ELO spread between fastest and slowest parts", mx - mn),
            }));
        }
    }

    tags
}

fn limiting_factor(cats: &Map<String, Value>) -> Value {
    let mut vals: Vec<i64> = CATEGORY_ORDER
        .iter()
        .map(|k| {
            cats.get(*k)
                .and_then(|r| r.get("elo"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        })
        .collect();
    vals.sort_unstable();
    let min_elo = vals[0];
    let max_elo = vals[vals.len() - 1];
    let median_elo = (vals[2] + vals[3]) as f64 / 2.0;

    let empty_map = Map::new();
    let g3d = cats
        .get("graphics_3d")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let is_sw_gl = g3d
        .get("software_renderer")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || !g3d
            .get("gl_available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let is_throttled = cats
        .get("cpu_multi")
        .and_then(Value::as_object)
        .and_then(|r| r.get("throttled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if min_elo > 0
        && !is_sw_gl
        && !is_throttled
        && ((max_elo - min_elo < 220) || (min_elo as f64 >= 0.90 * median_elo))
    {
        return json!({
            "key": Value::Null,
            "balanced": true,
            "label": "Balanced System",
            "elo": min_elo,
            "points": min_elo,
            "pct": round_dec((min_elo as f64 / ELO_FLAGSHIP as f64) * 100.0, 1),
            "tip": "All 6 hardware channels are closely matched within a tight Elo band.",
        });
    }

    let mut weak_key = CATEGORY_ORDER[0];
    let mut weak_elo = i64::MAX;
    for k in CATEGORY_ORDER {
        let e = cats
            .get(k)
            .and_then(|r| r.get("elo"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if e < weak_elo {
            weak_elo = e;
            weak_key = k;
        }
    }

    let tip = if weak_key == "graphics_3d" {
        graphics_tip(g3d)
    } else if weak_key == "cpu_multi" && is_throttled {
        "Sustained multi-core throughput dropped over the run (possible thermal or power limit throttling)."
    } else {
        default_tip(weak_key)
    };
    let pct = cats
        .get(weak_key)
        .and_then(|r| r.get("pct"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    json!({
        "key": weak_key,
        "balanced": false,
        "label": category_label(weak_key),
        "elo": weak_elo,
        "points": weak_elo,
        "pct": pct,
        "tip": tip,
    })
}

pub fn evaluate(
    raw_metrics: &Map<String, Value>,
    specs: Option<&Map<String, Value>>,
    ram_gb: Option<f64>,
) -> Map<String, Value> {
    let cpu_s = raw_metrics
        .get("cpu_single")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut cpu_m = raw_metrics
        .get("cpu_multi")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let s_mops = cpu_s.get("mops").and_then(Value::as_f64).unwrap_or(0.0);
    let m_mops = cpu_m.get("mops").and_then(Value::as_f64).unwrap_or(0.0);
    if s_mops > 1e-6 && m_mops > 0.0 {
        cpu_m.insert("scaling".into(), json!(round_dec(m_mops / s_mops, 3)));
    }

    let eff_ram_gb = ram_gb
        .filter(|r| r.is_finite() && *r > 0.0)
        .or_else(|| {
            let ex = extract_ram_gb(specs);
            if ex > 0.0 { Some(ex) } else { None }
        });

    let empty = Map::new();
    let mut cats = Map::new();
    cats.insert("cpu_single".into(), score_cpu_single(&cpu_s));
    cats.insert("cpu_multi".into(), score_cpu_multi(&cpu_m));
    cats.insert(
        "memory".into(),
        score_memory(
            raw_metrics
                .get("memory")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
            eff_ram_gb,
        ),
    );
    cats.insert(
        "graphics_3d".into(),
        score_graphics_3d(
            raw_metrics
                .get("graphics_3d")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
        ),
    );
    cats.insert(
        "storage".into(),
        score_storage(
            raw_metrics
                .get("storage")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
        ),
    );
    cats.insert(
        "desktop_media".into(),
        score_desktop_media(
            raw_metrics
                .get("desktop_media")
                .and_then(Value::as_object)
                .unwrap_or(&empty),
        ),
    );

    let mut weighted = 0.0;
    let mut any_pos = false;
    for k in CATEGORY_ORDER {
        let e = cats
            .get(k)
            .and_then(|r| r.get("elo"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if e > 0 {
            any_pos = true;
        }
        weighted += (e as f64) * channel_weight(k);
    }
    let total_elo = if any_pos {
        py_round(weighted).max(100)
    } else {
        0
    };
    let tier_name = tier_for(total_elo);
    let t_def = tier_info(tier_name);
    let w_pct = world_percentile(total_elo);

    let mut slopes = Map::new();
    for k in CATEGORY_ORDER {
        slopes.insert(
            k.to_string(),
            json!(round_dec(channel_elo_per_doubling(k), 2)),
        );
    }

    let refs: Vec<Value> = REFERENCE_RIGS
        .iter()
        .map(|(n, e)| json!({"name": n, "elo": e, "points": e}))
        .collect();

    let mut out = Map::new();
    out.insert("total_elo".into(), json!(total_elo));
    out.insert("total_points".into(), json!(total_elo));
    out.insert(
        "total_pct".into(),
        json!(round_dec((total_elo as f64 / ELO_FLAGSHIP as f64) * 100.0, 1)),
    );
    out.insert("tier".into(), json!(tier_name));
    out.insert("tier_id".into(), json!(t_def.id));
    out.insert("tier_color".into(), json!(t_def.color));
    out.insert("tier_highlight".into(), json!(t_def.highlight));
    out.insert("world_percentile".into(), json!(w_pct));
    out.insert(
        "world_label".into(),
        json!(format!("Top {w_pct}% in the world")),
    );
    out.insert(
        "flex_tags".into(),
        Value::Array(compute_flex_tags(&cats, specs)),
    );
    out.insert("weakest".into(), limiting_factor(&cats));
    out.insert("categories".into(), Value::Object(cats));
    out.insert("channel_elo_slopes".into(), Value::Object(slopes));
    out.insert(
        "reference_comparison".into(),
        json!(reference_comparison(total_elo)),
    );
    out.insert("references".into(), Value::Array(refs));
    out
}
