//! Configuration, installation status, self-check, and user selection logic.
//!
//! Matches `nfua-greeter/greeter/conf.py` and `greeter.py` 1:1:
//! - Reads INI `[greeter]` from `$NFUA_GREETER_CONF` (in harness mode), then
//!   `/etc/xdg/nfua/greeter/nfua-greeter.conf` for a binary installed under `/usr` (outside
//!   `/usr/local`), or `/usr/local/share/nfua-greeter/nfua-greeter.conf` first for a local install.
//! - Never fails on missing or malformed config files (always falls back to defaults).
//! - Provides `--status` and `--check` JSON reports without requiring an X11 display or LightDM.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::i18n::{self};
use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
use nfua_common_rs::paths;
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use nfua_common_rs::themes_gallery;
use serde_json::{json, Value};

pub type Rgb = (u8, u8, u8);

pub const APP: &str = "nfua-greeter";
pub const INSTALL_DIR: &str = "/usr/local/share/nfua-greeter";
pub const PACKAGE_DIR: &str = "/usr/lib/nfua/nfua-greeter";
pub const PACKAGE_CONF: &str = "/etc/xdg/nfua/greeter/nfua-greeter.conf";
pub const DISTRO_PICTURE: &str = "/usr/share/backgrounds/nfua/nfua-crimson-chevron-4k.jpg";

/// Tri-state for bottom-left user list visibility (`auto`, `true`, `false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowUsers {
    Auto,
    Always,
    Never,
}

/// Configured scale: `Auto` (from RandR primary output) or fixed `1.0..=4.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScaleSetting {
    Auto,
    Fixed(f32),
}

/// Configured cursor size: `Auto` (`30 * scale`) or fixed `16..=256`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorSizeSetting {
    Auto,
    Fixed(u32),
}

/// All 17 settings from `nfua-greeter.conf` `[greeter]`.
#[derive(Debug, Clone)]
pub struct GreeterConfig {
    pub picture: String,
    pub signin_picture: bool,
    pub clock_24h: bool,
    pub show_date: bool,
    pub smooth_text: bool,
    pub scale: ScaleSetting,
    pub show_power: bool,
    pub show_network: bool,
    pub show_users: ShowUsers,
    pub numlock: bool,
    pub cursor_theme: String,
    pub cursor_size: CursorSizeSetting,
    pub idle_seconds: u32,
    pub font_family: String,
    pub font_dir: String,
    pub session: String,
    pub resettable: bool,
    pub accent: String,
    pub ui_style: String,
}

impl Default for GreeterConfig {
    fn default() -> Self {
        Self {
            picture: String::new(),
            signin_picture: true,
            clock_24h: true,
            show_date: true,
            // Hard pixels by default; smoothing stays an opt-in accessibility toggle.
            smooth_text: false,
            scale: ScaleSetting::Auto,
            show_power: true,
            show_network: false,
            show_users: ShowUsers::Auto,
            numlock: true,
            cursor_theme: "NFUA-Cursors".to_string(),
            cursor_size: CursorSizeSetting::Auto,
            idle_seconds: 60,
            font_family: "sans-serif".to_string(),
            font_dir: String::new(),
            session: String::new(),
            resettable: false,
            accent: String::new(),
            ui_style: String::new(),
        }
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn valid_word(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_family(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
}

pub fn in_test_harness() -> bool {
    env::var_os("NFUA_HARNESS").is_some()
        || env::var_os("NFUA_HIDDEN_DISPLAY").is_some()
        || env::var("NFUA_GREETER_TEST").ok().as_deref() == Some("1")
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from(INSTALL_DIR))
}

pub fn default_conf_path() -> PathBuf {
    let here = exe_dir();
    if in_test_harness() && !here.starts_with("/usr/") {
        if let Ok(p) = env::var("NFUA_GREETER_CONF") {
            if !p.trim().is_empty() {
                return PathBuf::from(p);
            }
        }
    }
    settings_conf_order(&here)
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(PACKAGE_CONF))
}

/// True for a greeter binary installed by the system (`/usr/bin`, `/usr/lib/nfua/...`), as
/// opposed to a local install in `/usr/local` or a build tree.
fn is_packaged_exe(here: &Path) -> bool {
    here.starts_with("/usr/") && !here.starts_with("/usr/local/")
}

/// Settings files to try, in order, for a greeter binary living in `here`.
///
/// A system binary reads only the packaged conf: a leftover local-install conf in
/// `/usr/local/share/nfua-greeter` (e.g. from an old trial install) must never override it.
fn settings_conf_order(here: &Path) -> Vec<PathBuf> {
    if is_packaged_exe(here) {
        vec![PathBuf::from(PACKAGE_CONF)]
    } else {
        vec![
            PathBuf::from(INSTALL_DIR).join("nfua-greeter.conf"),
            PathBuf::from(PACKAGE_CONF),
        ]
    }
}

impl GreeterConfig {
    /// Load configuration from `path` (or default search order). Missing/broken files return defaults.
    pub fn load(path_override: Option<&Path>) -> Self {
        let path = path_override
            .map(Path::to_path_buf)
            .unwrap_or_else(default_conf_path);
        let Ok(content) = fs::read_to_string(&path) else {
            return Self::default();
        };
        Self::parse_ini(&content)
    }

