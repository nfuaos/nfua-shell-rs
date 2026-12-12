//! Strict per-game launch settings.
//!
//! * The three Easy profiles (Competitive / Smooth / Standard) and how they map 1:1 onto the
//!   per-game profile the Advanced panel edits.
//! * [`plan_launch`]: the exact environment and host actions (Game Mode, CPU split, preset,
//!   frame cap, V-Sync, overlay) `nfua-games --run` applies before the game starts.
//! * [`checklist`]: the same plan in plain words for the panel's "Will apply on Play" bar.
//! * The launch status record (`launch-status.json`): what was applied, what failed.
//!
//! Everything here is pure except [`refresh_hz`] (reads RandR) and the status file helpers,
//! so the tests check the plan without starting anything.

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

use nfua_common_rs::config;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;

use crate::store::{self, GameProfile, FPS_AUTO};

/// The Easy profile cards: `(id, title, subtitle)`.
pub const EASY_PROFILES: &[(&str, &str, &str)] = &[
    ("competitive", "Competitive", "Max FPS · V-Sync off · Game Mode + CPU Pin"),
    ("smooth", "Smooth", "Hz - 3 cap · V-Sync on · Game Mode + CPU Pin"),
    ("standard", "Standard", "Balanced · Game Mode on · System defaults"),
];

/// The Easy overlay row: `(hud value, label)`.
pub const EASY_HUD: &[(&str, &str)] = &[("off", "Off"), ("minimal", "Minimal"), ("detailed", "Full")];

/// The lowest cap the refresh-rate rule ever gives (a 30 Hz screen still gets a sane cap).
const AUTO_CAP_MIN: u32 = 27;

/// Sets every field an Easy profile owns. Returns false for an unknown id (nothing changed).
pub fn apply_easy_profile(p: &mut GameProfile, id: &str) -> bool {
    let (cap, vsync, preset) = match id {
        "competitive" => (0, "off", "max-fps"),
        "smooth" => (FPS_AUTO, "on", "smooth"),
        "standard" => (0, "default", ""),
        _ => return false,
    };
    p.game_mode = "on".into();
    p.cpu_mode = "auto".into();
    p.fps_cap = cap;
    p.vsync = vsync.into();
    p.preset = preset.into();
    p.restore_after = true;
    true
}

/// The Easy profile a game's settings match exactly, if any (Advanced edits that leave the
/// profile show no card as chosen: "Custom").
pub fn easy_profile_of(p: &GameProfile) -> Option<&'static str> {
    EASY_PROFILES.iter().map(|(id, _, _)| *id).find(|id| {
        let mut want = p.clone();
        apply_easy_profile(&mut want, id);
        want == *p
    })
}

/// The cap for "refresh rate - 3".
pub fn auto_cap(hz: u32) -> u32 {
    hz.saturating_sub(3).max(AUTO_CAP_MIN)
}

/// The frame cap that is applied: `None` = no cap. `FPS_AUTO` needs the refresh rate.
pub fn resolve_fps_cap(cap: i32, hz: Option<u32>) -> Option<u32> {
    if cap == FPS_AUTO {
        hz.filter(|&h| h > 0).map(auto_cap)
    } else if cap > 0 {
        Some(cap as u32)
    } else {
        None
    }
}

/// Explicitly uncapped: no cap and V-Sync forced off (Competitive). Any global translation-layer
/// cap is overridden with 0 so nothing slows the game down.
pub fn wants_uncapped(p: &GameProfile) -> bool {
    p.fps_cap == 0 && p.vsync == "off"
}

