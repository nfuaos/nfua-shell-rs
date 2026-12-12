//! Performance Overlay (MangoHud) model, presets, capabilities, and CLI JSON output
//! matching `nfua_overlay/hud.py` and `nfua_overlay/stats.py`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use nfua_common_rs::{i18n, theme};
use serde_json::{json, Value};

use crate::settings::{self, OverlaySettings, HOTKEY_ACTIONS};

#[derive(Debug, Clone, Copy)]
pub struct HudItemDef {
    pub id: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub mango_key: Option<&'static str>,
    pub needs: Option<&'static str>,
    pub help: &'static str,
}

pub const ITEMS: &[HudItemDef] = &[
    HudItemDef { id: "fps", group: "frame", label: "FPS", mango_key: Some("fps"), needs: None, help: "frames per second, big" },
    HudItemDef { id: "avg", group: "frame", label: "Average FPS", mango_key: None, needs: Some("fps"), help: "average since the start (or the last reset)" },
    HudItemDef { id: "low1", group: "frame", label: "1 % low", mango_key: None, needs: Some("fps"), help: "the FPS of the slowest 1 % of frames: stutter shows here first" },
    HudItemDef { id: "low01", group: "frame", label: "0.1 % low", mango_key: None, needs: Some("fps"), help: "the slowest 0.1 % of frames: the worst hitches" },
    HudItemDef { id: "frametime", group: "frame", label: "Frame time (ms)", mango_key: Some("frametime"), needs: None, help: "milliseconds per frame" },
    HudItemDef { id: "fps_limit", group: "frame", label: "FPS limit", mango_key: Some("show_fps_limit"), needs: None, help: "the frame cap in force" },
    HudItemDef { id: "frame_graph", group: "graph", label: "Frame-time graph", mango_key: Some("frame_timing"), needs: None, help: "a live line of the frame times" },
    HudItemDef { id: "histogram", group: "graph", label: "As bars (histogram)", mango_key: Some("histogram"), needs: Some("frame_graph"), help: "bars instead of a line" },
    HudItemDef { id: "throttle_graph", group: "graph", label: "Throttling on the graph", mango_key: Some("throttling_status_graph"), needs: Some("frame_graph"), help: "marks power / heat throttling on the graph" },
    HudItemDef { id: "gpu_load", group: "gpu", label: "Load %", mango_key: Some("gpu_stats"), needs: None, help: "the graphics card row (load)" },
    HudItemDef { id: "gpu_temp", group: "gpu", label: "Temperature", mango_key: Some("gpu_temp"), needs: Some("gpu_load"), help: "core temperature" },
    HudItemDef { id: "gpu_hotspot", group: "gpu", label: "Hotspot temperature", mango_key: Some("gpu_junction_temp"), needs: Some("gpu_load"), help: "the hottest point of the chip" },
    HudItemDef { id: "gpu_clock", group: "gpu", label: "Core clock", mango_key: Some("gpu_core_clock"), needs: Some("gpu_load"), help: "MHz" },
    HudItemDef { id: "gpu_power", group: "gpu", label: "Power (W)", mango_key: Some("gpu_power"), needs: Some("gpu_load"), help: "watts drawn now" },
    HudItemDef { id: "gpu_power_limit", group: "gpu", label: "Power limit", mango_key: Some("gpu_power_limit"), needs: Some("gpu_power"), help: "watts drawn / the limit" },
    HudItemDef { id: "gpu_fan", group: "gpu", label: "Fan", mango_key: Some("gpu_fan"), needs: Some("gpu_load"), help: "fan speed" },
    HudItemDef { id: "vram", group: "gpu", label: "Video memory", mango_key: Some("vram"), needs: None, help: "used video memory" },
    HudItemDef { id: "gpu_mem_clock", group: "gpu", label: "Memory clock", mango_key: Some("gpu_mem_clock"), needs: Some("vram"), help: "MHz, in the video-memory row" },
    HudItemDef { id: "gpu_mem_temp", group: "gpu", label: "Memory temperature", mango_key: Some("gpu_mem_temp"), needs: Some("vram"), help: "in the video-memory row" },
    HudItemDef { id: "throttling", group: "gpu", label: "Throttling marker", mango_key: Some("throttling_status"), needs: None, help: "shows Power / Temp / Current only while the card is throttled" },
    HudItemDef { id: "gpu_name", group: "gpu", label: "Card name", mango_key: Some("gpu_name"), needs: None, help: "the model name above the numbers" },
    HudItemDef { id: "cpu_load", group: "cpu", label: "Load %", mango_key: Some("cpu_stats"), needs: None, help: "the processor row (total load)" },
    HudItemDef { id: "cpu_temp", group: "cpu", label: "Temperature", mango_key: Some("cpu_temp"), needs: Some("cpu_load"), help: "package temperature" },
    HudItemDef { id: "cpu_clock", group: "cpu", label: "Clock", mango_key: Some("cpu_mhz"), needs: Some("cpu_load"), help: "MHz (the fastest core)" },
    HudItemDef { id: "cpu_power", group: "cpu", label: "Power (W)", mango_key: Some("cpu_power"), needs: Some("cpu_load"), help: "watts drawn now" },
    HudItemDef { id: "core_load", group: "cpu", label: "Per-core load", mango_key: Some("core_load"), needs: None, help: "one line per core (tall)" },
    HudItemDef { id: "ram", group: "mem", label: "RAM", mango_key: Some("ram"), needs: None, help: "used system memory" },
    HudItemDef { id: "swap", group: "mem", label: "Swap", mango_key: Some("swap"), needs: Some("ram"), help: "used swap, in the RAM row" },
    HudItemDef { id: "present_mode", group: "session", label: "V-Sync state", mango_key: Some("present_mode"), needs: None, help: "how frames reach the screen (FIFO = V-Sync)" },
    HudItemDef { id: "resolution", group: "session", label: "Resolution", mango_key: Some("resolution"), needs: None, help: "the game's picture size" },
    HudItemDef { id: "api", group: "session", label: "Graphics API + version", mango_key: Some("engine_version"), needs: None, help: "Vulkan / OpenGL, translation layer version" },
    HudItemDef { id: "driver", group: "session", label: "Driver version", mango_key: Some("vulkan_driver"), needs: None, help: "the graphics driver" },
    HudItemDef { id: "wine", group: "session", label: "Wine / Proton version", mango_key: Some("wine"), needs: None, help: "for games run through Wine or Proton" },
    HudItemDef { id: "time", group: "session", label: "Clock", mango_key: Some("time"), needs: None, help: "the time of day" },
    HudItemDef { id: "battery", group: "session", label: "Battery", mango_key: Some("battery"), needs: None, help: "charge on a laptop" },
    HudItemDef { id: "network", group: "session", label: "Network traffic", mango_key: Some("network"), needs: None, help: "upload / download (off in every preset)" },
    HudItemDef { id: "g_gpu_load", group: "history", label: "GPU load", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_gpu_temp", group: "history", label: "GPU temperature", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_gpu_clock", group: "history", label: "GPU core clock", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_gpu_mem_clock", group: "history", label: "GPU memory clock", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_cpu_load", group: "history", label: "CPU load", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_cpu_temp", group: "history", label: "CPU temperature", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_vram", group: "history", label: "Video memory", mango_key: None, needs: None, help: "a small history graph" },
    HudItemDef { id: "g_ram", group: "history", label: "RAM", mango_key: None, needs: None, help: "a small history graph" },
];