    /// Parse INI `[greeter]` content safely.
    pub fn parse_ini(content: &str) -> Self {
        let mut cfg = Self::default();
        let mut in_section = false;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                let sec = &trimmed[1..trimmed.len() - 1];
                in_section = sec.trim().eq_ignore_ascii_case("greeter");
                continue;
            }
            if !in_section {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let raw = v.trim();
            match key.as_str() {
                "picture" => cfg.picture = raw.to_string(),
                "signin-picture" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.signin_picture = b;
                    }
                }
                "clock-24h" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.clock_24h = b;
                    }
                }
                "show-date" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.show_date = b;
                    }
                }
                "smooth-text" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.smooth_text = b;
                    }
                }
                "scale" => {
                    if raw.eq_ignore_ascii_case("auto") {
                        cfg.scale = ScaleSetting::Auto;
                    } else if let Ok(v) = raw.parse::<f32>() {
                        if v.is_finite() {
                            let snapped = ((v * 4.0).round() / 4.0).clamp(1.0, 4.0);
                            cfg.scale = ScaleSetting::Fixed(snapped);
                        }
                    }
                }
                "show-power" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.show_power = b;
                    }
                }
                "show-network" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.show_network = b;
                    }
                }
                "show-users" => {
                    if raw.eq_ignore_ascii_case("auto") {
                        cfg.show_users = ShowUsers::Auto;
                    } else if let Some(b) = parse_bool(raw) {
                        cfg.show_users = if b {
                            ShowUsers::Always
                        } else {
                            ShowUsers::Never
                        };
                    }
                }
                "numlock" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.numlock = b;
                    }
                }
                "cursor-theme" => {
                    if valid_word(raw) {
                        cfg.cursor_theme = raw.to_string();
                    }
                }
                "cursor-size" => {
                    if raw.eq_ignore_ascii_case("auto") {
                        cfg.cursor_size = CursorSizeSetting::Auto;
                    } else if let Ok(v) = raw.parse::<f32>() {
                        if v.is_finite() {
                            cfg.cursor_size = CursorSizeSetting::Fixed((v as u32).clamp(16, 256));
                        }
                    }
                }
                "idle-seconds" => {
                    if let Ok(v) = raw.parse::<i32>() {
                        cfg.idle_seconds = v.clamp(10, 600) as u32;
                    }
                }
                "font-family" => {
                    if valid_family(raw) {
                        cfg.font_family = raw.to_string();
                    }
                }
                "font-dir" => cfg.font_dir = raw.to_string(),
                "session" => {
                    if valid_word(raw) {
                        cfg.session = raw.to_string();
                    }
                }
                "resettable" => {
                    if let Some(b) = parse_bool(raw) {
                        cfg.resettable = b;
                    }
                }
                "accent" => {
                    if let Some(hex) = theme::parse_hex(raw) {
                        cfg.accent = hex;
                    }
                }
                "ui-style" | "ui_style" => {
                    if let Some(st) = UiStyle::from_str_opt(raw) {
                        cfg.ui_style = st.as_str().to_string();
                    }
                }
                _ => {}
            }
        }
        cfg
    }
}

