//! Modern Design Palette (`C1`–`C6`), `Shell Style` (`Classic` | `Modern`),
//! and Per-Slot Color Customizer (`modern_colors` + `accent`) backed directly by
//! `nfua_common_rs::modern_ui` and `~/.config/nfua/shell/theme.json`.

use crate::apply;
use crate::gate;
use crate::theme::{rgb_to_hex, Rgb};
use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self as shell_theme, UiStyle};
use serde_json::{json, Map, Value};
use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

/// Descriptor for one editable color slot in the Modern Design System.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorSlotSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub is_accent: bool,
}

impl ColorSlotSpec {
    /// Localized display label for UI rendering.
    /// Avoids catalog homonyms where "Elevated" -> "Admin privileges" and "Muted" -> "Audio muted".
    pub fn display_label(&self) -> &'static str {
        match self.key {
            "card2" | "muted" => self.label,
            _ => i18n::tr(self.label),
        }
    }
}

/// Complete list of Modern Design color slots editable in Studio.
pub const MODERN_COLOR_SLOTS: &[ColorSlotSpec] = &[
    ColorSlotSpec { key: "accent", label: "Accent", is_accent: true },
    ColorSlotSpec { key: "canvas", label: "Canvas", is_accent: false },
    ColorSlotSpec { key: "sidebar", label: "Sidebar", is_accent: false },
    ColorSlotSpec { key: "card", label: "Card", is_accent: false },
    ColorSlotSpec { key: "card2", label: "Elevated", is_accent: false },
    ColorSlotSpec { key: "hover", label: "Hover", is_accent: false },
    ColorSlotSpec { key: "border", label: "Border", is_accent: false },
    ColorSlotSpec { key: "border_strong", label: "Rim", is_accent: false },
    ColorSlotSpec { key: "text", label: "Text", is_accent: false },
    ColorSlotSpec { key: "muted", label: "Muted", is_accent: false },
    ColorSlotSpec { key: "success", label: "Success", is_accent: false },
    ColorSlotSpec { key: "warning", label: "Warning", is_accent: false },
    ColorSlotSpec { key: "danger", label: "Danger", is_accent: false },
];

/// Short official palette code (`C1`–`C6`) for a `ModernPaletteId`.
pub fn palette_code(id: ModernPaletteId) -> &'static str {
    match id {
        ModernPaletteId::TitaniumNeon => "C6",
        ModernPaletteId::OledObsidian => "C1",
        ModernPaletteId::MidnightCobalt => "C2",
        ModernPaletteId::CarbonPitch => "C3",
        ModernPaletteId::VelvetAbyss => "C4",
        ModernPaletteId::HighSepGraphite => "C5",
    }
}

/// Short human-friendly descriptor shown on each Modern Palette card.
pub fn palette_tagline(id: ModernPaletteId) -> &'static str {
    i18n::tr(match id {
        ModernPaletteId::TitaniumNeon => "Official default",
        ModernPaletteId::OledObsidian => "Deep OLED contrast",
        ModernPaletteId::MidnightCobalt => "Cool cobalt slate",
        ModernPaletteId::CarbonPitch => "Pure pitch carbon",
        ModernPaletteId::VelvetAbyss => "Rich velvet indigo",
        ModernPaletteId::HighSepGraphite => "High-sep graphite",
    })
}

/// 5 live surface-ladder preview swatches (`canvas`, `sidebar`, `card`, `card2`, `border_strong`).
pub fn palette_preview_swatches(id: ModernPaletteId, accent_hex: &str) -> [Rgb; 5] {
    let tok = ModernTokens::for_palette(id, false, accent_hex);
    [
        tok.canvas,
        tok.sidebar,
        tok.card,
        tok.card2,
        tok.border_strong,
    ]
}

/// Look up a `ColorSlotSpec` by its JSON slot key.
pub fn slot_spec(key: &str) -> Option<&'static ColorSlotSpec> {
    MODERN_COLOR_SLOTS.iter().find(|s| s.key == key)
}

/// Extract the RGB value for a named color slot from `ModernTokens`.
pub fn slot_rgb(tok: &ModernTokens, key: &str) -> Rgb {
    match key {
        "accent" => tok.accent,
        "canvas" => tok.canvas,
        "sidebar" => tok.sidebar,
        "card" => tok.card,
        "card2" => tok.card2,
        "hover" => tok.hover,
        "border" => tok.border,
        "border_strong" => tok.border_strong,
        "text" => tok.text,
        "muted" => tok.muted,
        "success" => tok.success,
        "warning" => tok.warning,
        "danger" => tok.danger,
        _ => tok.accent,
    }
}

/// Outline colour for a slot swatch: the editor must show the stored colour untouched (even pure
/// black or white), so the edge is what keeps the swatch visible on its card.
pub fn swatch_edge(fill: Rgb, border: Rgb) -> Rgb {
    shell_theme::ensure_visible_on_bg(border, fill, 3.0)
}

/// Resolve the effective `#rrggbb` hex string for a color slot given active palette, accent, and overrides.
/// This is the stored value that the editor shows and writes back, never a contrast-corrected one;
/// everything painted in the accent uses `ModernTokens::accent` / `Palette::accent` instead.
pub fn slot_hex(
    palette: ModernPaletteId,
    accent_hex: &str,
    overrides: &Map<String, Value>,
    key: &str,
) -> String {
    if key == "accent" {
        return shell_theme::parse_hex(accent_hex)
            .unwrap_or_else(|| shell_theme::DEFAULT_ACCENT.to_string());
    }
    if let Some(ov) = overrides
        .get(key)
        .and_then(Value::as_str)
        .and_then(shell_theme::parse_hex)
    {
        return ov;
    }
    let tok = ModernTokens::for_palette(palette, false, accent_hex);
    rgb_to_hex(slot_rgb(&tok, key))
}

