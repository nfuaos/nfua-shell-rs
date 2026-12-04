//! Atomic JSON config & CLI hook read/write layer matching `SETTINGS-MAP.md`.
//!
//! Every write is atomic (`nfua_common_rs::config::merge_write`). Live subprocess `--set`
//! notifications run asynchronously off-thread and are strictly gated off whenever running
//! in a test sandbox (`XDG_CONFIG_HOME` under `/tmp`) or with `NFUA_SETTINGS_DRY_RUN=1`.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{current_palette_id, ModernPaletteId};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, UiStyle};
use serde_json::{json, Map, Value};

/// Settings' own `--keys` schema matching `nfua-settings/wire.py`.
pub fn own_key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "icon_style",
        KeySpec::word(
            "line",
            &["line", "sharp"],
            "the look of Settings' own icons: line (rounded) or sharp",
        ),
    );
    t.insert(
        "home_layout",
        KeySpec::word(
            "stacked",
            &["side", "stacked"],
            "the Home page's tiles: icon beside the name (side) or above it (stacked)",
        ),
    );
    t.insert(
        "show_details",
        KeySpec::bool(
            false,
            "show where each setting is stored and how it applies under every row (technical details)",
        ),
    );
    t.insert(
        "ui_style",
        KeySpec::word(
            "classic",
            &["classic", "modern"],
            "shell and menu UI style: classic (sharp 90° flyouts & menus) or modern (Soft Fluent rounded floating cards)",
        ),
    );
    t.insert(
        "modern_palette",
        KeySpec::word(
            "titanium_neon",
            &[
                "titanium_neon",
                "oled_obsidian",
                "midnight_cobalt",
                "carbon_pitch",
                "velvet_abyss",
                "high_sep_graphite",
            ],
            "Modern UI dark color palette: titanium_neon, oled_obsidian, midnight_cobalt, carbon_pitch, velvet_abyss, or high_sep_graphite",
        ),
    );
    t
}

pub fn own_cfg_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("settings")
        .join("config.json")
}

pub fn app_cfg_path(app: &str, file: &str) -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join(app)
        .join(file)
}

pub fn is_sandboxed() -> bool {
    if env::var("NFUA_SETTINGS_DRY_RUN")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    let cfg = paths::xdg_base(XdgKind::Config);
    if cfg.starts_with("/tmp") {
        return true;
    }
    env::vars().any(|(k, _)| k.starts_with("CLAUDE"))
}

/// Read a nested JSON value by dotted path (e.g. `"wallpaper.live"`).
pub fn read_dotted(path: &Path, dotted: &str) -> Option<Value> {
    let map = config::read(path);
    let mut parts = dotted.split('.');
    let first = parts.next()?;
    let mut cur = map.get(first)?;
    for p in parts {
        cur = cur.as_object()?.get(p)?;
    }
    Some(cur.clone())
}

/// Write a nested JSON value atomically by dotted path under `flock`, preserving all sibling keys.
pub fn write_dotted(path: &Path, dotted: &str, val: Value) -> Result<(), String> {
    if dotted.is_empty() {
        return Err("empty key".into());
    }
    let mut changes = Map::new();
    changes.insert(dotted.to_string(), val);
    config::merge_write(path, &changes, &[], true)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Where a setting's backing JSON file lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageRoot {
    /// `$XDG_CONFIG_HOME/nfua/<app>/<file>` (or `paths::shell_file(file)` when `app == "shell"`).
    Config,
    /// `$XDG_RUNTIME_DIR/nfua/<app>/<file>` (e.g. `gamemode/state.json`).
    Runtime,
}

/// How a live change is propagated to the target daemon/command after persisting JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingHook {
    None,
    /// `<cmd> --set KEY=VAL`
    SetKey(&'static str),
    /// `<cmd> <on_args...>` when truthy, `<cmd> <off_args...>` when falsy.
    OnOff {
        cmd: &'static str,
        on_args: &'static [&'static str],
        off_args: &'static [&'static str],
    },
    /// `<cmd> <prefix...> <VAL> <suffix...>` (e.g. `nfua-osd brightness 80 --no-show`).
    SubcmdValue {
        cmd: &'static str,
        prefix: &'static [&'static str],
        suffix: &'static [&'static str],
    },
}