pub const PRO_ITEMS: &[&str] = &[
    "fps", "avg", "low1", "low01", "frametime", "frame_graph", "gpu_load", "gpu_temp", "gpu_power",
    "vram", "throttling", "cpu_load", "cpu_temp", "ram",
];

pub const DETAILED_EXTRA: &[&str] = &[
    "fps_limit", "gpu_clock", "gpu_hotspot", "gpu_fan", "gpu_mem_clock", "cpu_clock",
    "present_mode", "resolution", "api", "time", "g_gpu_load", "g_gpu_temp", "g_cpu_load",
];

pub const CLASSIC: &[(&str, &str)] = &[
    ("battery_color", "FF9078"),
    ("cpu_color", "38BDF8"),
    ("engine_color", "FB7185"),
    ("frametime_color", "22D3EE"),
    ("gpu_color", "2ECC71"),
    ("io_color", "A491D3"),
    ("network_color", "E07B85"),
    ("ram_color", "C084FC"),
    ("vram_color", "F59E0B"),
    ("wine_color", "FB7185"),
];

pub const ENV_PRESETS: &[&str] = &["current", "minimal", "pro", "detailed", "custom"];

#[derive(Debug, Clone)]
pub struct HudModel {
    pub preset: String,
    pub items: HashSet<String>,
    pub hud_position: String,
    pub hud_offset_x: i64,
    pub hud_offset_y: i64,
    pub hud_scale: i64,
    pub hud_opacity: i64,
    pub hud_backdrop: String,
    pub hud_layout: String,
    pub hud_outline: bool,
    pub hud_labels: String,
    pub hud_compact: bool,
    pub hud_text_colour: String,
    pub hud_start: String,
    pub hud_sampling_ms: i64,
}

