//! Configuration, installation status, self-check, and user selection logic.
//!
//! Matches `nfua-greeter/greeter/conf.py` and `greeter.py` 1:1:
//! - Reads INI `[greeter]` from `$NFUA_GREETER_CONF` (in harness mode),
//!   `/usr/local/share/nfua-greeter/nfua-greeter.conf`, or `/etc/xdg/nfua/greeter/nfua-greeter.conf`.
//! - Never fails on missing or malformed config files (always falls back to defaults).
//! - Provides `--status` and `--check` JSON reports without requiring an X11 display or LightDM.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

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
}

impl Default for GreeterConfig {
    fn default() -> Self {
        Self {
            picture: String::new(),
            signin_picture: true,
            clock_24h: true,
            show_date: true,
            smooth_text: true,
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
    if here == Path::new(PACKAGE_DIR) {
        PathBuf::from(PACKAGE_CONF)
    } else {
        let local = PathBuf::from(INSTALL_DIR).join("nfua-greeter.conf");
        if local.is_file() {
            local
        } else {
            PathBuf::from(PACKAGE_CONF)
        }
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
        || here_str.ends_with(PACKAGE_DIR);
    let mode = if packaged { "packaged" } else { "local" };
    let installed = Path::new(PACKAGE_DIR).join("greeter.py").is_file()
        || Path::new(INSTALL_DIR).join("greeter.py").is_file()
        || Path::new(INSTALL_DIR).join("nfua-greeter-rs").is_file()
        || Path::new(PACKAGE_DIR).join("nfua-greeter-rs").is_file();

    let seat_conf = [
        "/etc/lightdm/lightdm.conf.d/60-nfua-greeter.conf",
        "/usr/share/lightdm/lightdm.conf.d/60-nfua-greeter.conf",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file());

    let local_conf = format!("{INSTALL_DIR}/nfua-greeter.conf");
    let mut conf_order: Vec<String> = Vec::new();
    if in_test_harness() && !here.starts_with("/usr/") {
        if let Ok(p) = env::var("NFUA_GREETER_CONF") {
            if !p.is_empty() {
                conf_order.push(p);
            }
        }
    }
    if packaged {
        conf_order.push(PACKAGE_CONF.to_string());
        conf_order.push(local_conf);
    } else {
        conf_order.push(local_conf);
        conf_order.push(PACKAGE_CONF.to_string());
    }
    let settings_conf = conf_order.into_iter().find(|p| Path::new(p).is_file());
    let log_path = "/var/log/lightdm/seat0-greeter.log";

    json!({
        "app": APP,
        "backend": "rust",
        "mode": mode,
        "installed": installed,
        "here": here_str,
        "xgreeter": Path::new("/usr/share/xgreeters/nfua-greeter.desktop").is_file(),
        "seat_conf": seat_conf,
        "settings_conf": settings_conf,
        "greeter_log": if Path::new(log_path).is_file() { Some(log_path) } else { None::<&str> },
    })
}

/// Self-check JSON without a display (`--check`), matching `greeter.py --check`.
pub fn self_check(cfg: &GreeterConfig, liblightdm_ok: bool) -> (Value, bool) {
    let mut errors: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if !liblightdm_ok {
        errors.push("liblightdm-gobject-1.so.0 not loadable".to_string());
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
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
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
    let tmp = dir.join("state.json.tmp");
    let dst = dir.join("state.json");
    if fs::write(&tmp, json!({ "last_user": name }).to_string()).is_ok() {
        let _ = fs::rename(&tmp, &dst);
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
