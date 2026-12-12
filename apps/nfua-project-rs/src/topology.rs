//! Display topology query, choice detection, planning, and safe mockable `xrandr` execution.
//!
//! Matches the exact semantics of `nfua-settings/project.py` and `nfua-settings/display.py`:
//! - Queries connected displays via `xrandr --verbose --current` (or `--verbose` on Detect)
//! - Honors `NFUA_PROJECT_XRANDR` executable override for 100% safe isolated testing
//! - Honors `NFUA_PROJECT_DRYRUN=1` to plan without mutating display state
//! - Persists `main` and `main_mode` in `~/.config/nfua/settings/project.json`

use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use nfua_common_rs::display_hz::{mode_refresh_hz, sane_hz};
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Map, Value};
use x11rb::protocol::randr::{self, Connection as RandrConnection};
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

pub const CHOICES: [&str; 4] = ["pc", "duplicate", "extend", "second"];
pub const VRR_OFF_TOKEN: &str = "AllowGSYNCCompatible=Off";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackend {
    Nvidia,
    Xrandr,
}

impl DisplayBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Xrandr => "xrandr",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevertPayload {
    NvidiaMetaMode(String),
    XrandrArgs(Vec<String>),
}

pub fn choice_title(choice: &str) -> &'static str {
    match choice {
        "pc" => i18n::tr("PC screen only"),
        "duplicate" => i18n::tr("Duplicate"),
        "extend" => i18n::tr("Extend"),
        "second" => i18n::tr("Second screen only"),
        _ => "",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModeInfo {
    pub w: u32,
    pub h: u32,
    pub rate: f64,
    pub current: bool,
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputInfo {
    pub output: String,
    pub primary: bool,
    pub rotation: String,
    pub x: i32,
    pub y: i32,
    pub modes: Vec<ModeInfo>,
    pub current: Option<ModeInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct TopologySnapshot {
    pub outs: Vec<OutputInfo>,
    pub main: Option<String>,
    pub choice: Option<String>,
    pub rate_output: Option<String>,
    pub rate_mode: Option<(u32, u32)>,
    pub current_rate: Option<i32>,
    pub rates: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub output: String,
    pub w: u32,
    pub h: u32,
    pub r: i32,
    pub x: i32,
    pub y: i32,
    pub vin: Option<(u32, u32)>,
    pub rotation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Same,
    Applied {
        backend: DisplayBackend,
        command: Vec<String>,
        revert: RevertPayload,
    },
}

/// Whole-number refresh rate matching `display.clean_rate`: within 0.05 Hz, or 0.01 % of the
/// rate on fast panels (a 1000.08 Hz mode is a clean 1000). Corrupt rates give `None`.
pub fn clean_rate(rate: f64) -> Option<i32> {
    if !sane_hz(rate) {
        return None;
    }
    let r = rate.round() as i32;
    if r > 0 && (rate - f64::from(r)).abs() <= 0.05_f64.max(rate * 1e-4) {
        Some(r)
    } else {
        None
    }
}

/// Parse `xrandr --verbose` (or compact `xrandr`) output into sorted connected outputs.
pub fn parse_xrandr_verbose(text: &str) -> Vec<OutputInfo> {
    let mut outs: Vec<OutputInfo> = Vec::new();
    let mut cur_idx: Option<usize> = None;
    let mut pending_mode: Option<(u32, u32, bool, bool, bool)> = None; // w, h, interlaced, cur, pref

    for line in text.lines() {
        // Output header: "<NAME> connected|disconnected ..."
        if !line.starts_with(' ') && !line.starts_with('\t') {
            pending_mode = None;
            cur_idx = None;
            let mut toks = line.split_whitespace();
            let Some(name) = toks.next() else { continue };
            let Some(status) = toks.next() else { continue };
            if status != "connected" {
                continue;
            }
            let rest_tokens: Vec<&str> = toks.collect();
            let mut primary = false;
            let mut x = 0i32;
            let mut y = 0i32;
            let mut rotation = "normal".to_string();

            for (idx, &tok) in rest_tokens.iter().enumerate() {
                if tok == "primary" {
                    primary = true;
                } else if let Some((gx, gy)) = parse_geom_pos(tok) {
                    x = gx;
                    y = gy;
                } else if matches!(tok, "normal" | "left" | "inverted" | "right") {
                    // Check if next token starts with '(' (rotation list "(normal left ...)")
                    if rest_tokens
                        .get(idx + 1)
                        .is_some_and(|n| n.starts_with('('))
                    {
                        rotation = tok.to_string();
                    }
                }
            }

            outs.push(OutputInfo {
                output: name.to_string(),
                primary,
                rotation,
                x,
                y,
                modes: Vec::new(),
                current: None,
            });
            cur_idx = Some(outs.len() - 1);
            continue;
        }

        let Some(oi) = cur_idx else { continue };

        // Verbose mode header line: "  3840x2160 (0x1b7) 1488.000MHz +HSync +VSync *current +preferred"
        if line.starts_with("  ") && !line.starts_with("   ") {
            let toks: Vec<&str> = line.split_whitespace().collect();
            if toks.len() >= 3 && toks[1].starts_with("(0x") {
                if let Some((w, h, interlaced)) = parse_wh_token(toks[0]) {
                    let is_cur = toks.contains(&"*current");
                    let is_pref = toks.contains(&"+preferred");
                    pending_mode = Some((w, h, interlaced, is_cur, is_pref));
                    continue;
                }
            }
        }

        // Verbose vertical timing line: "        v: height 2160 ... clock 160.00Hz"
        if let Some((w, h, interlaced, is_cur, is_pref)) = pending_mode {
            let trimmed = line.trim_start();
            if trimmed.starts_with("v:") {
                if let Some(rate) = parse_clock_hz(trimmed) {
                    if !interlaced {
                        outs[oi].modes.push(ModeInfo {
                            w,
                            h,
                            rate,
                            current: is_cur,
                            preferred: is_pref,
                        });
                    }
                    pending_mode = None;
                    continue;
                }
            }
        }

        // Compact xrandr fallback line: "   3840x2160     160.00*+ 120.00   60.00"
        if line.starts_with("   ") && !line.trim_start().starts_with("h:") && !line.trim_start().starts_with("v:") {
            let toks: Vec<&str> = line.split_whitespace().collect();
            if toks.len() >= 2 {
                if let Some((w, h, interlaced)) = parse_wh_token(toks[0]) {
                    if !interlaced {
                        for &rt in &toks[1..] {
                            let is_cur = rt.contains('*');
                            let is_pref = rt.contains('+');
                            let num = rt.trim_end_matches(['*', '+']);
                            if let Ok(rate) = num.parse::<f64>() {
                                if rate > 0.0 {
                                    outs[oi].modes.push(ModeInfo {
                                        w,
                                        h,
                                        rate,
                                        current: is_cur,
                                        preferred: is_pref,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for o in &mut outs {
        o.current = o.modes.iter().find(|m| m.current).cloned();
    }
    outs.sort_by_key(|o| (o.current.is_none(), !o.primary));
    outs
}

/// One connected display as shown in the flyout header: `HDMI-1: 3840×2160 @ 160 Hz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorBadge {
    pub output: String,
    /// Active mode (`None` = connected but switched off).
    pub mode: Option<(u32, u32)>,
    pub hz: Option<i32>,
    pub primary: bool,
}

impl MonitorBadge {
    pub fn label(&self) -> String {
        match (self.mode, self.hz) {
            (Some((w, h)), Some(hz)) => format!("{}: {w}\u{d7}{h} @ {hz} Hz", self.output),
            (Some((w, h)), None) => format!("{}: {w}\u{d7}{h}", self.output),
            _ => format!("{}: off", self.output),
        }
    }

    pub fn localized_label(&self) -> String {
        match (self.mode, self.hz) {
            (Some((w, h)), Some(hz)) => format!("{}: {w}\u{d7}{h} @ {hz} Hz", self.output),
            (Some((w, h)), None) => format!("{}: {w}\u{d7}{h}", self.output),
            _ => {
                if i18n::current_locale() == "en" {
                    format!("{}: off", self.output)
                } else {
                    format!("{}: {}", self.output, i18n::tr("Off"))
                }
            }
        }
    }
}

/// Badges for every connected output (active, primary first, as `parse_xrandr_verbose` sorts).
/// A rate is rounded to whole Hz (`159.98` -> `160`).
pub fn monitor_badges(outs: &[OutputInfo]) -> Vec<MonitorBadge> {
    outs.iter()
        .map(|o| MonitorBadge {
            output: o.output.clone(),
            mode: o.current.as_ref().map(|m| (m.w, m.h)),
            hz: o
                .current
                .as_ref()
                .filter(|m| m.rate.is_finite() && m.rate > 0.0)
                .map(|m| m.rate.round() as i32),
            primary: o.primary,
        })
        .collect()
}

/// `HDMI-1: 3840×2160 @ 160 Hz · DP-1: 2560×1440 @ 144 Hz` (empty when nothing is connected).
pub fn badge_line(badges: &[MonitorBadge]) -> String {
    badges
        .iter()
        .map(MonitorBadge::label)
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

fn parse_geom_pos(tok: &str) -> Option<(i32, i32)> {
    let (wh, rest) = tok.split_once('+')?;
    let (w, h) = wh.split_once('x')?;
    let _w: u32 = w.parse().ok()?;
    let _h: u32 = h.parse().ok()?;
    let (xs, ys) = rest.split_once('+')?;
    let x: i32 = xs.parse().ok()?;
    let y: i32 = ys.parse().ok()?;
    Some((x, y))
}

/// Largest X11 screen coordinate; anything bigger in `xrandr` output is garbage.
const MAX_X_DIM: u32 = 32767;

fn parse_wh_token(tok: &str) -> Option<(u32, u32, bool)> {
    let (clean, interlaced) = match tok.strip_suffix('i') {
        Some(c) => (c, true),
        None => (tok, false),
    };
    let (ws, hs) = clean.split_once('x')?;
    let w: u32 = ws.parse().ok()?;
    let h: u32 = hs.parse().ok()?;
    if w > 0 && h > 0 && w <= MAX_X_DIM && h <= MAX_X_DIM {
        Some((w, h, interlaced))
    } else {
        None
    }
}

fn parse_clock_hz(line: &str) -> Option<f64> {
    let idx = line.rfind("clock")?;
    let after = line[idx + 5..].trim();
    let hz_tok = after.split_whitespace().next()?;
    let num = hz_tok.strip_suffix("Hz")?;
    num.parse::<f64>().ok()
}

/// RandR mode id -> (width, height, Hz). Interlaced modes are left out (the `xrandr` text parser
/// drops them too) and so are corrupt ones: an unknown rate is never guessed.
fn randr_mode_map(modes: &[randr::ModeInfo]) -> HashMap<u32, (u32, u32, f64)> {
    modes
        .iter()
        .filter(|m| !m.mode_flags.contains(randr::ModeFlag::INTERLACE))
        .filter_map(|m| Some((m.id, (u32::from(m.width), u32::from(m.height), mode_refresh_hz(m)?))))
        .collect()
}

/// Fallback native X11 RandR topology query when `xrandr` binary is unavailable.
pub fn probe_randr_x11(conn: &RustConnection, root: Window) -> Vec<OutputInfo> {
    let mut outs = Vec::new();
    let Ok(res) = randr::get_screen_resources_current(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .ok_or(())
    else {
        return outs;
    };
    let primary_oid = randr::get_output_primary(conn, root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mode_map = randr_mode_map(&res.modes);

    for &oid in &res.outputs {
        let Ok(info) = randr::get_output_info(conn, oid, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            continue;
        };
        if info.connection != RandrConnection::CONNECTED {
            continue;
        }
        let name = String::from_utf8_lossy(&info.name).to_string();
        let mut active_mode_id = 0u32;
        let mut x = 0i32;
        let mut y = 0i32;
        if info.crtc != 0 {
            if let Ok(crtc) = randr::get_crtc_info(conn, info.crtc, res.config_timestamp)
                .ok()
                .and_then(|c| c.reply().ok())
                .ok_or(())
            {
                if crtc.width > 0 && crtc.height > 0 {
                    active_mode_id = crtc.mode;
                    x = i32::from(crtc.x);
                    y = i32::from(crtc.y);
                }
            }
        }
        let mut modes = Vec::new();
        for (idx, &mid) in info.modes.iter().enumerate() {
            if let Some(&(w, h, hz)) = mode_map.get(&mid) {
                modes.push(ModeInfo {
                    w,
                    h,
                    rate: hz,
                    current: active_mode_id != 0 && mid == active_mode_id,
                    preferred: idx < usize::from(info.num_preferred),
                });
            }
        }
        let current = modes.iter().find(|m| m.current).cloned();
        outs.push(OutputInfo {
            output: name,
            primary: oid == primary_oid,
            rotation: "normal".into(),
            x,
            y,
            modes,
            current,
        });
    }
    outs.sort_by_key(|o| (o.current.is_none(), !o.primary));
    outs
}

/// Resolve `xrandr` binary path, honoring `NFUA_PROJECT_XRANDR` test override.
pub fn resolve_xrandr_exe() -> (String, bool) {
    if let Ok(custom) = env::var("NFUA_PROJECT_XRANDR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return (trimmed.to_string(), true);
        }
    }
    ("xrandr".to_string(), false)
}

/// Run `xrandr --verbose [--current]` (or native RandR fallback when unmocked).
pub fn query_outputs(
    probe: bool,
    fallback_x11: Option<(&RustConnection, Window)>,
) -> Result<Vec<OutputInfo>, String> {
    let (exe, is_override) = resolve_xrandr_exe();
    let mut cmd = Command::new(&exe);
    cmd.arg("--verbose");
    if !probe {
        cmd.arg("--current");
    }
    cmd.env("LC_ALL", "C");

    match cmd.output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            Ok(parse_xrandr_verbose(&stdout))
        }
        Ok(out) => {
            let err_txt = String::from_utf8_lossy(&out.stderr);
            let msg = err_txt
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("xrandr failed")
                .trim()
                .to_string();
            if !is_override {
                if let Some((conn, root)) = fallback_x11 {
                    return Ok(probe_randr_x11(conn, root));
                }
            }
            Err(msg)
        }
        Err(e) => {
            if !is_override {
                if let Some((conn, root)) = fallback_x11 {
                    return Ok(probe_randr_x11(conn, root));
                }
            }
            Err(format!("{exe}: {e}"))
        }
    }
}

/// Clean offered resolutions & refresh rates, largest resolution first, highest rate first.
pub fn offered(o: &OutputInfo) -> Vec<((u32, u32), Vec<i32>)> {
    let mut sizes: Vec<(u32, u32)> = o
        .modes
        .iter()
        .map(|m| (m.w, m.h))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    sizes.sort_by(|a, b| {
        let area_a = u64::from(a.0) * u64::from(a.1);
        let area_b = u64::from(b.0) * u64::from(b.1);
        area_b.cmp(&area_a).then_with(|| b.0.cmp(&a.0))
    });

    let mut out = Vec::new();
    for (w, h) in sizes {
        let mut raw_rates: Vec<f64> = o
            .modes
            .iter()
            .filter(|m| m.w == w && m.h == h)
            .map(|m| m.rate)
            .collect();
        raw_rates.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        let mut rs: Vec<i32> = Vec::new();
        for r in raw_rates {
            if let Some(c) = clean_rate(r) {
                if !rs.contains(&c) {
                    rs.push(c);
                }
            }
        }
        if !rs.is_empty() {
            out.push(((w, h), rs));
        }
    }
    out
}

pub fn current_mode(o: &OutputInfo) -> Option<(u32, u32, i32)> {
    let cur = o.current.as_ref()?;
    let r = clean_rate(cur.rate)?;
    Some((cur.w, cur.h, r))
}

pub fn best_mode(o: &OutputInfo) -> Option<(u32, u32, i32)> {
    let off = offered(o);
    let pm = o.modes.iter().find(|m| m.preferred);
    if let Some(p) = pm {
        if let Some(r) = clean_rate(p.rate) {
            return Some((p.w, p.h, r));
        }
        for ((w, h), rs) in &off {
            if (*w, *h) == (p.w, p.h) {
                return Some((*w, *h, rs[0]));
            }
        }
    }
    off.first().map(|((w, h), rs)| (*w, *h, rs[0]))
}

pub fn main_name(outs: &[OutputInfo], state: &Map<String, Value>) -> Option<String> {
    if let Some(saved) = state.get("main").and_then(Value::as_str) {
        if !saved.is_empty() && outs.iter().any(|o| o.output == saved) {
            return Some(saved.to_string());
        }
    }
    if let Some(p) = outs.iter().find(|o| o.current.is_some() && o.primary) {
        return Some(p.output.clone());
    }
    if let Some(l) = outs.iter().find(|o| o.current.is_some()) {
        return Some(l.output.clone());
    }
    outs.first().map(|o| o.output.clone())
}

pub fn choice_of(outs: &[OutputInfo], main: Option<&str>) -> Option<String> {
    if outs.len() < 2 {
        return None;
    }
    let main_str = main?;
    let m = outs.iter().find(|o| o.output == main_str)?;
    let lit_others: Vec<&OutputInfo> = outs
        .iter()
        .filter(|o| o.output != main_str && o.current.is_some())
        .collect();
    if m.current.is_none() {
        return if lit_others.is_empty() {
            None
        } else {
            Some("second".into())
        };
    }
    if lit_others.is_empty() {
        return Some("pc".into());
    }
    if lit_others.iter().all(|o| o.x == m.x && o.y == m.y) {
        Some("duplicate".into())
    } else {
        Some("extend".into())
    }
}

/// Display name, active mode `(w, h)`, active rate, and candidate rates.
pub type RateChoices = (Option<String>, Option<(u32, u32)>, Option<i32>, Vec<i32>);

/// Supported clean refresh rates for the active/main display (1:1 with `project.rate_choices`).
pub fn compute_rate_choices(outs: &[OutputInfo], main: Option<&str>) -> RateChoices {
    let m = main
        .and_then(|mn| outs.iter().find(|o| o.output == mn && o.current.is_some()))
        .or_else(|| outs.iter().find(|o| o.current.is_some()));
    let Some(m) = m else {
        return (None, None, None, Vec::new());
    };
    let Some((w, h, cur_r)) = current_mode(m) else {
        return (Some(m.output.clone()), None, None, Vec::new());
    };
    let off = offered(m);
    let Some((_, rs)) = off.iter().find(|((ow, oh), _)| (*ow, *oh) == (w, h)) else {
        return (Some(m.output.clone()), Some((w, h)), Some(cur_r), Vec::new());
    };
    let mut sorted_r: Vec<i32> = rs.iter().copied().collect::<BTreeSet<_>>().into_iter().collect();
    if sorted_r.len() <= 1 {
        return (Some(m.output.clone()), Some((w, h)), Some(cur_r), Vec::new());
    }
    if sorted_r.len() > MAX_RATE_PILLS {
        sorted_r = pick_rate_pills(&sorted_r, cur_r);
    }
    (Some(m.output.clone()), Some((w, h)), Some(cur_r), sorted_r)
}

/// Most rate pills the flyout ever offers.
pub const MAX_RATE_PILLS: usize = 6;

/// At most [`MAX_RATE_PILLS`] rates out of an ascending list: the current one, the top one, 60 Hz
/// when offered, then the fastest of the rest. The result stays ascending.
pub fn pick_rate_pills(asc: &[i32], cur: i32) -> Vec<i32> {
    if asc.len() <= MAX_RATE_PILLS {
        return asc.to_vec();
    }
    let mut keep = BTreeSet::new();
    if asc.contains(&cur) {
        keep.insert(cur);
    }
    if let Some(&top) = asc.last() {
        keep.insert(top);
    }
    if asc.contains(&60) {
        keep.insert(60);
    }
    for &r in asc.iter().rev() {
        if keep.len() >= MAX_RATE_PILLS {
            break;
        }
        keep.insert(r);
    }
    keep.into_iter().collect()
}

pub fn build_snapshot(
    outs: Vec<OutputInfo>,
    state: &Map<String, Value>,
) -> (TopologySnapshot, Option<Map<String, Value>>) {
    let main = main_name(&outs, state);
    let mut state_patch: Option<Map<String, Value>> = None;
    if let Some(ref main_str) = main {
        if let Some(m) = outs.iter().find(|o| o.output == *main_str) {
            let mode = current_mode(m);
            let old_main = state.get("main").and_then(Value::as_str);
            let old_mode = state.get("main_mode");
            let new_mode_val = mode.map(|(w, h, r)| json!([w, h, r]));
            let changed = old_main != Some(main_str.as_str())
                || (new_mode_val.is_some() && old_mode != new_mode_val.as_ref());
            if changed {
                let mut patch = Map::new();
                patch.insert("main".into(), json!(main_str));
                if let Some(mv) = new_mode_val {
                    patch.insert("main_mode".into(), mv);
                }
                state_patch = Some(patch);
            }
        }
    }
    let choice = choice_of(&outs, main.as_deref());
    let (rate_output, rate_mode, current_rate, rates) =
        compute_rate_choices(&outs, main.as_deref());
    (
        TopologySnapshot {
            outs,
            main,
            choice,
            rate_output,
            rate_mode,
            current_rate,
            rates,
        },
        state_patch,
    )
}

fn main_mode_for(o: &OutputInfo, state: &Map<String, Value>) -> Option<(u32, u32, i32)> {
    if let Some(cur) = current_mode(o) {
        return Some(cur);
    }
    if let Some(arr) = state.get("main_mode").and_then(Value::as_array) {
        if arr.len() == 3 {
            let w = u32::try_from(arr[0].as_u64()?).ok()?;
            let h = u32::try_from(arr[1].as_u64()?).ok()?;
            let r = i32::try_from(arr[2].as_i64()?).ok()?;
            if offered(o)
                .iter()
                .any(|((ow, oh), rs)| (*ow, *oh) == (w, h) && rs.contains(&r))
            {
                return Some((w, h, r));
            }
        }
    }
    best_mode(o)
}

/// Build display plan for a choice (1:1 with `project.plan`).
pub fn plan_choice(
    choice: &str,
    outs: &[OutputInfo],
    main: Option<&str>,
    state: &Map<String, Value>,
) -> Result<Vec<PlanEntry>, String> {
    if !CHOICES.contains(&choice) {
        return Err(format!("not a choice: {choice}"));
    }
    if outs.len() < 2 {
        return Err("Only one display is connected.".into());
    }
    let main_str = main.ok_or_else(|| "no main display found".to_string())?;
    let m = outs
        .iter()
        .find(|o| o.output == main_str)
        .ok_or_else(|| format!("the main screen {main_str} is not connected"))?;
    let others: Vec<&OutputInfo> = outs.iter().filter(|o| o.output != main_str).collect();
    let mm = main_mode_for(m, state);
    if mm.is_none() && choice != "second" {
        return Err(format!("{main_str} offers no mode with a clean refresh rate"));
    }

    let mk = |o: &OutputInfo, (w, h, r): (u32, u32, i32), x: i32| PlanEntry {
        output: o.output.clone(),
        w,
        h,
        r,
        x,
        y: 0,
        vin: None,
        rotation: o.rotation.clone(),
    };

    if choice == "pc" {
        return Ok(vec![mk(m, mm.unwrap(), 0)]);
    }
    if choice == "duplicate" {
        let mm = mm.unwrap();
        let mut plan = vec![mk(m, mm, 0)];
        for o in others {
            let same = offered(o)
                .into_iter()
                .find(|((w, h), _)| (*w, *h) == (mm.0, mm.1))
                .map(|(_, rs)| rs[0]);
            if let Some(sr) = same {
                plan.push(mk(o, (mm.0, mm.1, sr), 0));
            } else {
                let b = best_mode(o).ok_or_else(|| {
                    format!("{} offers no mode with a clean refresh rate", o.output)
                })?;
                let mut e = mk(o, b, 0);
                e.vin = Some((mm.0, mm.1));
                plan.push(e);
            }
        }
        return Ok(plan);
    }

    let mut plan = Vec::new();
    let mut x = 0i32;
    if choice == "extend" {
        let mm = mm.unwrap();
        let e = mk(m, mm, 0);
        x = if matches!(e.rotation.as_str(), "left" | "right") {
            mm.1 as i32
        } else {
            mm.0 as i32
        };
        plan.push(e);
    }
    for o in others {
        let b = best_mode(o)
            .ok_or_else(|| format!("{} offers no mode with a clean refresh rate", o.output))?;
        let e = mk(o, b, x);
        let step = if matches!(e.rotation.as_str(), "left" | "right") {
            b.1
        } else {
            b.0
        };
        x = x.saturating_add(i32::try_from(step).unwrap_or(i32::MAX));
        plan.push(e);
    }
    Ok(plan)
}

fn exact_rate_of(o: &OutputInfo, w: u32, h: u32, r: i32) -> f64 {
    for m in &o.modes {
        if m.w == w && m.h == h && clean_rate(m.rate) == Some(r) {
            return m.rate;
        }
    }
    f64::from(r)
}

/// Convert a plan into `xrandr` CLI arguments (1:1 with `project.xrandr_args_of`).
pub fn xrandr_args_of(plan: &[PlanEntry], outs: &[OutputInfo], main: Option<&str>) -> Vec<String> {
    let by: HashMap<&str, &OutputInfo> = outs.iter().map(|o| (o.output.as_str(), o)).collect();
    let names: Vec<&str> = plan.iter().map(|e| e.output.as_str()).collect();
    let main_in_plan = main.is_some_and(|m| names.contains(&m));
    let mut args = Vec::new();

    for (idx, e) in plan.iter().enumerate() {
        let rate = by
            .get(e.output.as_str())
            .map(|o| exact_rate_of(o, e.w, e.h, e.r))
            .unwrap_or_else(|| f64::from(e.r));
        args.extend([
            "--output".into(),
            e.output.clone(),
            "--mode".into(),
            format!("{}x{}", e.w, e.h),
            "--rate".into(),
            format!("{rate:.2}"),
            "--pos".into(),
            format!("{}x{}", e.x, e.y),
        ]);
        if matches!(e.rotation.as_str(), "left" | "right" | "inverted") {
            args.extend(["--rotate".into(), e.rotation.clone()]);
        }
        if let Some((vw, vh)) = e.vin {
            args.extend(["--scale-from".into(), format!("{vw}x{vh}")]);
        }
        if main == Some(e.output.as_str()) || (!main_in_plan && idx == 0) {
            args.push("--primary".into());
        }
    }
    for o in outs {
        if !names.contains(&o.output.as_str()) {
            args.extend(["--output".into(), o.output.clone(), "--off".into()]);
        }
    }
    args
}

/// Capture the current display topology as one `xrandr` command (exact parity with `display.xrandr_now`).
pub fn xrandr_now_args(outs: &[OutputInfo]) -> Vec<String> {
    let mut args = Vec::new();
    for o in outs {
        if let Some(ref c) = o.current {
            args.extend([
                "--output".into(),
                o.output.clone(),
                "--mode".into(),
                format!("{}x{}", c.w, c.h),
                "--rate".into(),
                format!("{:.2}", c.rate),
                "--pos".into(),
                format!("{}x{}", o.x, o.y),
            ]);
            if matches!(o.rotation.as_str(), "left" | "right" | "inverted") {
                args.extend(["--rotate".into(), o.rotation.clone()]);
            }
            if o.primary {
                args.push("--primary".into());
            }
        } else {
            args.extend(["--output".into(), o.output.clone(), "--off".into()]);
        }
    }
    args
}

// ---------------------------------------------------------------- NVIDIA MetaMode backend

/// Resolve `nvidia-settings` binary path, honoring `NFUA_PROJECT_NVIDIA_SETTINGS` override.
pub fn resolve_nvidia_settings_exe() -> (String, bool) {
    if let Ok(custom) = env::var("NFUA_PROJECT_NVIDIA_SETTINGS") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return (trimmed.to_string(), true);
        }
    }
    ("nvidia-settings".to_string(), false)
}

/// True when the active kernel driver is NVIDIA (or mocked via `NFUA_PROJECT_NVIDIA_SETTINGS`).
pub fn nvidia_driver_active() -> bool {
    if resolve_nvidia_settings_exe().1 {
        return true;
    }
    // If xrandr is explicitly mocked in tests without mocking nvidia-settings, stay on xrandr.
    if resolve_xrandr_exe().1 {
        return false;
    }
    if let Ok(mut rd) = fs::read_dir("/proc/driver/nvidia/gpus") {
        if rd.next().is_some() {
            return true;
        }
    }
    if let Ok(rd) = fs::read_dir("/sys/bus/pci/drivers/nvidia") {
        for ent in rd.flatten() {
            let name = ent.file_name();
            let s = name.to_string_lossy();
            if s.contains(':') {
                return true;
            }
        }
    }
    false
}

fn run_nvidia_settings(args: &[&str]) -> Result<String, String> {
    if !nvidia_driver_active() {
        return Err("no NVIDIA driver is active".into());
    }
    let (exe, _) = resolve_nvidia_settings_exe();
    let out = Command::new(&exe)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("{exe}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() || stdout.contains("ERROR") || stderr.contains("ERROR") {
        let combined = if !stderr.trim().is_empty() {
            stderr
        } else {
            stdout
        };
        let msg = combined
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("nvidia-settings failed")
            .trim()
            .to_string();
        return Err(msg);
    }
    Ok(stdout)
}

/// Query a terse attribute from `nvidia-settings -t -q <attr>`.
pub fn nv_query(attr: &str) -> Option<String> {
    let out = run_nvidia_settings(&["-t", "-q", attr]).ok()?;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Detect whether the active display backend is NVIDIA (`CurrentMetaMode`) or `xrandr`.
pub fn detect_backend() -> DisplayBackend {
    if nvidia_driver_active() && nv_query("CurrentMetaMode").is_some() {
        DisplayBackend::Nvidia
    } else {
        DisplayBackend::Xrandr
    }
}

/// Read the active metamode string stripped of any `id=..., source=... ::` header.
pub fn query_current_metamode() -> Result<String, String> {
    let v = nv_query("CurrentMetaMode")
        .ok_or_else(|| "nvidia-settings does not give CurrentMetaMode".to_string())?;
    Ok(strip_metamode_header(&v))
}

pub fn strip_metamode_header(raw: &str) -> String {
    if let Some((_, rhs)) = raw.split_once("::") {
        rhs.trim().to_string()
    } else {
        raw.trim().to_string()
    }
}

/// Query `{driver alias -> connector name}` from `nvidia-settings -q dpys`.
pub fn query_dpy_aliases() -> HashMap<String, String> {
    let Ok(out) = run_nvidia_settings(&["-q", "dpys"]) else {
        return HashMap::new();
    };
    parse_dpy_aliases(&out)
}

pub fn parse_dpy_aliases(text: &str) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') && line.contains("[dpy:") {
            if let (Some(lp), Some(rp)) = (line.rfind('('), line.rfind(')')) {
                if rp > lp + 1 {
                    let conn = line[lp + 1..rp].trim().to_string();
                    if !conn.is_empty() {
                        names.insert(conn.clone(), conn.clone());
                        cur = Some(conn);
                        continue;
                    }
                }
            }
        }
        if line.starts_with("      ") {
            let tok = line.trim();
            if !tok.is_empty()
                && !tok.contains(' ')
                && !matches!(tok, "DFP" | "CRT" | "TV")
            {
                if let Some(ref c) = cur {
                    names.insert(tok.to_string(), c.clone());
                }
            }
        }
    }
    names
}

/// Split a metamode string into per-display entries at top-level commas outside `{...}`.
pub fn meta_entries(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for ch in text.chars() {
        match ch {
            '{' => {
                depth += 1;
                cur.push(ch);
            }
            '}' => {
                depth = (depth - 1).max(0);
                cur.push(ch);
            }
            ',' if depth == 0 => {
                let s = cur.trim();
                if !s.is_empty() {
                    out.push(s.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let s = cur.trim();
    if !s.is_empty() {
        out.push(s.to_string());
    }
    out
}

pub fn metamode_dpy(entry: &str) -> Option<&str> {
    let (lhs, _) = entry.split_once(':')?;
    let name = lhs.trim();
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        Some(name)
    } else {
        None
    }
}

pub fn same_display_names(name: &str, aliases: &HashMap<String, String>) -> HashSet<String> {
    let conn = aliases
        .get(name)
        .map(String::as_str)
        .unwrap_or(name);
    let mut set = HashSet::new();
    set.insert(name.to_string());
    set.insert(conn.to_string());
    for (k, v) in aliases {
        if v == conn {
            set.insert(k.clone());
        }
    }
    set
}

fn norm_rotation(rot: Option<&str>) -> Option<String> {
    let r = rot?.trim();
    let low = r.to_ascii_lowercase();
    match low.as_str() {
        "" | "normal" | "0" | "none" => None,
        "left" | "right" | "inverted" => Some(low),
        "90" | "180" | "270" => Some(r.to_string()),
        _ => None,
    }
}

fn is_portrait_rotation(rot: Option<&str>) -> bool {
    matches!(
        rot.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("left" | "right" | "90" | "270")
    )
}

#[derive(Debug, Clone, Default)]
pub struct MetaOptions {
    pub rotation: Option<String>,
    pub vrr: Option<String>,
    pub extras: Vec<String>,
}

pub fn parse_meta_options(entry: &str) -> MetaOptions {
    let mut opts = MetaOptions::default();
    let (Some(lb), Some(rb)) = (entry.find('{'), entry.rfind('}')) else {
        return opts;
    };
    if rb <= lb {
        return opts;
    }
    for raw in entry[lb + 1..rb].split(',') {
        let tok = raw.trim();
        if tok.is_empty() {
            continue;
        }
        if let Some((k, v)) = tok.split_once('=') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim();
            match kl.as_str() {
                "rotation" => opts.rotation = norm_rotation(Some(vl)),
                "allowgsynccompatible" => {
                    opts.vrr = Some(if vl.eq_ignore_ascii_case("on") {
                        "AllowGSYNCCompatible=On".to_string()
                    } else {
                        VRR_OFF_TOKEN.to_string()
                    });
                }
                "viewportin" | "viewportout" => {}
                _ => opts.extras.push(tok.to_string()),
            }
        } else {
            opts.extras.push(tok.to_string());
        }
    }
    opts
}

fn xorg_vrr_blocked() -> bool {
    let dir = Path::new("/etc/X11/xorg.conf.d");
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.contains("no-gsync") {
            continue;
        }
        if let Ok(content) = fs::read_to_string(ent.path()) {
            for line in content.lines() {
                let code = line.split('#').next().unwrap_or("").trim();
                if !code.is_empty()
                    && code
                        .to_ascii_lowercase()
                        .contains("allowgsynccompatible=off")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn load_vrr_pref() -> Option<bool> {
    let p = paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("settings")
        .join("display-vrr.json");
    let text = fs::read_to_string(p).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    val.get("vrr").and_then(Value::as_bool)
}

fn vrr_block_required() -> bool {
    match load_vrr_pref() {
        Some(false) => true,
        Some(true) => false,
        None => xorg_vrr_blocked(),
    }
}

pub fn vrr_metamode_token(live_entry: Option<&str>) -> Option<String> {
    match load_vrr_pref() {
        Some(false) => return Some(VRR_OFF_TOKEN.to_string()),
        Some(true) => return Some("AllowGSYNCCompatible=On".to_string()),
        None => {}
    }
    if let Some(entry) = live_entry {
        let opts = parse_meta_options(entry);
        if let Some(v) = opts.vrr {
            return Some(v);
        }
    }
    if xorg_vrr_blocked() {
        return Some(VRR_OFF_TOKEN.to_string());
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn metamode_for(
    w: u32,
    h: u32,
    r: i32,
    dpy: &str,
    x: i32,
    y: i32,
    rotation: Option<&str>,
    vin: Option<(u32, u32)>,
    token: Option<&str>,
    extras: &[String],
) -> String {
    let rot = norm_rotation(rotation);
    let (vw, vh) = match vin {
        Some((a, b)) => (a, b),
        None => {
            if is_portrait_rotation(rot.as_deref()) {
                (h, w)
            } else {
                (w, h)
            }
        }
    };
    let mut opts = vec![
        format!("ViewPortIn={vw}x{vh}"),
        format!("ViewPortOut={w}x{h}+0+0"),
    ];
    if let Some(ref rot_s) = rot {
        opts.push(format!("Rotation={rot_s}"));
    }
    if let Some(tok) = token {
        if !tok.is_empty() {
            opts.push(tok.to_string());
        }
    }
    for ex in extras {
        if !ex.is_empty() {
            opts.push(ex.clone());
        }
    }
    format!(
        "{dpy}: {w}x{h}_{r} @{vw}x{vh} +{x}+{y} {{{}}}",
        opts.join(", ")
    )
}

/// Convert a projection plan into a single NVIDIA `CurrentMetaMode` string,
/// preserving rotation, portrait ViewPortIn, extra driver flags, and VRR policy.
pub fn metamode_of(
    plan: &[PlanEntry],
    live_meta: Option<&str>,
    aliases: &HashMap<String, String>,
) -> String {
    let live_entries = live_meta.map(meta_entries).unwrap_or_default();
    let mut parts = Vec::with_capacity(plan.len());
    for e in plan {
        let names = same_display_names(&e.output, aliases);
        let live_e = live_entries
            .iter()
            .find(|le| metamode_dpy(le).is_some_and(|d| names.contains(d)))
            .map(String::as_str);
        let opts = live_e.map(parse_meta_options).unwrap_or_default();
        let rot = norm_rotation(Some(&e.rotation)).or(opts.rotation);
        let tok = vrr_metamode_token(live_e);
        parts.push(metamode_for(
            e.w,
            e.h,
            e.r,
            &e.output,
            e.x,
            e.y,
            rot.as_deref(),
            e.vin,
            tok.as_deref(),
            &opts.extras,
        ));
    }
    parts.join(", ")
}

/// Build an updated NVIDIA metamode changing only `target_out`'s refresh rate while keeping other displays intact.
pub fn metamode_for_rate(
    target_out: &str,
    w: u32,
    h: u32,
    rate_hz: i32,
    snap: &TopologySnapshot,
    live_meta: Option<&str>,
    aliases: &HashMap<String, String>,
) -> String {
    let live_entries = live_meta.map(meta_entries).unwrap_or_default();
    let names = same_display_names(target_out, aliases);
    let out_info = snap.outs.iter().find(|o| o.output == target_out);
    let x = out_info.map(|o| o.x).unwrap_or(0);
    let y = out_info.map(|o| o.y).unwrap_or(0);
    let rot_from_xr = out_info.map(|o| o.rotation.as_str());

    let mut replaced = false;
    let mut parts = Vec::new();
    for le in &live_entries {
        if metamode_dpy(le).is_some_and(|d| names.contains(d)) {
            let opts = parse_meta_options(le);
            let rot = norm_rotation(rot_from_xr).or(opts.rotation);
            let tok = vrr_metamode_token(Some(le));
            parts.push(metamode_for(
                w,
                h,
                rate_hz,
                target_out,
                x,
                y,
                rot.as_deref(),
                None,
                tok.as_deref(),
                &opts.extras,
            ));
            replaced = true;
        } else {
            parts.push(le.clone());
        }
    }
    if !replaced {
        let tok = vrr_metamode_token(None);
        parts.push(metamode_for(
            w,
            h,
            rate_hz,
            target_out,
            x,
            y,
            norm_rotation(rot_from_xr).as_deref(),
            None,
            tok.as_deref(),
            &[],
        ));
    }
    parts.join(", ")
}

fn ensure_vrr_policy_in_metamode(text: &str) -> String {
    if !vrr_block_required() {
        return text.to_string();
    }
    let parts = meta_entries(text);
    let out: Vec<String> = parts
        .into_iter()
        .map(|entry| {
            if entry.contains(VRR_OFF_TOKEN) || entry.contains("AllowGSYNCCompatible=On") {
                entry
            } else if let (Some(lb), Some(rb)) = (entry.find('{'), entry.rfind('}')) {
                let inner = entry[lb + 1..rb].trim().trim_end_matches(',').trim();
                let sep = if inner.is_empty() { "" } else { ", " };
                format!("{}{{{inner}{sep}{VRR_OFF_TOKEN}}}", &entry[..lb])
            } else {
                format!("{} {{{VRR_OFF_TOKEN}}}", entry.trim_end())
            }
        })
        .collect();
    out.join(", ")
}

/// Automated-agent write gate: a session started by an agent (agent-session env, `NFUA_AUTOMATION`, ...)
/// may only drive mocked display tools (`NFUA_PROJECT_XRANDR` / `NFUA_PROJECT_NVIDIA_SETTINGS`)
/// or dry runs; it never changes the real display layout.
pub fn automation_refuses(tool_is_mocked: bool, in_automation: bool) -> bool {
    in_automation && !tool_is_mocked
}

const AUTOMATION_REFUSAL: &str =
    "Display changes are read-only in an automated session (set NFUA_PROJECT_DRYRUN=1).";

/// Apply `CurrentMetaMode` through `nvidia-settings --assign CurrentMetaMode=...`.
pub fn exec_nvidia_metamode(metamode: &str) -> Result<(), String> {
    let trimmed = metamode.trim();
    if trimmed.is_empty() {
        return Err("refused: empty metamode".into());
    }
    let safe_meta = ensure_vrr_policy_in_metamode(trimmed);
    if env::var("NFUA_PROJECT_DRYRUN").as_deref() == Ok("1") {
        return Ok(());
    }
    if automation_refuses(resolve_nvidia_settings_exe().1, paths::in_automation()) {
        return Err(AUTOMATION_REFUSAL.into());
    }
    let assign = format!("CurrentMetaMode={safe_meta}");
    let _ = run_nvidia_settings(&["--assign", &assign])?;
    Ok(())
}

/// Snapshot current display layout/mode BEFORE mutating so we can revert cleanly on timeout/Cancel.
pub fn capture_revert_payload(
    snap: &TopologySnapshot,
    backend: DisplayBackend,
) -> Result<RevertPayload, String> {
    match backend {
        DisplayBackend::Nvidia => {
            let old = query_current_metamode()?;
            Ok(RevertPayload::NvidiaMetaMode(ensure_vrr_policy_in_metamode(&old)))
        }
        DisplayBackend::Xrandr => Ok(RevertPayload::XrandrArgs(xrandr_now_args(&snap.outs))),
    }
}

/// Restore a previously snapshotted display layout/mode.
pub fn revert_display(payload: &RevertPayload) -> Result<(), String> {
    match payload {
        RevertPayload::NvidiaMetaMode(meta) => exec_nvidia_metamode(meta),
        RevertPayload::XrandrArgs(args) => {
            if args.is_empty() {
                return Ok(());
            }
            exec_xrandr(args)
        }
    }
}

/// Apply a projection choice via `nvidia-settings` (when active) or `xrandr`,
/// snapshotting the previous topology first for 15-second keep-or-revert safety.
pub fn apply_choice(
    choice: &str,
    snap: &TopologySnapshot,
    state: &Map<String, Value>,
) -> Result<ApplyOutcome, String> {
    if snap.choice.as_deref() == Some(choice) {
        return Ok(ApplyOutcome::Same);
    }
    let plan = plan_choice(choice, &snap.outs, snap.main.as_deref(), state)?;
    let backend = detect_backend();
    let revert = capture_revert_payload(snap, backend)?;

    match backend {
        DisplayBackend::Nvidia => {
            let live_meta = match &revert {
                RevertPayload::NvidiaMetaMode(m) => Some(m.as_str()),
                _ => None,
            };
            let aliases = query_dpy_aliases();
            let new_meta = metamode_of(&plan, live_meta, &aliases);
            exec_nvidia_metamode(&new_meta)?;
            Ok(ApplyOutcome::Applied {
                backend,
                command: vec!["--assign".into(), format!("CurrentMetaMode={new_meta}")],
                revert,
            })
        }
        DisplayBackend::Xrandr => {
            let args = xrandr_args_of(&plan, &snap.outs, snap.main.as_deref());
            exec_xrandr(&args)?;
            Ok(ApplyOutcome::Applied {
                backend,
                command: args,
                revert,
            })
        }
    }
}

/// Apply a refresh rate change via `nvidia-settings` (when active) or `xrandr`,
/// snapshotting the previous state first for 15-second keep-or-revert safety.
pub fn apply_rate(rate_hz: i32, snap: &TopologySnapshot) -> Result<ApplyOutcome, String> {
    if snap.current_rate == Some(rate_hz) {
        return Ok(ApplyOutcome::Same);
    }
    let out_name = snap
        .rate_output
        .as_deref()
        .ok_or_else(|| i18n::tr("No active display output.").to_string())?;
    let (w, h) = snap
        .rate_mode
        .ok_or_else(|| format!("Could not read current mode for {out_name}."))?;
    let backend = detect_backend();
    let revert = capture_revert_payload(snap, backend)?;

    match backend {
        DisplayBackend::Nvidia => {
            let live_meta = match &revert {
                RevertPayload::NvidiaMetaMode(m) => Some(m.as_str()),
                _ => None,
            };
            let aliases = query_dpy_aliases();
            let new_meta = metamode_for_rate(out_name, w, h, rate_hz, snap, live_meta, &aliases);
            exec_nvidia_metamode(&new_meta)?;
            Ok(ApplyOutcome::Applied {
                backend,
                command: vec!["--assign".into(), format!("CurrentMetaMode={new_meta}")],
                revert,
            })
        }
        DisplayBackend::Xrandr => {
            let exact = snap
                .outs
                .iter()
                .find(|o| o.output == out_name)
                .map(|o| exact_rate_of(o, w, h, rate_hz))
                .unwrap_or_else(|| f64::from(rate_hz));
            let args = vec![
                "--output".into(),
                out_name.to_string(),
                "--mode".into(),
                format!("{w}x{h}"),
                "--rate".into(),
                format!("{exact:.2}"),
            ];
            exec_xrandr(&args)?;
            Ok(ApplyOutcome::Applied {
                backend,
                command: args,
                revert,
            })
        }
    }
}

fn exec_xrandr(args: &[String]) -> Result<(), String> {
    if env::var("NFUA_PROJECT_DRYRUN").as_deref() == Ok("1") {
        return Ok(());
    }
    let (exe, mocked) = resolve_xrandr_exe();
    if automation_refuses(mocked, paths::in_automation()) {
        return Err(AUTOMATION_REFUSAL.into());
    }
    let out = Command::new(&exe)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("{exe}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err_txt = String::from_utf8_lossy(&out.stderr);
    let out_txt = String::from_utf8_lossy(&out.stdout);
    let combined = if !err_txt.trim().is_empty() {
        err_txt
    } else {
        out_txt
    };
    let msg = combined
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("xrandr refused the layout")
        .trim()
        .to_string();
    Err(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_MON_VERBOSE: &str = "\
Screen 0: minimum 8 x 8, current 3840 x 2160, maximum 32767 x 32767
HDMI-0 connected primary 3840x2160+0+0 (0x1b7) normal (normal left inverted right x axis y axis) 708mm x 398mm
  3840x2160 (0x1b7) 1488.000MHz +HSync +VSync *current +preferred
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 372.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 160.00Hz
  3840x2160 (0x1b8) 1116.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 279.00KHz
        v: height 2160 start 2163 end 2168 total 2325           clock 120.00Hz
  3840x2160 (0x1b9) 594.000MHz +HSync +VSync
        h: width  3840 start 3888 end 3920 total 4000 skew    0 clock 135.00KHz
        v: height 2160 start 2163 end 2168 total 2250           clock 60.00Hz
DP-0 connected (normal left inverted right x axis y axis) 527mm x 296mm
  1920x1080 (0x1ba) 148.500MHz +HSync +VSync +preferred
        h: width  1920 start 2008 end 2052 total 2200 skew    0 clock 67.50KHz
        v: height 1080 start 1084 end 1089 total 1125           clock 60.00Hz
DP-1 disconnected (normal left inverted right x axis y axis)
";

    #[test]
    fn test_parse_two_monitors_and_rates() {
        let outs = parse_xrandr_verbose(TWO_MON_VERBOSE);
        assert_eq!(outs.len(), 2);
        assert_eq!(outs[0].output, "HDMI-0");
        assert!(outs[0].primary);
        assert_eq!(current_mode(&outs[0]), Some((3840, 2160, 160)));
        assert_eq!(outs[1].output, "DP-0");
        assert!(outs[1].current.is_none());

        let (snap, patch) = build_snapshot(outs, &Map::new());
        assert_eq!(snap.main.as_deref(), Some("HDMI-0"));
        assert_eq!(snap.choice.as_deref(), Some("pc"));
        assert_eq!(snap.current_rate, Some(160));
        assert_eq!(snap.rates, vec![60, 120, 160]);
        assert!(patch.is_some());
    }

    #[test]
    fn test_plan_all_four_choices_and_xrandr_args() {
        let outs = parse_xrandr_verbose(TWO_MON_VERBOSE);
        let st = Map::new();

        // Duplicate scales secondary 1080p from 4K main via --scale-from
        let dup = plan_choice("duplicate", &outs, Some("HDMI-0"), &st).unwrap();
        assert_eq!(dup.len(), 2);
        assert_eq!(dup[1].vin, Some((3840, 2160)));
        let dup_args = xrandr_args_of(&dup, &outs, Some("HDMI-0"));
        assert!(dup_args.contains(&"--scale-from".to_string()));
        assert!(dup_args.contains(&"3840x2160".to_string()));

        // Extend places DP-0 at x=3840
        let ext = plan_choice("extend", &outs, Some("HDMI-0"), &st).unwrap();
        assert_eq!(ext.len(), 2);
        assert_eq!(ext[0].x, 0);
        assert_eq!(ext[1].x, 3840);

        // Second turns HDMI-0 off and makes DP-0 primary at 0x0
        let sec = plan_choice("second", &outs, Some("HDMI-0"), &st).unwrap();
        assert_eq!(sec.len(), 1);
        assert_eq!(sec[0].output, "DP-0");
        let sec_args = xrandr_args_of(&sec, &outs, Some("HDMI-0"));
        assert!(sec_args.contains(&"--off".to_string()));
        assert!(sec_args.contains(&"--primary".to_string()));
    }

    const TWO_MON_QUERY: &str = "\
Screen 0: minimum 8 x 8, current 6400 x 2160, maximum 32767 x 32767
HDMI-1 connected primary 3840x2160+0+0 (normal left inverted right x axis y axis) 698mm x 393mm
   3840x2160     60.00 +  159.98*  120.00
   2560x1440    144.00    59.95
DP-1 connected 2560x1440+3840+0 (normal left inverted right x axis y axis) 597mm x 336mm
   2560x1440     59.95 +  143.97*
   1920x1080     60.00
DP-2 disconnected (normal left inverted right x axis y axis)
HDMI-2 connected (normal left inverted right x axis y axis)
   1920x1080     60.00 +
";

    #[test]
    fn badges_from_xrandr_query_round_rates_and_mark_off_outputs() {
        let outs = parse_xrandr_verbose(TWO_MON_QUERY);
        let b = monitor_badges(&outs);
        assert_eq!(b.len(), 3, "{b:?}");
        assert_eq!(b[0].output, "HDMI-1");
        assert!(b[0].primary);
        assert_eq!(b[0].mode, Some((3840, 2160)));
        assert_eq!(b[0].hz, Some(160));
        assert_eq!(b[1].label(), "DP-1: 2560\u{d7}1440 @ 144 Hz");
        assert_eq!(b[2].label(), "HDMI-2: off");
        assert_eq!(
            badge_line(&b[..2]),
            "HDMI-1: 3840\u{d7}2160 @ 160 Hz \u{b7} DP-1: 2560\u{d7}1440 @ 144 Hz"
        );
    }

    #[test]
    fn badges_from_verbose_and_empty_input() {
        let b = monitor_badges(&parse_xrandr_verbose(TWO_MON_VERBOSE));
        assert_eq!(b[0].label(), "HDMI-0: 3840\u{d7}2160 @ 160 Hz");
        assert_eq!(b[1].label(), "DP-0: off");
        assert!(monitor_badges(&parse_xrandr_verbose("")).is_empty());
        assert_eq!(badge_line(&[]), "");
        let odd = MonitorBadge {
            output: "X".into(),
            mode: Some((800, 600)),
            hz: None,
            primary: false,
        };
        assert_eq!(odd.label(), "X: 800\u{d7}600");
    }

    #[test]
    fn test_clean_rate_tolerance() {
        assert_eq!(clean_rate(159.98), Some(160));
        assert_eq!(clean_rate(60.0), Some(60));
        assert_eq!(clean_rate(59.94), None);
        assert_eq!(clean_rate(119.88), None);
        assert_eq!(clean_rate(1024.0), Some(1024));
        assert_eq!(clean_rate(3999.98), Some(4000));
        assert_eq!(clean_rate(1000.08), Some(1000));
        assert_eq!(clean_rate(2e5), None);
        assert_eq!(clean_rate(f64::INFINITY), None);
        assert_eq!(clean_rate(f64::NAN), None);
    }

    #[test]
    fn rate_pills_keep_the_fastest_rates() {
        let ten = [60, 100, 120, 144, 165, 240, 360, 480, 540, 1000];
        assert_eq!(pick_rate_pills(&ten, 1000), vec![60, 240, 360, 480, 540, 1000]);
        assert_eq!(pick_rate_pills(&ten, 100), vec![60, 100, 360, 480, 540, 1000]);
        let fast = [60, 120, 240, 480, 1024, 2000, 4000];
        assert_eq!(pick_rate_pills(&fast, 60), vec![60, 240, 480, 1024, 2000, 4000]);
        assert_eq!(pick_rate_pills(&[60, 144], 144), vec![60, 144]);
        // No 60 Hz offered: the current rate plus the five fastest.
        let no60 = [75, 100, 120, 144, 165, 240, 360];
        assert_eq!(pick_rate_pills(&no60, 75), vec![75, 120, 144, 165, 240, 360]);
    }

    #[test]
    fn randr_modes_use_exact_rates_and_skip_interlace_and_corrupt() {
        let mode = |id: u32, clk: u32, ht: u16, vt: u16, flags: randr::ModeFlag| randr::ModeInfo {
            id,
            width: 1920,
            height: 1080,
            dot_clock: clk,
            hsync_start: 0,
            hsync_end: 0,
            htotal: ht,
            hskew: 0,
            vsync_start: 0,
            vsync_end: 0,
            vtotal: vt,
            name_len: 0,
            mode_flags: flags,
        };
        let none = randr::ModeFlag::from(0u32);
        let map = randr_mode_map(&[
            mode(1, 1_680_000_000, 800, 525, none),
            mode(2, 2_366_341_120, 2080, 1111, none),
            mode(3, 74_250_000, 2200, 1125, randr::ModeFlag::INTERLACE),
            mode(4, 0, 2200, 1125, none),
            mode(5, 25_175_000, 800, 525, randr::ModeFlag::DOUBLE_SCAN),
        ]);
        assert_eq!(clean_rate(map[&1].2), Some(4000));
        assert_eq!(clean_rate(map[&2].2), Some(1024));
        assert!(!map.contains_key(&3) && !map.contains_key(&4), "interlaced and corrupt modes are skipped");
        assert!((map[&5].2 - 29.97).abs() < 0.01, "DoubleScan halves the rate like xrandr");
    }

    #[test]
    fn test_nvidia_metamode_generation_and_vrr_preservation() {
        let outs = parse_xrandr_verbose(TWO_MON_VERBOSE);
        let st = Map::new();
        let (snap, _) = build_snapshot(outs.clone(), &st);

        let live = "id=50, switchable=no, source=nv-control :: DPY-0: 3840x2160_160 @3840x2160 +0+0 {ViewPortIn=3840x2160, ViewPortOut=3840x2160+0+0, AllowGSYNCCompatible=Off}";
        let stripped = strip_metamode_header(live);
        assert!(stripped.starts_with("DPY-0:"));

        let aliases = parse_dpy_aliases(
            "  [0] host:0[dpy:0] (HDMI-0)\n      DPY-0\n      DFP-0\n  [1] host:0[dpy:1] (DP-0)\n      DPY-1\n",
        );
        assert_eq!(aliases.get("DPY-0").map(String::as_str), Some("HDMI-0"));
        assert_eq!(aliases.get("DPY-1").map(String::as_str), Some("DP-0"));

        let ext = plan_choice("extend", &outs, Some("HDMI-0"), &st).unwrap();
        let mm = metamode_of(&ext, Some(&stripped), &aliases);
        assert!(mm.contains("HDMI-0: 3840x2160_160 @3840x2160 +0+0"));
        assert!(mm.contains("DP-0: 1920x1080_60 @1920x1080 +3840+0"));
        assert!(mm.contains("AllowGSYNCCompatible=Off"));

        let rate_mm = metamode_for_rate("HDMI-0", 3840, 2160, 120, &snap, Some(&stripped), &aliases);
        assert!(rate_mm.contains("HDMI-0: 3840x2160_120 @3840x2160 +0+0"));
        assert!(rate_mm.contains("AllowGSYNCCompatible=Off"));

        let now_args = xrandr_now_args(&outs);
        assert!(now_args.contains(&"--output".to_string()));
        assert!(now_args.contains(&"HDMI-0".to_string()));
        assert!(now_args.contains(&"--off".to_string()));
    }

    #[test]
    fn automation_gate_only_allows_mocked_tools() {
        assert!(automation_refuses(false, true));
        assert!(!automation_refuses(true, true));
        assert!(!automation_refuses(false, false));
        assert!(!automation_refuses(true, false));
    }

    #[test]
    fn malformed_xrandr_output_never_panics() {
        let cases = [
            "",
            "\n\n\n",
            "HDMI-0",
            "HDMI-0 connected",
            "HDMI-0 connected primary 99999999999x1+0+0 normal (normal)",
            "HDMI-0 connected 3840x2160+-5+x\n  0x0 (0x1) 1MHz *current\n        v: clock Hz",
            "  3840x2160 (0x1b7) orphan mode before any header\n        v: clock 60.00Hz",
            "DP-0 connected\n   4294967295x4294967295 60.00*+\n   1920x1080i 60.00*\n   abcxdef 60\n",
            "DP-0 connected\n  1920x1080 (0x1) 1MHz *current\n        v: height 1080 clock NaNHz\n",
            "DP-0 connected\n   1920x1080 inf* -60.00 0.00 nan\n",
            "\u{0}\u{ffff}\u{1F600} connected (\n   ☃x☃ 60",
        ];
        for c in cases {
            let outs = parse_xrandr_verbose(c);
            let (snap, _) = build_snapshot(outs.clone(), &Map::new());
            for ch in CHOICES {
                let _ = plan_choice(ch, &outs, snap.main.as_deref(), &Map::new());
            }
            let _ = xrandr_now_args(&outs);
        }
        // Absurd sizes are rejected outright.
        let outs = parse_xrandr_verbose("DP-0 connected\n   4294967295x1 60.00*+\n");
        assert!(outs[0].modes.is_empty());
    }

    #[test]
    fn corrupt_saved_main_mode_is_ignored() {
        let outs = parse_xrandr_verbose(TWO_MON_VERBOSE);
        for bad in [
            json!([1, 2]),
            json!(["a", "b", "c"]),
            json!([u64::MAX, 2160, 60]),
            json!([3840, 2160, i64::MAX]),
            json!(-1),
            json!(null),
        ] {
            let mut st = Map::new();
            st.insert("main_mode".into(), bad);
            st.insert("main".into(), json!("DP-0"));
            for ch in CHOICES {
                let _ = plan_choice(ch, &outs, Some("DP-0"), &st);
            }
        }
    }

    #[test]
    fn extend_with_many_huge_outputs_does_not_overflow() {
        let mut text = String::new();
        for i in 0..8 {
            text.push_str(&format!("OUT-{i} connected\n   32767x32767 60.00*+\n"));
        }
        let outs = parse_xrandr_verbose(&text);
        assert_eq!(outs.len(), 8);
        let plan = plan_choice("extend", &outs, Some("OUT-0"), &Map::new()).unwrap();
        for i in 1..plan.len() {
            assert!(plan[i].x >= plan[i - 1].x);
        }
    }

    #[test]
    fn metamode_and_dpy_parsers_tolerate_garbage() {
        for t in ["", "{{{", "}}}", ",,,", "a: {", "DPY-0: x {a=b,,=,}", ":: ::"] {
            let entries = meta_entries(t);
            for e in &entries {
                let _ = metamode_dpy(e);
                let _ = parse_meta_options(e);
            }
            let _ = strip_metamode_header(t);
        }
        let al = parse_dpy_aliases("[dpy:0] ()\n[dpy:1] )(\n      \n      DPY 1\n");
        assert!(al.is_empty());
    }
}