/// What the launcher knows about the machine when it plans a start.
#[derive(Debug, Clone, Default)]
pub struct EnforceCtx {
    pub refresh_hz: Option<u32>,
    pub has_gamemode: bool,
    pub has_presets: bool,
    /// Values of `MANGOHUD`, `MANGOHUD_CONFIG`, `DXVK_CONFIG` the game would inherit.
    pub inherited: HashMap<String, String>,
    /// Overlay-layer fragment for the chosen overlay look (from `nfua-overlay --hud-env`).
    pub hud_fragment: Option<String>,
    /// The game is started by another launcher (a URI handed to it): the launcher
    /// may already be open, so the game's environment and its exit cannot be followed.
    pub via_launcher: bool,
}

/// The strict plan for one start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnforcePlan {
    pub env_set: Vec<(String, String)>,
    pub env_unset: Vec<String>,
    /// `nfua-gamemode --set cpu_mode=<mode>` before the start.
    pub cpu_mode: Option<String>,
    /// Game Mode on for this start (wrapper `nfua-gamemode --run`, or `--on`).
    pub game_mode: bool,
    /// `nfua-presets --apply <preset>` before the start.
    pub preset: Option<String>,
    /// Put everything back when the game quits.
    pub restore: bool,
    /// Plain-language list of what is applied.
    pub items: Vec<String>,
    /// Settings that cannot be applied, said plainly (shown as a warning banner).
    pub warnings: Vec<String>,
}

fn set(env: &mut Vec<(String, String)>, k: &str, v: impl Into<String>) {
    let v = v.into();
    if let Some(slot) = env.iter_mut().find(|(n, _)| n == k) {
        slot.1 = v;
    } else {
        env.push((k.to_string(), v));
    }
}