impl HudModel {
    pub fn from_settings(s: &OverlaySettings) -> Self {
        let mut items = HashSet::new();
        let (scale, opacity, layout, outline, labels, compact) = match s.hud_preset.as_str() {
            "minimal" => {
                items.insert("fps".to_string());
                (80, 30, "vertical".to_string(), true, "plain".to_string(), true)
            }
            "pro" => {
                for &i in PRO_ITEMS {
                    items.insert(i.to_string());
                }
                (100, 40, "vertical".to_string(), true, "classic".to_string(), false)
            }
            "detailed" => {
                for &i in PRO_ITEMS.iter().chain(DETAILED_EXTRA.iter()) {
                    items.insert(i.to_string());
                }
                (85, 55, "vertical".to_string(), true, "classic".to_string(), false)
            }
            _ => {
                for part in s.hud_items.split(',') {
                    let p = part.trim();
                    if ITEMS.iter().any(|d| d.id == p) {
                        items.insert(p.to_string());
                    }
                }
                (
                    s.hud_scale,
                    s.hud_opacity,
                    s.hud_layout.clone(),
                    s.hud_outline,
                    s.hud_labels.clone(),
                    s.hud_compact,
                )
            }
        };
        Self {
            preset: s.hud_preset.clone(),
            items,
            hud_position: s.hud_position.clone(),
            hud_offset_x: s.hud_offset_x,
            hud_offset_y: s.hud_offset_y,
            hud_scale: scale,
            hud_opacity: opacity,
            hud_backdrop: s.hud_backdrop.clone(),
            hud_layout: layout,
            hud_outline: outline,
            hud_labels: labels,
            hud_compact: compact,
            hud_text_colour: s.hud_text_colour.clone(),
            hud_start: s.hud_start.clone(),
            hud_sampling_ms: s.hud_sampling_ms,
        }
    }
}

pub fn probe_caps() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let has_bat = fs::read_dir("/sys/class/power_supply")
        .ok()
        .map(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("BAT"))
        })
        .unwrap_or(false);
    if !has_bat {
        out.insert(
            "battery".into(),
            i18n::tr("no battery (a desktop computer)").to_string(),
        );
    }
    if let Ok(swaps) = fs::read_to_string("/proc/swaps") {
        if swaps.lines().count() < 2 {
            out.insert("swap".into(), i18n::tr("no swap is set up").to_string());
        }
    }
    let mut hwmon_names = HashSet::new();
    if let Ok(rd) = fs::read_dir("/sys/class/hwmon") {
        for e in rd.flatten() {
            if let Ok(n) = fs::read_to_string(e.path().join("name")) {
                hwmon_names.insert(n.trim().to_string());
            }
        }
    }
    let has_cpu_temp = ["k10temp", "coretemp", "zenpower", "cpu_thermal", "acpitz"]
        .iter()
        .any(|k| hwmon_names.contains(*k));
    if !has_cpu_temp {
        let msg = i18n::tr("no processor temperature sensor found").to_string();
        out.insert("cpu_temp".into(), msg.clone());
        out.insert("g_cpu_temp".into(), msg);
    }
    let has_cpu_power = ["zenpower", "amd_energy", "zenergy"]
        .iter()
        .any(|k| hwmon_names.contains(*k))
        || fs::read_to_string("/sys/class/powercap/intel-rapl:0/energy_uj").is_ok();
    if !has_cpu_power {
        out.insert(
            "cpu_power".into(),
            i18n::tr("the processor's energy counter can be read only as root").to_string(),
        );
    }
    if Path::new("/proc/driver/nvidia/version").exists() {
        let msg = i18n::tr("this card's driver does not report it").to_string();
        out.insert("gpu_hotspot".into(), msg.clone());
        out.insert("gpu_mem_temp".into(), msg);
    }
    out
}

pub fn shown_items(m: &HudModel, caps: &BTreeMap<String, String>) -> Vec<&'static str> {
    let have: HashSet<&str> = m
        .items
        .iter()
        .map(String::as_str)
        .filter(|i| !caps.contains_key(*i))
        .collect();
    let mut out = Vec::new();
    for def in ITEMS {
        if !have.contains(def.id) {
            continue;
        }
        let mut chain = def.needs;
        let mut ok = true;
        while let Some(req) = chain {
            if !have.contains(req) {
                ok = false;
                break;
            }
            chain = ITEMS.iter().find(|d| d.id == req).and_then(|d| d.needs);
        }
        if ok {
            out.push(def.id);
        }
    }
    out
}