/// Fast stdlib-only installation status JSON (`--status`), matching `greeter.py --status` 1:1.
pub fn status_report() -> Value {
    let here = exe_dir();
    let here_str = here.to_string_lossy().to_string();
    let packaged = Path::new(PACKAGE_DIR).is_dir()
        || here_str.starts_with("/usr/lib/nfua")
        || here_str.ends_with(PACKAGE_DIR)
        || is_packaged_exe(&here);
    let mode = if packaged { "packaged" } else { "local" };
    let installed = Path::new(PACKAGE_DIR).join("greeter.py").is_file()
        || Path::new(INSTALL_DIR).join("greeter.py").is_file()
        || Path::new(INSTALL_DIR).join("nfua-greeter-rs").is_file()
        || Path::new(PACKAGE_DIR).join("nfua-greeter-rs").is_file();

    let seat_conf = [
        "/etc/nfua-dm/nfua-dm.conf",
        "/etc/nfua-dm/nfua-dm.conf.d/60-nfua-greeter.conf",
        "/etc/lightdm/lightdm.conf.d/60-nfua-greeter.conf",
        "/usr/share/lightdm/lightdm.conf.d/60-nfua-greeter.conf",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file());

    let mut conf_order: Vec<String> = Vec::new();
    if in_test_harness() && !here.starts_with("/usr/") {
        if let Ok(p) = env::var("NFUA_GREETER_CONF") {
            if !p.is_empty() {
                conf_order.push(p);
            }
        }
    }
    conf_order.extend(
        settings_conf_order(&here)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned()),
    );
    let settings_conf = conf_order.into_iter().find(|p| Path::new(p).is_file());
    let greeter_log = [
        "/var/log/nfua-dm/greeter.log",
        "/var/log/lightdm/seat0-greeter.log",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file());

    json!({
        "app": APP,
        "backend": "rust",
        "mode": mode,
        "installed": installed,
        "here": here_str,
        "xgreeter": Path::new("/usr/share/xgreeters/nfua-greeter.desktop").is_file(),
        "seat_conf": seat_conf,
        "settings_conf": settings_conf,
        "greeter_log": greeter_log,
    })
}

/// Self-check JSON without a display (`--check`), matching `greeter.py --check`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn self_check(cfg: &GreeterConfig, liblightdm_ok: bool) -> (Value, bool) {
    self_check_with_dm(cfg, liblightdm_ok, false)
}

/// Self-check JSON supporting both native `nfua-dm` IPC and legacy `liblightdm-gobject-1.so.0`.
pub fn self_check_with_dm(
    cfg: &GreeterConfig,
    liblightdm_ok: bool,
    nfua_dm_ok: bool,
) -> (Value, bool) {
    let mut errors: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if !nfua_dm_ok && !liblightdm_ok {
        errors.push("neither nfua-dm nor liblightdm-gobject-1.so.0 available".to_string());
    }

    let conf_path = default_conf_path();
    let conf_label = if conf_path.exists() {
        conf_path.to_string_lossy().to_string()
    } else {
        "(missing: defaults)".to_string()
    };

    let pic_label = if cfg.picture == DISTRO_PICTURE && !Path::new(&cfg.picture).exists() {
        notes.push(format!(
            "picture {} is not installed: using built-in blue",
            cfg.picture
        ));
        "(built-in blue)".to_string()
    } else if !cfg.picture.is_empty() && fs::metadata(&cfg.picture).is_err() {
        errors.push(format!("picture {} is not readable", cfg.picture));
        cfg.picture.clone()
    } else if cfg.picture.is_empty() {
        "(built-in blue)".to_string()
    } else {
        cfg.picture.clone()
    };

    let ok = errors.is_empty();
    let mut obj = json!({
        "backend": "rust",
        "version": env!("CARGO_PKG_VERSION"),
        "config": conf_label,
        "nfua_dm": nfua_dm_ok,
        "liblightdm": if liblightdm_ok { "liblightdm-gobject-1.so.0" } else { "" },
        "font_family": cfg.font_family,
        "picture": pic_label,
        "cursor_theme": cfg.cursor_theme,
        "ok": ok,
        "errors": errors,
    });
    if !notes.is_empty() {
        obj["notes"] = json!(notes);
    }
    (obj, ok)
}