/// Merges `key = value` items into a `DXVK_CONFIG` string (`;`-separated); ours win.
pub fn merge_dxvk_config(existing: Option<&str>, ours: &[(&str, &str)]) -> String {
    let mut items: Vec<(String, String)> = Vec::new();
    for part in existing.unwrap_or("").split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim();
            if !k.is_empty() && !ours.iter().any(|(o, _)| *o == k) {
                items.push((k.to_string(), v.trim().to_string()));
            }
        }
    }
    items.extend(ours.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    items
        .iter()
        .map(|(k, v)| format!("{k} = {v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Merges overlay-layer items (`a=b,c`) into an existing `MANGOHUD_CONFIG`;
/// always places `read_cfg` first and never emits `no_display` in the env var.
pub fn merge_mango_config(existing: Option<&str>, ours: &[String]) -> String {
    let key = |item: &str| item.split('=').next().unwrap_or("").trim().to_string();
    let our_keys: Vec<String> = ours
        .iter()
        .map(|i| key(i))
        .filter(|k| !k.is_empty() && k != "no_display" && k != "read_cfg")
        .collect();
    let mut out: Vec<String> = vec!["read_cfg".to_string()];
    for item in existing.unwrap_or("").split(',').map(str::trim) {
        if item.is_empty() {
            continue;
        }
        let k = key(item);
        if k == "read_cfg" || k == "no_display" || our_keys.contains(&k) {
            continue;
        }
        if !out.iter().any(|x| x == item) {
            out.push(item.to_string());
        }
    }
    for i in ours {
        let trimmed = i.trim();
        let k = key(trimmed);
        if trimmed.is_empty() || k == "read_cfg" || k == "no_display" {
            continue;
        }
        if !out.iter().any(|x| x == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out.join(",")
}

fn preset_title(id: &str) -> String {
    match id {
        "max-fps" => "Max FPS".into(),
        "smooth" => "Smooth".into(),
        "normal" => "Normal".into(),
        other => other.to_string(),
    }
}

fn cpu_item(mode: &str) -> &'static str {
    match mode {
        "auto" => "Game CCD CPU Pin",
        "manual" => "Your CPU map",
        "off" => "No CPU split",
        _ => "",
    }
}

fn hud_item(hud: &str) -> Option<&'static str> {
    Some(match hud {
        "off" => "Overlay off",
        "minimal" => "Overlay: Minimal",
        "pro" => "Overlay: Pro",
        "detailed" => "Overlay: Full",
        "custom" => "Overlay: Custom",
        _ => return None,
    })
}

/// Every setting of the profile, turned into the exact environment and host actions.
pub fn plan_launch(p: &GameProfile, ctx: &EnforceCtx) -> EnforcePlan {
    let mut pl = EnforcePlan {
        restore: p.restore_after,
        ..Default::default()
    };
    let inh = |k: &str| ctx.inherited.get(k).map(String::as_str).filter(|v| !v.is_empty());

    // 1. The user's own extra environment comes first: the settings below win over it, and
    //    DXVK_CONFIG / MANGOHUD_CONFIG are merged instead of replaced.
    if let Ok(pairs) = store::parse_env_pairs(&p.env) {
        for (k, v) in pairs {
            set(&mut pl.env_set, &k, v);
        }
    }
    let own = |pl: &EnforcePlan, k: &str| -> Option<String> {
        pl.env_set.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    };

    // 2. Game Mode + CPU split.
    if p.game_mode == "on" {
        pl.game_mode = true;
        set(&mut pl.env_set, "NFUA_GAMEMODE_GAME", "1");
        pl.items.push("Game Mode ON".into());
        if !ctx.has_gamemode {
            pl.warnings.push("Game Mode is not installed: Game Mode and the CPU pin are skipped.".into());
        }
    } else if p.game_mode == "off" {
        pl.items.push("Game Mode stays off".into());
    }
    if p.cpu_mode != "default" {
        pl.cpu_mode = Some(p.cpu_mode.clone());
        let it = cpu_item(&p.cpu_mode);
        if !it.is_empty() {
            pl.items.push(it.into());
        }
        if !ctx.has_gamemode && p.game_mode != "on" {
            pl.warnings.push("Game Mode is not installed: the CPU choice is skipped.".into());
        }
    }

    // 3. Frame cap + V-Sync.
    let mut mango: Vec<String> = Vec::new();
    let cap = resolve_fps_cap(p.fps_cap, ctx.refresh_hz);
    if p.fps_cap == FPS_AUTO && cap.is_none() {
        pl.warnings.push("The screen's refresh rate is not known: the Hz - 3 frame cap is skipped.".into());
    }
    if let Some(c) = cap {
        let cs = c.to_string();
        set(&mut pl.env_set, "DXVK_FRAME_RATE", cs.clone());
        set(&mut pl.env_set, "VKD3D_FRAME_RATE", cs.clone());
        mango.push(format!("fps_limit={cs}"));
        pl.items.push(format!("{c} FPS Cap"));
    } else if wants_uncapped(p) {
        set(&mut pl.env_set, "DXVK_FRAME_RATE", "0");
        set(&mut pl.env_set, "VKD3D_FRAME_RATE", "0");
        mango.push("fps_limit=0".into());
        pl.items.push("Uncapped FPS".into());
    }
    let vsync = match p.vsync.as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    if let Some(on) = vsync {
        let iv = if on { "1" } else { "0" };
        let base = own(&pl, "DXVK_CONFIG").or_else(|| inh("DXVK_CONFIG").map(String::from));
        let merged = merge_dxvk_config(base.as_deref(), &[("dxgi.syncInterval", iv), ("d3d9.presentInterval", iv)]);
        set(&mut pl.env_set, "DXVK_CONFIG", merged);
        set(&mut pl.env_set, "__GL_SYNC_TO_VBLANK", iv);
        // Open-source GL drivers: vblank_mode 3 = always sync, 0 = never.
        set(&mut pl.env_set, "vblank_mode", if on { "3" } else { "0" });
        // Overlay layer: vsync 3 = on (FIFO), 1 = off; gl_vsync 1 = on, 0 = off.
        mango.push(format!("vsync={}", if on { 3 } else { 1 }));
        mango.push(format!("gl_vsync={iv}"));
        pl.items.push(if on { "V-Sync ON" } else { "V-Sync OFF" }.into());
    }

    // 4. Overlay. A cap or V-Sync also goes through the overlay layer (OpenGL and native Vulkan games);
    //    `read_cfg` comes first in `MANGOHUD_CONFIG` and `no_display` is never emitted in the env var
    //    so `MangoHud.conf` controls visibility on Alt+R.
    let wants_layer = !mango.is_empty();
    match p.hud.as_str() {
        "minimal" | "pro" | "detailed" | "custom" => {
            set(&mut pl.env_set, "MANGOHUD", "1");
            if let Some(frag) = ctx.hud_fragment.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
                mango.insert(0, frag.to_string());
            }
        }
        "off" => {
            if wants_layer {
                set(&mut pl.env_set, "MANGOHUD", "1");
            } else {
                pl.env_unset.push("MANGOHUD".into());
            }
        }
        _ => {
            let layer_on = inh("MANGOHUD").is_some() || own(&pl, "MANGOHUD").is_some();
            if wants_layer {
                set(&mut pl.env_set, "MANGOHUD", "1");
            } else if !layer_on && inh("MANGOHUD_CONFIG").is_none() {
                mango.push("read_cfg".into());
            }
        }
    }
    if let Some(it) = hud_item(&p.hud) {
        pl.items.push(it.into());
    }
    if !mango.is_empty() {
        let base = own(&pl, "MANGOHUD_CONFIG").or_else(|| inh("MANGOHUD_CONFIG").map(String::from));
        let merged = merge_mango_config(base.as_deref(), &mango);
        set(&mut pl.env_set, "MANGOHUD_CONFIG", merged);
    }

    // 5. 32-bit games in 64-bit mode.
    if p.wow64 == "on" {
        set(&mut pl.env_set, "PROTON_USE_WOW64", "1");
    }

    // 6. Performance preset.
    if !p.preset.is_empty() {
        pl.preset = Some(p.preset.clone());
        pl.items.push(format!("{} preset", preset_title(&p.preset)));
        if !ctx.has_presets {
            pl.warnings.push("Performance Presets is not installed: the preset is skipped.".into());
        }
    }

    // 7. Put back.
    let changes_host = pl.game_mode || pl.cpu_mode.is_some() || pl.preset.is_some();
    if pl.restore && changes_host {
        if ctx.via_launcher {
            pl.restore = false;
            pl.warnings.push(
                "This game is started by its own launcher: the Game Library cannot see it quit, so Game Mode and the preset stay on until you turn them off."
                    .into(),
            );
        } else {
            pl.items.push("Auto-restore".into());
        }
    }
    if ctx.via_launcher && (cap.is_some() || vsync.is_some() || wants_uncapped(p) || p.hud != "default") {
        pl.warnings.push(
            "The frame cap, V-Sync and overlay reach this game only when its launcher is not already open."
                .into(),
        );
    }
    pl
}

/// The "Will apply on Play" pills for the panel (no probing: the panel passes what it knows).
pub fn checklist(p: &GameProfile, refresh_hz: Option<u32>) -> Vec<String> {
    let ctx = EnforceCtx {
        refresh_hz,
        has_gamemode: true,
        has_presets: true,
        ..Default::default()
    };
    let mut items = plan_launch(p, &ctx).items;
    if p.fps_cap == FPS_AUTO && refresh_hz.is_none() {
        items.push("Hz - 3 FPS Cap".into());
    }
    items
}

/// Launches handed to a launcher program (it may already be running and starts the game itself).
pub fn is_launcher_handoff(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        a.starts_with("heroic://")
            || a.starts_with("lutris:")
            || a.starts_with("com.epicgames.launcher://")
            || a.starts_with("steam://")
    })
}