/// A setting storage binding: where to read and write a live value.
#[derive(Debug, Clone)]
pub struct SettingBinding {
    pub root: StorageRoot,
    pub app: &'static str,
    pub file: &'static str,
    pub key: &'static str,
    pub hook: SettingHook,
    pub default_val: Value,
}

impl SettingBinding {
    pub fn json(app: &'static str, file: &'static str, key: &'static str, default_val: Value) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::None,
            default_val,
        }
    }

    pub fn hook(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        hook_cmd: &'static str,
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::SetKey(hook_cmd),
            default_val,
        }
    }

    pub fn on_off(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        cmd: &'static str,
        on_args: &'static [&'static str],
        off_args: &'static [&'static str],
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::OnOff {
                cmd,
                on_args,
                off_args,
            },
            default_val,
        }
    }

    pub fn runtime_on_off(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        cmd: &'static str,
        on_args: &'static [&'static str],
        off_args: &'static [&'static str],
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Runtime,
            app,
            file,
            key,
            hook: SettingHook::OnOff {
                cmd,
                on_args,
                off_args,
            },
            default_val,
        }
    }

    pub fn subcmd_val(
        app: &'static str,
        file: &'static str,
        key: &'static str,
        cmd: &'static str,
        prefix: &'static [&'static str],
        suffix: &'static [&'static str],
        default_val: Value,
    ) -> Self {
        Self {
            root: StorageRoot::Config,
            app,
            file,
            key,
            hook: SettingHook::SubcmdValue {
                cmd,
                prefix,
                suffix,
            },
            default_val,
        }
    }

    pub fn path(&self) -> PathBuf {
        match self.root {
            StorageRoot::Runtime => paths::runtime_dir()
                .join("nfua")
                .join(self.app)
                .join(self.file),
            StorageRoot::Config => {
                if self.app == "shell" {
                    return paths::shell_file(self.file);
                }
                app_cfg_path(self.app, self.file)
            }
        }
    }

    pub fn read(&self) -> Value {
        let p = self.path();
        read_dotted(&p, self.key).unwrap_or_else(|| self.default_val.clone())
    }

    pub fn read_bool(&self) -> bool {
        let v = self.read();
        if let Some(b) = v.as_bool() {
            return b;
        }
        if let Some(s) = v.as_str() {
            return matches!(s.to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes");
        }
        if let Some(i) = v.as_i64() {
            return i != 0;
        }
        false
    }

    pub fn read_str(&self) -> String {
        let v = self.read();
        match v {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => if b { "true" } else { "false" }.to_string(),
            _ => String::new(),
        }
    }

    /// Read current choice key string, matching numeric representations (e.g. `2` == `"2.0"`).
    pub fn read_choice_str(&self, options: &[(String, String)]) -> String {
        let raw = self.read_str();
        if options.iter().any(|(k, _)| k == &raw) {
            return raw;
        }
        if let Ok(fv) = raw.parse::<f64>() {
            for (k, _) in options {
                if let Ok(ok_f) = k.parse::<f64>() {
                    if (fv - ok_f).abs() < 1e-6 {
                        return k.clone();
                    }
                }
            }
        }
        raw
    }

    /// Coerce a choice option key string into the exact JSON value type expected by `default_val`.
    pub fn parse_choice_value(&self, raw: &str) -> Value {
        if self.default_val.is_boolean() {
            let b = matches!(raw.to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes");
            return Value::Bool(b);
        }
        if self.default_val.is_i64() {
            if let Ok(n) = raw.parse::<i64>() {
                return Value::from(n);
            }
        } else if self.default_val.is_f64() {
            if let Ok(f) = raw.parse::<f64>() {
                if let Some(num) = serde_json::Number::from_f64(f) {
                    return Value::Number(num);
                }
            }
        }
        Value::String(raw.to_string())
    }

    pub fn read_i64(&self) -> i64 {
        let v = self.read();
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f.round() as i64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or(0)
    }

    /// Write value atomically to the app's JSON config and asynchronously notify the app hook
    /// (only when running outside test sandboxes / dry-run).
    pub fn write(&self, val: Value) -> Result<(), String> {
        let p = self.path();
        write_dotted(&p, self.key, val.clone())?;

        if !is_sandboxed() {
            match self.hook {
                SettingHook::None => {}
                SettingHook::SetKey(cmd_name) => {
                    let key_s = self.key.to_string();
                    let val_s = match &val {
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
                        Value::Number(n) => n.to_string(),
                        other => other.to_string(),
                    };
                    run_detached_owned(cmd_name.to_string(), vec!["--set".into(), format!("{key_s}={val_s}")]);
                }
                SettingHook::OnOff {
                    cmd,
                    on_args,
                    off_args,
                } => {
                    let is_on = val.as_bool().unwrap_or(false);
                    let chosen = if is_on { on_args } else { off_args };
                    run_detached_owned(
                        cmd.to_string(),
                        chosen.iter().map(|s| (*s).to_string()).collect(),
                    );
                }
                SettingHook::SubcmdValue {
                    cmd,
                    prefix,
                    suffix,
                } => {
                    let val_s = match &val {
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
                        Value::Number(n) => n.to_string(),
                        other => other.to_string(),
                    };
                    let mut args: Vec<String> = prefix.iter().map(|s| (*s).to_string()).collect();
                    args.push(val_s);
                    args.extend(suffix.iter().map(|s| (*s).to_string()));
                    run_detached_owned(cmd.to_string(), args);
                }
            }
        }
        Ok(())
    }
}

/// Fire-and-forget external CLI notification off the UI thread (strictly no-op in sandboxes).
pub fn run_detached_owned(program: String, args: Vec<String>) {
    if is_sandboxed() {
        return;
    }
    std::thread::spawn(move || {
        let _ = Command::new(&program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

pub fn run_detached(program: &str, args: &[&str]) {
    run_detached_owned(
        program.to_string(),
        args.iter().map(|s| (*s).to_string()).collect(),
    );
}

/// Read own setting (`icon_style`, `home_layout`, `show_details`).
pub fn own_read_str(key: &str, default: &str) -> String {
    read_dotted(&own_cfg_path(), key)
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| default.to_string())
}

pub fn own_read_bool(key: &str, default: bool) -> bool {
    read_dotted(&own_cfg_path(), key)
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

pub fn own_write(key: &str, val: Value) -> Result<(), String> {
    write_dotted(&own_cfg_path(), key, val)
}

/// Read/write shell theme (`~/.config/nfua/shell/theme.json`) and sync accent-following frames.
pub fn write_shell_theme(shell_mode: &str, apps_mode: &str, accent: &str) -> Result<(), String> {
    let mut obj = Map::new();
    obj.insert("shell".into(), json!(shell_mode));
    obj.insert("apps".into(), json!(apps_mode));
    obj.insert("accent".into(), json!(accent));
    config::merge_write(&theme::theme_file(), &obj, &[], true)
        .map_err(|e| e.to_string())?;
    run_detached("nfua-frames", &["--sync-accent"]);
    Ok(())
}

/// Read global shell UI style (`Classic` or `Modern`) via `nfua_common_rs::theme::ui_style()`.
pub fn read_ui_style() -> UiStyle {
    theme::ui_style()
}

/// Atomically update `"ui_style"` in `~/.config/nfua/shell/theme.json` while preserving
/// `shell`, `apps`, `accent`, and any other sibling keys, and trigger the live-refresh
/// notification path used by dark/light and accent changes.
pub fn write_ui_style(style: UiStyle) -> Result<(), String> {
    let mut obj = Map::new();
    obj.insert("ui_style".into(), json!(style.as_str()));
    config::merge_write(&theme::theme_file(), &obj, &[], true)
        .map_err(|e| e.to_string())?;
    run_detached("nfua-frames", &["--sync-accent"]);
    Ok(())
}

/// Read active Modern color palette via `nfua_common_rs::modern_ui::current_palette_id()`.
pub fn read_modern_palette() -> ModernPaletteId {
    current_palette_id()
}

/// Atomically update `"modern_palette"` in `~/.config/nfua/shell/theme.json` while preserving
/// `shell`, `apps`, `accent`, `ui_style`, `modern_colors`, and any other sibling keys, and
/// trigger the live-refresh notification path (`nfua-frames --sync-accent`).
pub fn write_modern_palette(palette: ModernPaletteId) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert("modern_palette".into(), json!(palette.as_str()));
    config::merge_write(&theme::theme_file(), &patch, &[], true)
        .map_err(|e| e.to_string())?;
    run_detached("nfua-frames", &["--sync-accent"]);
    Ok(())
}

/// Read/write shell font smoothing (`~/.config/nfua/shell/fonts.json`).
pub fn read_font_smoothing() -> bool {
    matches!(theme::font_smoothing(), theme::FontSmoothing::On)
}

pub fn write_font_smoothing(on: bool) -> Result<(), String> {
    let val = if on { "on" } else { "off" };
    let mut obj = Map::new();
    obj.insert("smoothing".into(), json!(val));
    config::merge_write(&theme::fonts_file(), &obj, &[], true).map_err(|e| e.to_string())?;
    if !is_sandboxed() {
        let arg = val.to_string();
        std::thread::spawn(move || {
            let _ = Command::new("nfua-fonts")
                .args(["--smoothing", &arg])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
    Ok(())
}

/// Safely open an external URL or application (no-op in test sandbox / dry-run).
pub fn spawn_external(program: &str, args: &[&str]) -> String {
    if is_sandboxed() {
        return format!("Dry-run: would open {} {}", program, args.join(" "));
    }
    if program == "nfua-settings" {
        if let Some(self_bin) = env::args_os().next() {
            let is_self_settings = Path::new(&self_bin)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("nfua-settings"));
            if is_self_settings
                && Command::new(&self_bin)
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map(reap_in_background)
                    .is_ok()
            {
                return "Opened.".into();
            }
        }
    }
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            reap_in_background(child);
            "Opened.".into()
        }
        Err(e) => format!("Could not start {program}: {e}"),
    }
}

/// Wait for a launched app on a small detached thread, so every link / app Settings opens is
/// reaped when it exits instead of staying a zombie until Settings itself quits.
fn reap_in_background(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

pub fn open_url(url: &str) -> String {
    spawn_external("xdg-open", &[url])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn launched_children_are_reaped_not_left_as_zombies() {
        let child = Command::new("true").stdin(Stdio::null()).spawn().expect("spawn true");
        let pid = child.id();
        reap_in_background(child);
        let stat = format!("/proc/{pid}/stat");
        let t = std::time::Instant::now();
        while t.elapsed() < std::time::Duration::from_secs(5) {
            // Reaped => the pid is gone; a zombie would keep a `Z` entry until we exit.
            if !Path::new(&stat).exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("child {pid} was not reaped");
    }

    #[test]
    fn test_dotted_json_roundtrip() {
        let tmp = env::temp_dir().join(format!("nfua-settings-be-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("cfg.json");
        write_dotted(&f, "wallpaper.live", json!("aurora-silk")).unwrap();
        write_dotted(&f, "wallpaper.live_fps", json!(20)).unwrap();
        assert_eq!(read_dotted(&f, "wallpaper.live"), Some(json!("aurora-silk")));
        assert_eq!(read_dotted(&f, "wallpaper.live_fps"), Some(json!(20)));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_own_key_table_validation() {
        let kt = own_key_table();
        assert!(kt.parse("icon_style", &json!("sharp")).is_ok());
        assert!(kt.parse("icon_style", &json!("bogus")).is_err());
        assert!(kt.parse("home_layout", &json!("stacked")).is_ok());
        assert!(kt.parse("home_layout", &json!("side")).is_ok());
        assert!(kt.parse("show_details", &json!(true)).is_ok());
        assert_eq!(kt.parse("ui_style", &json!("classic")).unwrap(), json!("classic"));
        assert_eq!(kt.parse("ui_style", &json!("modern")).unwrap(), json!("modern"));
        assert_eq!(kt.parse("ui_style", &json!("MODERN")).unwrap(), json!("modern"));
        assert!(kt.parse("ui_style", &json!("bogus")).is_err());
        for pid in ModernPaletteId::ALL {
            assert_eq!(
                kt.parse("modern_palette", &json!(pid.as_str())).unwrap(),
                json!(pid.as_str())
            );
        }
        assert_eq!(
            kt.parse("modern_palette", &json!("OLED_OBSIDIAN")).unwrap(),
            json!("oled_obsidian")
        );
        assert!(kt.parse("modern_palette", &json!("bogus")).is_err());
    }
}