fn hex_upper(c: &str) -> String {
    c.trim_start_matches('#').to_ascii_uppercase()
}

pub fn mango_lines(s: &OverlaySettings, caps: &BTreeMap<String, String>, factor: f32) -> Vec<String> {
    let m = HudModel::from_settings(s);
    let on_vec = shown_items(&m, caps);
    let on: HashSet<&str> = on_vec.iter().copied().collect();
    let mut out = Vec::new();
    for def in ITEMS {
        if let Some(key) = def.mango_key {
            if on.contains(def.id) {
                out.push(key.to_string());
            } else if def.id != "network" {
                out.push(format!("{key}=0"));
            }
        }
    }
    let metrics: Vec<&str> = [("avg", "avg"), ("low1", "0.01"), ("low01", "0.001")]
        .iter()
        .filter(|(id, _)| on.contains(*id))
        .map(|(_, v)| *v)
        .collect();
    if !metrics.is_empty() {
        out.push(format!("fps_metrics={}", metrics.join(",")));
    }
    let graphs: Vec<&str> = [
        ("g_gpu_load", "gpu_load"),
        ("g_cpu_load", "cpu_load"),
        ("g_gpu_clock", "gpu_core_clock"),
        ("g_gpu_mem_clock", "gpu_mem_clock"),
        ("g_vram", "vram"),
        ("g_ram", "ram"),
        ("g_cpu_temp", "cpu_temp"),
        ("g_gpu_temp", "gpu_temp"),
    ]
    .iter()
    .filter(|(id, _)| on.contains(*id))
    .map(|(_, v)| *v)
    .collect();
    if !graphs.is_empty() {
        out.push(format!("graphs={}", graphs.join(",")));
    }
    out.push(format!("fps_sampling_period={}", m.hud_sampling_ms));
    out.push(format!("position={}", m.hud_position));
    if m.hud_offset_x > 0 {
        out.push(format!("offset_x={}", m.hud_offset_x));
    }
    if m.hud_offset_y > 0 {
        out.push(format!("offset_y={}", m.hud_offset_y));
    }
    out.push(format!(
        "font_size={}",
        (24.0 * factor.max(1.0)).round().max(12.0) as i32
    ));
    out.push(format!("font_scale={:.2}", (m.hud_scale as f32) / 100.0));
    let bg_alpha = if settings::is_transparent_backdrop(&m.hud_backdrop) {
        0.0
    } else {
        (m.hud_opacity as f32) / 100.0
    };
    out.push(format!("background_alpha={bg_alpha:.2}"));
    out.push(if m.hud_outline {
        "text_outline".into()
    } else {
        "text_outline=0".into()
    });
    if on.len() == 1 && on.contains("fps") {
        out.push("fps_only".into());
    }
    if m.hud_compact {
        out.push("hud_compact".into());
        out.push("engine_short_names".into());
    } else {
        out.push("hud_compact=0".into());
    }
    out.push(if m.hud_layout == "horizontal" {
        "horizontal".into()
    } else {
        "horizontal=0".into()
    });
    let text_hex = hex_upper(&m.hud_text_colour);
    let accent_hex = hex_upper(&theme::current_theme().accent);
    out.push(format!("text_color={text_hex}"));
    for &(k, classic_v) in CLASSIC {
        let val = match m.hud_labels.as_str() {
            "accent" => accent_hex.as_str(),
            "plain" => text_hex.as_str(),
            _ => classic_v,
        };
        out.push(format!("{k}={val}"));
    }
    if m.hud_labels == "classic" && (on.contains("fps") || !metrics.is_empty()) {
        out.push("fps_color=E63946,F59E0B,2ECC71".into());
        out.push("fps_value=30,60".into());
        out.push("fps_color_change".into());
    }
    out.push("round_corners=4".into());
    if m.hud_start == "hidden" {
        out.push("no_display".into());
    } else {
        out.push("no_display=0".into());
    }
    out
}