/// The refresh rate of the primary screen in whole Hz (RandR, read-only). `NFUA_GAMES_REFRESH`
/// overrides it (tests, or a screen RandR reports wrongly); `0` there means "unknown".
pub fn refresh_hz() -> Option<u32> {
    if let Ok(v) = env::var("NFUA_GAMES_REFRESH") {
        return v.trim().parse::<f64>().ok().filter(|f| *f > 0.0).map(|f| f.round() as u32);
    }
    env::var_os("DISPLAY").filter(|d| !d.is_empty())?;
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    refresh_hz_on(&conn, screen_num)
}

/// The primary (or first lit) CRTC's mode rate on an open connection.
pub fn refresh_hz_on<C: Connection>(conn: &C, screen_num: usize) -> Option<u32> {
    let root = conn.setup().roots.get(screen_num)?.root;
    let res = conn.randr_get_screen_resources_current(root).ok()?.reply().ok()?;
    let ts = res.config_timestamp;
    let mut crtc = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .filter(|&o| o != 0)
        .and_then(|o| conn.randr_get_output_info(o, ts).ok()?.reply().ok())
        .map(|oi| oi.crtc)
        .unwrap_or(0);
    if crtc == 0 {
        crtc = res
            .crtcs
            .iter()
            .copied()
            .find(|&c| {
                conn.randr_get_crtc_info(c, ts)
                    .ok()
                    .and_then(|k| k.reply().ok())
                    .is_some_and(|ci| ci.width > 0 && ci.mode != 0)
            })
            .unwrap_or(0);
    }
    if crtc == 0 {
        return None;
    }
    let ci = conn.randr_get_crtc_info(crtc, ts).ok()?.reply().ok()?;
    let m = res.modes.iter().find(|m| m.id == ci.mode)?;
    mode_rate(m.dot_clock, m.htotal, m.vtotal)
}