/// Cache directory for last-user persistence (`~/.cache/nfua-greeter`).
pub fn cache_dir() -> PathBuf {
    let base = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/nonexistent"))
                .join(".cache")
        });
    let dir = base.join(APP);
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn load_last_user() -> String {
    let p = cache_dir().join("state.json");
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(s) = v.get("last_user").and_then(|u| u.as_str()) {
                return s.to_string();
            }
        }
    }
    String::new()
}

pub fn save_last_user(name: &str) {
    if name.is_empty() {
        return;
    }
    let dir = cache_dir();
    let tmp = dir.join(format!("state.json.tmp.{}", std::process::id()));
    let dst = dir.join("state.json");
    let _ = fs::remove_file(&tmp);
    let write_ok = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .and_then(|mut f| f.write_all(json!({ "last_user": name }).to_string().as_bytes()))
        .is_ok();
    if write_ok {
        if fs::rename(&tmp, &dst).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

/// Choose initial pre-selected user (exact priority order from `greeter.py::choose_user`).
#[allow(clippy::too_many_arguments)]
pub fn choose_user(
    names: &[String],
    select_hint: &str,
    autologin_user: &str,
    autologin_timeout: i32,
    login_times: &HashMap<String, u64>,
    cached: &str,
    signed_in: &[String],
) -> (String, &'static str) {
    if names.is_empty() {
        return (String::new(), "none");
    }
    if !select_hint.is_empty() && names.iter().any(|n| n == select_hint) {
        return (select_hint.to_string(), "LightDM select-user hint");
    }
    if autologin_timeout > 0
        && !autologin_user.is_empty()
        && names.iter().any(|n| n == autologin_user)
    {
        return (autologin_user.to_string(), "autologin timer");
    }
    if names.len() > 1 {
        let mut best: Option<(u64, &str)> = None;
        for n in names {
            if let Some(&t) = login_times.get(n) {
                if t > 0 {
                    match best {
                        None => best = Some((t, n.as_str())),
                        Some((bt, bn)) if (t, n.as_str()) > (bt, bn) => {
                            best = Some((t, n.as_str()))
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some((_, winner)) = best {
            return (winner.to_string(), "last sign-in (AccountsService)");
        }
    }
    if !cached.is_empty() && names.iter().any(|n| n == cached) {
        return (cached.to_string(), "this greeter's last user");
    }
    if !autologin_user.is_empty() && names.iter().any(|n| n == autologin_user) {
        return (autologin_user.to_string(), "autologin user");
    }
    for s in signed_in {
        if names.iter().any(|n| n == s) {
            return (s.clone(), "open session");
        }
    }
    (names[0].clone(), "first in the list")
}

/// Check if any non-loopback network interface has link carrier up.
pub fn network_up() -> bool {
    let Ok(rd) = fs::read_dir("/sys/class/net") else {
        return false;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        if name == "lo" {
            continue;
        }
        let base = ent.path();
        let state = fs::read_to_string(base.join("operstate")).unwrap_or_default();
        let carrier = fs::read_to_string(base.join("carrier")).unwrap_or_default();
        if matches!(state.trim(), "up" | "unknown") && carrier.trim() == "1" {
            return true;
        }
    }
    false
}

/// NFUA 5.0 visual theme tokens synced with `shell/theme.json` and `[greeter]` overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GreeterTheme {
    pub is_light: bool,
    pub rounded: bool,
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub canvas: Rgb,
    pub card: Rgb,
    pub card2: Rgb,
    pub hover: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub text: Rgb,
    pub muted: Rgb,
    pub selection: Rgb,
    pub active_preset: Option<String>,
}

impl Default for GreeterTheme {
    fn default() -> Self {
        let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, theme::DEFAULT_ACCENT);
        Self {
            is_light: false,
            rounded: false,
            accent: tok.accent,
            accent_ink: tok.accent_ink,
            canvas: tok.canvas,
            card: tok.card,
            card2: tok.card2,
            hover: tok.hover,
            border: tok.border,
            border_strong: tok.border_strong,
            text: tok.text,
            muted: tok.muted,
            selection: tok.accent,
            active_preset: None,
        }
    }
}

fn find_shell_theme_file() -> Option<PathBuf> {
    if let Ok(p) = env::var("NFUA_SHELL_THEME_FILE") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            let pb = PathBuf::from(trimmed);
            if pb.is_file() {
                return Some(pb);
            }
            return None;
        }
    }
    let user_theme = theme::theme_file();
    if user_theme.is_file() {
        return Some(user_theme);
    }
    if in_test_harness() || paths::in_test() {
        return None;
    }
    [
        PathBuf::from("/etc/xdg/nfua/shell/theme.json"),
        PathBuf::from(INSTALL_DIR).join("theme.json"),
    ]
    .into_iter()
    .find(|cand| cand.is_file())
}

impl GreeterTheme {
    /// Load effective Greeter theme tokens from `shell/theme.json`, env pins, and `GreeterConfig`.
    pub fn load(cfg: &GreeterConfig) -> Self {
        let mode_pin = env::var("NFUA_SHELL_THEME")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|pin| {
                let (_, s) = match pin.split_once(':') {
                    Some((a, s)) => (a, s),
                    None => (pin.as_str(), pin.as_str()),
                };
                ThemeMode::from_str_opt(s).unwrap_or(ThemeMode::Dark)
            });
        let accent_pin = env::var("NFUA_SHELL_ACCENT")
            .ok()
            .and_then(|v| theme::parse_hex(&v));
        let style_pin = env::var("NFUA_SHELL_UI_STYLE")
            .ok()
            .filter(|v| !v.is_empty())
            .and_then(|v| UiStyle::from_str_opt(&v));
        let path = find_shell_theme_file();
        Self::from_paths(
            path.as_deref(),
            &cfg.accent,
            &cfg.ui_style,
            mode_pin,
            accent_pin.as_deref(),
            style_pin,
        )
    }

    /// Resolve `GreeterTheme` purely from explicit path, config strings, and optional overrides.
    pub fn from_paths(
        theme_path: Option<&Path>,
        cfg_accent: &str,
        cfg_ui_style: &str,
        mode_pin: Option<ThemeMode>,
        accent_pin: Option<&str>,
        style_pin: Option<UiStyle>,
    ) -> Self {
        let map = theme_path.map(config::read).unwrap_or_default();
        let (_, shell_mode, file_accent) = theme_path
            .map(theme::read_theme_from)
            .unwrap_or((ThemeMode::Dark, ThemeMode::Dark, theme::DEFAULT_ACCENT.to_string()));

        let is_light = mode_pin.unwrap_or(shell_mode) == ThemeMode::Light;
        let accent_hex = accent_pin
            .and_then(theme::parse_hex)
            .or_else(|| theme::parse_hex(cfg_accent))
            .unwrap_or(file_accent);

        let ui_style = style_pin
            .or_else(|| UiStyle::from_str_opt(cfg_ui_style))
            .or_else(|| {
                map.get("app_ui_styles")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("greeter"))
                    .and_then(Value::as_str)
                    .and_then(UiStyle::from_str_opt)
            })
            .or_else(|| {
                map.get("ui_style")
                    .and_then(Value::as_str)
                    .and_then(UiStyle::from_str_opt)
            })
            .unwrap_or(UiStyle::Classic);

        let palette_id = map
            .get("modern_palette")
            .and_then(Value::as_str)
            .and_then(ModernPaletteId::from_str_opt)
            .unwrap_or(ModernPaletteId::TitaniumNeon);

        let overrides = map
            .get("modern_colors")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let mut tok = ModernTokens::for_palette(palette_id, is_light, &accent_hex);
        tok.apply_overrides(&overrides);

        let eff_accent = tok.accent;
        let eff_text = tok.text;
        let eff_muted = tok.muted;
        let accent_ink = tok.accent_ink;
        let active_preset = map
            .get("active_preset")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        Self {
            is_light,
            rounded: ui_style.is_modern(),
            accent: eff_accent,
            accent_ink,
            canvas: tok.canvas,
            card: tok.card,
            card2: tok.card2,
            hover: tok.hover,
            border: tok.border,
            border_strong: tok.border_strong,
            text: eff_text,
            muted: eff_muted,
            selection: eff_accent,
            active_preset,
        }
    }
}

/// Resolve fallback `nfua-crimson-chevron-4k` wallpaper inside explicit search directories.
#[cfg(test)]
pub fn resolve_fallback_picture_in(dirs: &[PathBuf]) -> Option<PathBuf> {
    let resolved = themes_gallery::resolve_static_wallpaper_path_in("nfua-crimson-chevron-4k", dirs);
    let p = PathBuf::from(resolved);
    if p.is_file() { Some(p) } else { None }
}

/// Resolve active preset or `nfua-crimson-chevron-4k` fallback static wallpaper if installed.
pub fn resolve_fallback_picture(theme: &GreeterTheme) -> Option<PathBuf> {
    if let Some(ref pid) = theme.active_preset {
        if let Some(preset) = themes_gallery::find_theme(pid) {
            if let themes_gallery::WallpaperPresetHint::StaticAsset(asset) = preset.wallpaper_hint {
                let p = PathBuf::from(themes_gallery::resolve_static_wallpaper_path(asset));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let crimson = PathBuf::from(themes_gallery::resolve_static_wallpaper_path(
        "nfua-crimson-chevron-4k",
    ));
    if crimson.is_file() {
        return Some(crimson);
    }
    let distro = PathBuf::from(DISTRO_PICTURE);
    if distro.is_file() {
        return Some(distro);
    }
    None
}

fn raw_cache_dir() -> PathBuf {
    let base = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/nonexistent"))
                .join(".cache")
        });
    base.join(APP)
}

/// Load initial validated locale code (never returns `ru*`, falls back to `"en"`).
pub fn load_initial_locale() -> String {
    if let Ok(explicit) = env::var("NFUA_LOCALE_FILE") {
        let t = explicit.trim();
        if !t.is_empty() {
            if let Some(code) = i18n::load_locale_from(Path::new(t)) {
                return code;
            }
        }
    }
    let cache_loc = raw_cache_dir().join("locale.json");
    if let Some(code) = i18n::load_locale_from(&cache_loc) {
        return code;
    }
    if let Some(code) = i18n::load_locale_from(&i18n::locale_file()) {
        return code;
    }
    let sys_loc = Path::new("/etc/xdg/nfua/locale.json");
    if let Some(code) = i18n::load_locale_from(sys_loc) {
        return code;
    }
    if in_test_harness() || paths::in_test() {
        return i18n::DEFAULT_LOCALE.to_string();
    }
    i18n::detect_system_locale()
}

/// True only when persisting to `path` cannot mutate real system `/etc` or live user config
/// during tests, automation, or preview runs.
pub fn is_safe_locale_write_target(path: &Path, preview_mode: bool) -> bool {
    let restricted = in_test_harness() || paths::in_test() || paths::in_automation() || preview_mode;
    if !restricted {
        return true;
    }
    let tmp_dir = env::temp_dir();
    path.starts_with(&tmp_dir) || path.starts_with("/tmp/")
}

/// Persist the chosen locale cleanly (refusing unsafe paths in tests/preview, rejecting `ru*`).
pub fn persist_locale_safe(code: &str, preview_mode: bool) -> bool {
    let Some(meta) = i18n::try_resolve_locale(code) else {
        return false;
    };
    let mut wrote = false;
    let cache_loc = raw_cache_dir().join("locale.json");
    if is_safe_locale_write_target(&cache_loc, preview_mode)
        && i18n::save_locale_to(&cache_loc, meta.code).is_ok()
    {
        wrote = true;
    }
    let user_loc = i18n::locale_file();
    if is_safe_locale_write_target(&user_loc, preview_mode)
        && i18n::save_locale_to(&user_loc, meta.code).is_ok()
    {
        wrote = true;
    }
    wrote
}

#[cfg(test)]
mod conf_order_tests {
    use super::*;

    #[test]
    fn system_binaries_ignore_a_leftover_local_conf() {
        let pkg = vec![PathBuf::from(PACKAGE_CONF)];
        assert_eq!(settings_conf_order(Path::new("/usr/bin")), pkg);
        assert_eq!(settings_conf_order(Path::new(PACKAGE_DIR)), pkg);
        assert_eq!(settings_conf_order(Path::new("/usr/libexec/nfua")), pkg);
        let local = PathBuf::from(INSTALL_DIR).join("nfua-greeter.conf");
        assert_eq!(
            settings_conf_order(Path::new(INSTALL_DIR)),
            vec![local.clone(), PathBuf::from(PACKAGE_CONF)]
        );
        assert_eq!(settings_conf_order(Path::new("/usr/local/bin"))[0], local);
        assert_eq!(settings_conf_order(Path::new("/home/u/src/target/debug"))[0], local);
    }
}