fn is_modern_color_key(key: &str) -> bool {
    MODERN_COLOR_SLOTS
        .iter()
        .any(|s| !s.is_accent && s.key == key)
}

/// Atomically write `"ui_style"` to `path`, preserving all sibling keys.
pub fn write_ui_style_to(path: &Path, style: UiStyle) -> Result<(), String> {
    let mut ch = Map::new();
    ch.insert("ui_style".into(), json!(style.as_str()));
    config::merge_write(path, &ch, &[], true).map(|_| ())
}

/// Atomically write `"modern_palette"` to `path` (optionally clearing `"modern_colors"`),
/// preserving `apps`, `shell`, `accent`, `ui_style`, and all other sibling keys.
pub fn write_palette_to(
    path: &Path,
    palette: ModernPaletteId,
    clear_overrides: bool,
) -> Result<(), String> {
    let mut ch = Map::new();
    ch.insert("modern_palette".into(), json!(palette.as_str()));
    let remove: &[&str] = if clear_overrides {
        &["modern_colors"]
    } else {
        &[]
    };
    config::merge_write(path, &ch, remove, true).map(|_| ())
}

/// Atomically update either top-level `"accent"` or `"modern_colors.<slot>"` in `path`.
pub fn write_slot_color_to(path: &Path, slot_key: &str, hex_val: &str) -> Result<String, String> {
    let norm = shell_theme::parse_hex(hex_val)
        .ok_or_else(|| i18n::tr("needs a colour like #3898ff").to_string())?;
    if slot_key == "accent" {
        let mut ch = Map::new();
        ch.insert("accent".into(), json!(norm));
        config::merge_write(path, &ch, &[], true)?;
        return Ok(norm);
    }
    if !is_modern_color_key(slot_key) {
        return Err(format!("unknown modern color slot '{slot_key}'"));
    }
    let mut ch = Map::new();
    ch.insert(format!("modern_colors.{slot_key}"), json!(norm));
    config::merge_write(path, &ch, &[], true)?;
    Ok(norm)
}

/// Reset a single color slot in `path` back to its palette default.
pub fn reset_slot_color_to(path: &Path, slot_key: &str) -> Result<(), String> {
    if slot_key == "accent" {
        let mut ch = Map::new();
        ch.insert("accent".into(), json!(shell_theme::DEFAULT_ACCENT));
        config::merge_write(path, &ch, &[], true)?;
        return Ok(());
    }
    if !is_modern_color_key(slot_key) {
        return Err(format!("unknown modern color slot '{slot_key}'"));
    }
    let dotted = format!("modern_colors.{slot_key}");
    let updated = config::merge_write(path, &Map::new(), &[dotted.as_str()], true)?;
    let empty_obj = updated
        .get("modern_colors")
        .and_then(Value::as_object)
        .map(Map::is_empty)
        .unwrap_or(false);
    if empty_obj {
        let _ = config::merge_write(path, &Map::new(), &["modern_colors"], true);
    }
    Ok(())
}

/// Clear all `"modern_colors"` overrides in `path` while preserving palette & sibling keys.
pub fn reset_modern_colors_to(path: &Path) -> Result<(), String> {
    config::merge_write(path, &Map::new(), &["modern_colors"], true).map(|_| ())
}

fn is_daemon_notify_sandboxed() -> bool {
    if gate::check().is_err() {
        return true;
    }
    if env::var("NFUA_HARNESS")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    paths::xdg_base(XdgKind::Config).starts_with("/tmp")
}

/// Best-effort off-thread notification to live shell daemons after `theme.json` changes.
/// Strictly a no-op inside automation sessions, test harnesses, or `/tmp` sandboxes.
fn notify_shell_daemons() {
    if is_daemon_notify_sandboxed() {
        return;
    }
    if let Some(cmd) = apply::find_command("nfua-frames") {
        std::thread::spawn(move || {
            let _ = Command::new(cmd)
                .arg("--sync-accent")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

/// Gated live writer for global `Shell Style` (`Classic` | `Modern`).
pub fn set_ui_style(style: UiStyle) -> Result<(), String> {
    gate::check().map_err(|r| r.to_string())?;
    write_ui_style_to(&shell_theme::theme_file(), style)?;
    notify_shell_daemons();
    Ok(())
}

/// Gated live writer for Modern Design Palette (`C1`–`C6`).
pub fn set_palette(palette: ModernPaletteId, clear_overrides: bool) -> Result<(), String> {
    gate::check().map_err(|r| r.to_string())?;
    write_palette_to(&shell_theme::theme_file(), palette, clear_overrides)?;
    notify_shell_daemons();
    Ok(())
}

/// Gated live writer for a single Modern Design color slot (`accent` or `modern_colors.<slot>`).
pub fn set_slot_color(slot_key: &str, hex_val: &str) -> Result<String, String> {
    gate::check().map_err(|r| r.to_string())?;
    let saved = write_slot_color_to(&shell_theme::theme_file(), slot_key, hex_val)?;
    notify_shell_daemons();
    Ok(saved)
}

/// Gated live reset for a single Modern Design color slot.
pub fn reset_slot_color(slot_key: &str) -> Result<(), String> {
    gate::check().map_err(|r| r.to_string())?;
    reset_slot_color_to(&shell_theme::theme_file(), slot_key)?;
    notify_shell_daemons();
    Ok(())
}

/// Gated live reset for all custom `modern_colors` overrides.
pub fn reset_modern_colors() -> Result<(), String> {
    gate::check().map_err(|r| r.to_string())?;
    reset_modern_colors_to(&shell_theme::theme_file())?;
    notify_shell_daemons();
    Ok(())
}