/// Whole-Hz rate of a video mode.
pub fn mode_rate(dot_clock: u32, htotal: u16, vtotal: u16) -> Option<u32> {
    if htotal == 0 || vtotal == 0 {
        return None;
    }
    let r = dot_clock as f64 / (htotal as f64 * vtotal as f64);
    (r > 1.0 && r <= nfua_common_rs::display_hz::MAX_SANE_HZ as f64).then(|| r.round() as u32)
}

// ---------------------------------------------------------------------------
// Launch status record (`~/.local/state/nfua/games/launch-status.json`)
// ---------------------------------------------------------------------------

pub fn status_path() -> PathBuf {
    store::state_dir().join("launch-status.json")
}

/// What the last start of a game applied, and what failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchStatus {
    pub at: i64,
    pub applied: Vec<String>,
    pub warnings: Vec<String>,
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default()
}

pub fn load_statuses() -> HashMap<String, LaunchStatus> {
    let raw = config::read(&status_path());
    let mut out = HashMap::new();
    if let Some(games) = raw.get("games").and_then(Value::as_object) {
        for (gid, v) in games {
            out.insert(
                gid.clone(),
                LaunchStatus {
                    at: v.get("at").and_then(Value::as_i64).unwrap_or(0),
                    applied: str_list(v.get("applied")),
                    warnings: str_list(v.get("warnings")),
                },
            );
        }
    }
    out
}