pub fn block_lines_with_helper(s: &OverlaySettings, key_helper: bool) -> Vec<String> {
    let caps = probe_caps();
    let mut out = mango_lines(s, &caps, 2.0);
    // When our global hotkey listener or `--key-helper` handles Alt+R (off -> minimal -> full -> off),
    // omit toggle_hud so MangoHud does not double-toggle `no_display` before inotify reloads.
    if !s.hotkeys_enabled && !key_helper {
        let kf = settings::mango_key(&s.key_for("fps"));
        if !kf.is_empty() {
            out.push(format!("toggle_hud={kf}"));
        }
    }
    let kr = settings::mango_key(&s.key_for("hud_reset"));
    if !kr.is_empty() {
        out.push(format!("reset_fps_metrics={kr}"));
    }
    let kb = settings::mango_key(&s.key_for("bench"));
    if !kb.is_empty() {
        out.push(format!("toggle_logging={kb}"));
    }
    out.push(format!(
        "output_folder={}",
        settings::bench_root().join("logs").display()
    ));
    out
}

pub fn block_lines(s: &OverlaySettings) -> Vec<String> {
    block_lines_with_helper(s, settings::key_helper_active())
}

pub fn env_line(s: &OverlaySettings, preset: &str) -> Result<String, String> {
    if !ENV_PRESETS.contains(&preset) {
        return Err(format!(
            "unknown preset {:?} (one of: {})",
            preset,
            ENV_PRESETS.join(", ")
        ));
    }
    let mut s2 = s.clone();
    if preset != "current" {
        s2.hud_preset = preset.to_string();
    }
    let caps = probe_caps();
    let never = [
        "no_display",
        "toggle_hud",
        "reset_fps_metrics",
        "toggle_logging",
        "output_folder",
        "fps_limit",
        "vsync",
        "gl_vsync",
    ];
    let flags = [
        "fps_only",
        "hud_compact",
        "engine_short_names",
        "horizontal",
        "text_outline",
        "fps_color_change",
    ];
    let mut out = vec!["read_cfg".to_string()];
    let mut seen = HashSet::new();
    for ln in mango_lines(&s2, &caps, 2.0) {
        let (k, rest) = match ln.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (ln.as_str(), None),
        };
        if never.contains(&k) {
            continue;
        }
        seen.insert(k.to_string());
        if let Some(v) = rest {
            out.push(format!("{k}={}", v.replace(',', "+")));
        } else {
            out.push(k.to_string());
        }
    }
    for f in flags {
        if !seen.contains(f) {
            out.push(format!("{f}=0"));
        }
    }
    Ok(out.join(","))
}

pub fn hud_json(s: &OverlaySettings) -> Value {
    let caps = probe_caps();
    let m = HudModel::from_settings(s);
    let on = shown_items(&m, &caps);
    json!({
        "preset": m.preset,
        "items": on,
        "look": {
            "hud_scale": m.hud_scale,
            "hud_opacity": m.hud_opacity,
            "hud_backdrop": m.hud_backdrop,
            "hud_layout": m.hud_layout,
            "hud_outline": m.hud_outline,
            "hud_labels": m.hud_labels,
            "hud_compact": m.hud_compact,
        },
        "position": m.hud_position,
        "start": m.hud_start,
        "unavailable": caps,
        "file": settings::mango_conf_path().to_string_lossy(),
        "lines": block_lines(s),
    })
}

pub fn hud_items_json(s: &OverlaySettings) -> Value {
    let caps = probe_caps();
    let m = HudModel::from_settings(s);
    let on: HashSet<&str> = shown_items(&m, &caps).into_iter().collect();
    let arr: Vec<Value> = ITEMS
        .iter()
        .map(|d| {
            json!({
                "item": d.id,
                "group": d.group,
                "label": i18n::tr(d.label),
                "chosen": m.items.contains(d.id),
                "shown": on.contains(d.id),
                "unavailable": caps.get(d.id),
                "needs": d.needs,
                "help": i18n::tr(d.help),
            })
        })
        .collect();
    Value::Array(arr)
}

pub fn hotkeys_json(s: &OverlaySettings) -> Value {
    let arr: Vec<Value> = HOTKEY_ACTIONS
        .iter()
        .map(|&a| {
            let key = s.key_for(a);
            let where_txt = if matches!(a, "fps" | "hud_reset") {
                i18n::tr("in the game (MangoHud)")
            } else {
                i18n::tr("raw key watcher (also over full-screen games)")
            };
            json!({
                "action": a,
                "key": key,
                "enabled": s.hotkeys_enabled,
                "label": format!("{}: {}", i18n::tr("NFUA Overlay"), settings::hotkey_help(a)),
                "where": where_txt,
            })
        })
        .collect();
    Value::Array(arr)
}

pub fn launch_option() -> &'static str {
    "MANGOHUD=1 MANGOHUD_CONFIG=read_cfg %command%"
}