/// Records one start (keeps the newest 50 games).
pub fn save_status(gid: &str, status: &LaunchStatus) -> Result<(), String> {
    let path = status_path();
    let raw = config::read(&path);
    let mut games: Map<String, Value> = raw.get("games").and_then(Value::as_object).cloned().unwrap_or_default();
    games.insert(
        gid.to_string(),
        json!({"at": status.at, "applied": status.applied, "warnings": status.warnings}),
    );
    if games.len() > 50 {
        let mut by_age: Vec<(String, i64)> = games
            .iter()
            .map(|(k, v)| (k.clone(), v.get("at").and_then(Value::as_i64).unwrap_or(0)))
            .collect();
        by_age.sort_by_key(|(_, at)| *at);
        for (k, _) in by_age.iter().take(games.len() - 50) {
            games.remove(k);
        }
    }
    let mut root = Map::new();
    root.insert("format".into(), json!(1));
    root.insert("games".into(), Value::Object(games));
    config::atomic_write_json(&path, &root).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(hz: Option<u32>) -> EnforceCtx {
        EnforceCtx {
            refresh_hz: hz,
            has_gamemode: true,
            has_presets: true,
            ..Default::default()
        }
    }

    fn env_of<'a>(pl: &'a EnforcePlan, k: &str) -> Option<&'a str> {
        pl.env_set.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn easy_profiles_set_exactly_their_fields() {
        let mut p = GameProfile::default();
        assert!(apply_easy_profile(&mut p, "competitive"));
        assert_eq!((p.game_mode.as_str(), p.cpu_mode.as_str()), ("on", "auto"));
        assert_eq!((p.fps_cap, p.vsync.as_str(), p.preset.as_str()), (0, "off", "max-fps"));
        assert!(p.restore_after);
        assert_eq!(easy_profile_of(&p), Some("competitive"));

        assert!(apply_easy_profile(&mut p, "smooth"));
        assert_eq!((p.fps_cap, p.vsync.as_str(), p.preset.as_str()), (FPS_AUTO, "on", "smooth"));
        assert_eq!(easy_profile_of(&p), Some("smooth"));

        assert!(apply_easy_profile(&mut p, "standard"));
        assert_eq!((p.fps_cap, p.vsync.as_str(), p.preset.as_str()), (0, "default", ""));
        assert_eq!(easy_profile_of(&p), Some("standard"));

        // Fields the profiles do not own survive a switch (cover, overlay, favourite).
        p.hud = "minimal".into();
        p.favourite = true;
        assert!(apply_easy_profile(&mut p, "competitive"));
        assert_eq!(p.hud, "minimal");
        assert!(p.favourite);
        assert_eq!(easy_profile_of(&p), Some("competitive"));

        // An Advanced edit leaves the profile: no card is chosen.
        p.fps_cap = 144;
        assert_eq!(easy_profile_of(&p), None);
        assert!(!apply_easy_profile(&mut p, "nonsense"));
        assert_eq!(easy_profile_of(&GameProfile::default()), None);
    }

    #[test]
    fn auto_cap_is_refresh_minus_three() {
        assert_eq!(resolve_fps_cap(FPS_AUTO, Some(160)), Some(157));
        assert_eq!(resolve_fps_cap(FPS_AUTO, Some(60)), Some(57));
        assert_eq!(resolve_fps_cap(FPS_AUTO, Some(24)), Some(AUTO_CAP_MIN));
        assert_eq!(resolve_fps_cap(FPS_AUTO, None), None);
        assert_eq!(resolve_fps_cap(0, Some(160)), None);
        assert_eq!(resolve_fps_cap(141, Some(160)), Some(141));
        assert_eq!(mode_rate(594_000_000, 4400, 2250), Some(60));
        assert_eq!(mode_rate(1_584_000_000, 4400, 2250), Some(160));
        assert_eq!(mode_rate(1, 0, 10), None);
        // 1000 Hz+ panels are real rates now (up to the 100 kHz sanity bound).
        assert_eq!(mode_rate(1_000_000_000, 1000, 1000), Some(1000));
        assert_eq!(mode_rate(4_000_000_000, 1000, 1000), Some(4000));
        assert_eq!(mode_rate(u32::MAX, 10, 10), None, "beyond the sanity bound");
    }

    #[test]
    fn competitive_plan_is_uncapped_vsync_off_with_game_mode() {
        let mut p = GameProfile::default();
        apply_easy_profile(&mut p, "competitive");
        let pl = plan_launch(&p, &ctx(Some(160)));
        assert!(pl.game_mode && pl.restore);
        assert_eq!(pl.cpu_mode.as_deref(), Some("auto"));
        assert_eq!(pl.preset.as_deref(), Some("max-fps"));
        assert_eq!(env_of(&pl, "NFUA_GAMEMODE_GAME"), Some("1"));
        assert_eq!(env_of(&pl, "DXVK_FRAME_RATE"), Some("0"));
        assert_eq!(env_of(&pl, "VKD3D_FRAME_RATE"), Some("0"));
        assert_eq!(env_of(&pl, "__GL_SYNC_TO_VBLANK"), Some("0"));
        assert_eq!(env_of(&pl, "vblank_mode"), Some("0"));
        let dx = env_of(&pl, "DXVK_CONFIG").unwrap();
        assert!(dx.contains("dxgi.syncInterval = 0") && dx.contains("d3d9.presentInterval = 0"), "{dx}");
        assert_eq!(env_of(&pl, "MANGOHUD"), Some("1"));
        let mh = env_of(&pl, "MANGOHUD_CONFIG").unwrap();
        assert!(mh.starts_with("read_cfg"), "read_cfg must be first in {mh}");
        for want in ["read_cfg", "fps_limit=0", "vsync=1", "gl_vsync=0"] {
            assert!(mh.split(',').any(|i| i == want), "{want} missing in {mh}");
        }
        assert!(!mh.split(',').any(|i| i == "no_display" || i.starts_with("no_display=")), "{mh}");
        assert_eq!(
            pl.items,
            vec!["Game Mode ON", "Game CCD CPU Pin", "Uncapped FPS", "V-Sync OFF", "Max FPS preset", "Auto-restore"]
        );
        assert!(pl.warnings.is_empty(), "{:?}", pl.warnings);
    }

    #[test]
    fn smooth_plan_caps_at_refresh_minus_three_with_vsync_on() {
        let mut p = GameProfile::default();
        apply_easy_profile(&mut p, "smooth");
        let pl = plan_launch(&p, &ctx(Some(160)));
        assert_eq!(env_of(&pl, "DXVK_FRAME_RATE"), Some("157"));
        assert_eq!(env_of(&pl, "VKD3D_FRAME_RATE"), Some("157"));
        assert_eq!(env_of(&pl, "__GL_SYNC_TO_VBLANK"), Some("1"));
        assert_eq!(env_of(&pl, "vblank_mode"), Some("3"));
        let mh = env_of(&pl, "MANGOHUD_CONFIG").unwrap();
        assert!(mh.contains("fps_limit=157") && mh.contains("vsync=3") && mh.contains("gl_vsync=1"), "{mh}");
        assert!(pl.items.contains(&"157 FPS Cap".to_string()));
        assert!(pl.items.contains(&"V-Sync ON".to_string()));

        // Unknown refresh rate: said plainly, never silently dropped.
        let pl = plan_launch(&p, &ctx(None));
        assert!(env_of(&pl, "DXVK_FRAME_RATE").is_none());
        assert!(pl.warnings.iter().any(|w| w.contains("refresh rate")));
        assert!(checklist(&p, None).contains(&"Hz - 3 FPS Cap".to_string()));
    }

    #[test]
    fn standard_plan_leaves_frames_alone() {
        let mut p = GameProfile::default();
        apply_easy_profile(&mut p, "standard");
        let pl = plan_launch(&p, &ctx(Some(160)));
        assert!(pl.game_mode);
        assert!(pl.preset.is_none());
        for k in ["DXVK_FRAME_RATE", "VKD3D_FRAME_RATE", "DXVK_CONFIG", "__GL_SYNC_TO_VBLANK", "vblank_mode"] {
            assert!(env_of(&pl, k).is_none(), "{k} must not be set");
        }
        assert_eq!(pl.items, vec!["Game Mode ON", "Game CCD CPU Pin", "Auto-restore"]);
    }

    #[test]
    fn overlay_and_user_env_merge_instead_of_clobbering() {
        let mut p = GameProfile::default();
        apply_easy_profile(&mut p, "smooth");
        p.hud = "minimal".into();
        p.env = "DXVK_CONFIG='dxgi.maxFrameLatency = 1' FOO=bar".into();
        let mut c = ctx(Some(144));
        c.hud_fragment = Some("preset=1".into());
        c.inherited.insert("MANGOHUD_CONFIG".into(), "position=top-right,fps_limit=30".into());
        let pl = plan_launch(&p, &c);
        assert_eq!(env_of(&pl, "FOO"), Some("bar"));
        let dx = env_of(&pl, "DXVK_CONFIG").unwrap();
        assert!(dx.contains("dxgi.maxFrameLatency = 1") && dx.contains("dxgi.syncInterval = 1"), "{dx}");
        let mh = env_of(&pl, "MANGOHUD_CONFIG").unwrap();
        assert!(mh.contains("position=top-right") && mh.contains("preset=1"), "{mh}");
        assert!(mh.contains("fps_limit=141") && !mh.contains("fps_limit=30"), "{mh}");
        assert!(!mh.contains("no_display"), "{mh}");
        assert!(pl.items.contains(&"Overlay: Minimal".to_string()));

        // Overlay off without a cap unsets the layer entirely.
        let q = GameProfile {
            hud: "off".into(),
            ..Default::default()
        };
        let pl = plan_launch(&q, &ctx(Some(60)));
        assert_eq!(pl.env_unset, vec!["MANGOHUD".to_string()]);
        assert!(env_of(&pl, "MANGOHUD").is_none());
    }

    #[test]
    fn missing_helpers_and_launcher_handoffs_warn() {
        let mut p = GameProfile::default();
        apply_easy_profile(&mut p, "competitive");
        let pl = plan_launch(&p, &EnforceCtx::default());
        assert!(pl.warnings.iter().any(|w| w.contains("Game Mode is not installed")));
        assert!(pl.warnings.iter().any(|w| w.contains("Performance Presets is not installed")));

        let mut c = ctx(Some(160));
        c.via_launcher = true;
        let pl = plan_launch(&p, &c);
        assert!(!pl.restore);
        assert!(!pl.items.contains(&"Auto-restore".to_string()));
        assert_eq!(pl.warnings.len(), 2, "{:?}", pl.warnings);

        assert!(is_launcher_handoff(&["heroic".into(), "heroic://launch/legendary/x".into()]));
        assert!(is_launcher_handoff(&["lutris".into(), "lutris:rungame/x".into()]));
        assert!(!is_launcher_handoff(&["/games/x/start.sh".into()]));
    }

    #[test]
    fn default_profile_changes_nothing_on_the_host() {
        let pl = plan_launch(&GameProfile::default(), &ctx(Some(160)));
        assert!(!pl.game_mode && pl.cpu_mode.is_none() && pl.preset.is_none());
        assert!(pl.items.is_empty());
        assert!(pl.warnings.is_empty());
        // Only the read_cfg hook stays so Alt+R toggles live via MangoHud.conf.
        assert_eq!(env_of(&pl, "MANGOHUD_CONFIG"), Some("read_cfg"));
    }

    #[test]
    fn profile_fields_round_trip_through_json() {
        let mut p = GameProfile::default();
        store::apply_profile_field(&mut p, "fps_cap", &json!("auto")).unwrap();
        assert_eq!(p.fps_cap, FPS_AUTO);
        store::apply_profile_field(&mut p, "vsync", &json!("ON")).unwrap();
        assert_eq!(p.vsync, "on");
        assert!(store::apply_profile_field(&mut p, "vsync", &json!("maybe")).is_err());
        let d = p.diff_map();
        assert_eq!(d["fps_cap"], json!("auto"));
        assert_eq!(d["vsync"], json!("on"));
        let mut back = GameProfile::default();
        for (k, v) in &d {
            store::apply_profile_field(&mut back, k, v).unwrap();
        }
        assert_eq!(back, p);
    }
}
