//! Live desktop editor model ("Paint for settings") mirroring `nfua_studio/scene.py`.

use crate::presets::{self, ApplyResult};
use crate::store;
use nfua_common_rs::{i18n, theme as shell_theme};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub const DEFAULT_ACCENT: &str = "#0078d7";

pub const BAR_COLOURS: &[&str] = &[
    "background",
    "edge",
    "hover",
    "pressed",
    "running",
    "running_line",
    "active",
    "active_line",
    "text",
    "accent",
    "flyout",
];

pub const STYLES: &[&str] = &["fill", "fit", "stretch", "center", "tile", "span"];
pub const TOAST_CORNERS: &[&str] = &["auto", "bottom-right", "top-right", "bottom-left", "top-left"];

pub fn bar_look_color(light: bool, name: &str) -> &'static str {
    if light {
        match name {
            "background" => "#cccccc",
            "edge" => "#9a9a9a",
            "hover" => "#e0e0e0",
            "pressed" => "#b2b2b2",
            "running" => "#ececec",
            "running_line" => "#555555",
            "active" => "#9fcdf0",
            "active_line" => "#005a9e",
            "text" => "#000000",
            "accent" => "#0078d7",
            "flyout" => "#eeeeee",
            _ => "#cccccc",
        }
    } else {
        match name {
            "background" => "#101010",
            "edge" => "#4c4e51",
            "hover" => "#262626",
            "pressed" => "#1c1c1c",
            "running" => "#333333",
            "running_line" => "#5d5d5d",
            "active" => "#245772",
            "active_line" => "#399ed3",
            "text" => "#ffffff",
            "accent" => "#0078d7",
            "flyout" => "#1f1f1f",
            _ => "#101010",
        }
    }
}

pub fn ui_family() -> String {
    shell_theme::ui_font_family().unwrap_or_else(|| "Sans".to_string())
}

#[derive(Debug, Clone)]
pub enum PropKind {
    Colour,
    ColourOpt(&'static str),
    Int(i64, i64),
    Choice(&'static [&'static str]),
    Bool,
    Font,
    File,
}

#[derive(Debug, Clone)]
pub struct PropSpec {
    pub part: &'static str,
    pub key: &'static str,
    pub kind: PropKind,
    pub label: &'static str,
}

impl PropSpec {
    pub fn tr_label(&self) -> &'static str {
        i18n::tr(self.label)
    }
}

#[derive(Debug, Clone)]
pub struct ElementSpec {
    pub title: &'static str,
    pub props: Vec<PropSpec>,
}

impl ElementSpec {
    pub fn tr_title(&self) -> &'static str {
        i18n::tr(self.title)
    }
}

/// Human-friendly translated display label for a canonical property choice value.
pub fn tr_choice_value(raw: &str) -> Cow<'_, str> {
    let key = match raw {
        "classic" => Some("Classic"),
        "modern" => Some("Modern"),
        "dots" => Some("Color Dots"),
        "left" => Some("Left"),
        "center" => Some("Center"),
        "right" => Some("Right"),
        "bottom" => Some("Bottom"),
        "top" => Some("Top"),
        "small" => Some("Small"),
        "normal" => Some("Normal"),
        "large" => Some("Large"),
        "follow" => Some("Follow shell"),
        "dark" => Some("Dark"),
        "light" => Some("Light"),
        "black" => Some("Black"),
        "picture" => Some("Picture"),
        "color" => Some("Color"),
        "slideshow" => Some("Slideshow"),
        "fill" => Some("Fill"),
        "fit" => Some("Fit"),
        "stretch" => Some("Stretch"),
        "tile" => Some("Tile"),
        "span" => Some("Span"),
        "auto" => Some("Auto"),
        "symbol" => Some("Symbol"),
        "bottom-right" => {
            return Cow::Owned(format!("{}, {}", i18n::tr("Bottom"), i18n::tr("Right")));
        }
        "top-right" => {
            return Cow::Owned(format!("{}, {}", i18n::tr("Top"), i18n::tr("Right")));
        }
        "bottom-left" => {
            return Cow::Owned(format!("{}, {}", i18n::tr("Bottom"), i18n::tr("Left")));
        }
        "top-left" => {
            return Cow::Owned(format!("{}, {}", i18n::tr("Top"), i18n::tr("Left")));
        }
        _ => None,
    };
    match key {
        Some(k) => Cow::Borrowed(i18n::tr(k)),
        None => i18n::tr_dyn(raw),
    }
}

/// Title bar button styles, the same values `nfua-wm`, Personalization and Settings use.
pub const BUTTON_STYLES: &[&str] = &["classic", "modern", "dots"];

/// Map any stored `button_style` (including the old Studio values) onto [`BUTTON_STYLES`]:
/// `"current"` / `"flat"` / `"outline"` were glyph variants of the square Classic cells.
/// Unknown values fall back to `"classic"`, exactly like `nfua-wm`.
pub fn normalize_button_style(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "modern" | "pill" | "pills" => "modern",
        "dots" | "dot" | "circles" => "dots",
        _ => "classic",
    }
}

/// Normalize `value` when it is the frames `button_style`; any other key passes through.
fn normalize_prop(part: &str, key: &str, value: Value) -> Value {
    if part == "frames" && key == "button_style" {
        if let Some(v) = value.as_str() {
            return Value::String(normalize_button_style(v).to_string());
        }
    }
    value
}

pub fn element_spec(id: &str) -> ElementSpec {
    match id {
        "wallpaper" => ElementSpec {
            title: "Desktop background",
            props: vec![
                PropSpec {
                    part: "wallpaper",
                    key: "mode",
                    kind: PropKind::Choice(&["picture", "color", "slideshow"]),
                    label: "Background",
                },
                PropSpec {
                    part: "wallpaper",
                    key: "color",
                    kind: PropKind::Colour,
                    label: "Colour",
                },
                PropSpec {
                    part: "wallpaper",
                    key: "style",
                    kind: PropKind::Choice(STYLES),
                    label: "Picture fit",
                },
                PropSpec {
                    part: "wallpaper",
                    key: "image",
                    kind: PropKind::File,
                    label: "Picture",
                },
            ],
        },
        "taskbar" => ElementSpec {
            title: "Taskbar",
            props: vec![
                PropSpec {
                    part: "taskbar",
                    key: "edge",
                    kind: PropKind::Choice(&["bottom", "top", "left", "right"]),
                    label: "Edge of the screen",
                },
                PropSpec {
                    part: "taskbar",
                    key: "size",
                    kind: PropKind::Choice(&["small", "normal", "large"]),
                    label: "Size",
                },
                PropSpec {
                    part: "taskbar",
                    key: "height",
                    kind: PropKind::Int(24, 200),
                    label: "Height (px; drag the inner edge)",
                },
                PropSpec {
                    part: "taskbar",
                    key: "tasks.gap",
                    kind: PropKind::Int(0, 100),
                    label: "Space between buttons (drag the marker)",
                },
                PropSpec {
                    part: "taskbar",
                    key: "accent",
                    kind: PropKind::Bool,
                    label: "Bar in the accent colour (dark mode)",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.background",
                    kind: PropKind::ColourOpt("background"),
                    label: "Bar colour",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.edge",
                    kind: PropKind::ColourOpt("edge"),
                    label: "Edge line",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.text",
                    kind: PropKind::ColourOpt("text"),
                    label: "Text (clock, labels, pop-ups)",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.accent",
                    kind: PropKind::ColourOpt("accent"),
                    label: "Accent (Start open, selections)",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.flyout",
                    kind: PropKind::ColourOpt("flyout"),
                    label: "Flyouts and menus of the bar",
                },
            ],
        },
        "taskbuttons" => ElementSpec {
            title: "Taskbar buttons",
            props: vec![
                PropSpec {
                    part: "taskbar",
                    key: "colors.active",
                    kind: PropKind::ColourOpt("active"),
                    label: "Active app",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.active_line",
                    kind: PropKind::ColourOpt("active_line"),
                    label: "Line under the active app",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.running",
                    kind: PropKind::ColourOpt("running"),
                    label: "Running app",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.running_line",
                    kind: PropKind::ColourOpt("running_line"),
                    label: "Line under a running app",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.hover",
                    kind: PropKind::ColourOpt("hover"),
                    label: "Under the pointer",
                },
                PropSpec {
                    part: "taskbar",
                    key: "colors.pressed",
                    kind: PropKind::ColourOpt("pressed"),
                    label: "Pressed",
                },
                PropSpec {
                    part: "taskbar",
                    key: "tasks.gap",
                    kind: PropKind::Int(0, 100),
                    label: "Space between buttons (drag the marker)",
                },
            ],
        },
        "titletext" => ElementSpec {
            title: "Title text",
            props: vec![
                PropSpec {
                    part: "frames",
                    key: "text_active",
                    kind: PropKind::Colour,
                    label: "Active window",
                },
                PropSpec {
                    part: "frames",
                    key: "text_inactive",
                    kind: PropKind::Colour,
                    label: "Inactive window",
                },
                PropSpec {
                    part: "frames",
                    key: "title_font",
                    kind: PropKind::Font,
                    label: "Font (a role, or an installed family)",
                },
                PropSpec {
                    part: "frames",
                    key: "title_font_size",
                    kind: PropKind::Int(6, 24),
                    label: "Size (points)",
                },
                PropSpec {
                    part: "frames",
                    key: "title_font_bold",
                    kind: PropKind::Bool,
                    label: "Bold",
                },
            ],
        },
        "border" => ElementSpec {
            title: "Window border",
            props: vec![
                PropSpec {
                    part: "frames",
                    key: "border_color",
                    kind: PropKind::Colour,
                    label: "Colour",
                },
                PropSpec {
                    part: "frames",
                    key: "border",
                    kind: PropKind::Int(1, 8),
                    label: "Width (device px at 200 %)",
                },
                PropSpec {
                    part: "frames",
                    key: "accent_border",
                    kind: PropKind::Bool,
                    label: "Active window border in the accent colour",
                },
                PropSpec {
                    part: "frames",
                    key: "accent_color",
                    kind: PropKind::Colour,
                    label: "Accent colour (border, flat button glyph)",
                },
            ],
        },
        "close" => ElementSpec {
            title: "Title bar buttons",
            props: vec![
                PropSpec {
                    part: "frames",
                    key: "button_style",
                    kind: PropKind::Choice(BUTTON_STYLES),
                    label: "Style",
                },
                PropSpec {
                    part: "frames",
                    key: "close_hover",
                    kind: PropKind::Colour,
                    label: "Close under the mouse",
                },
                PropSpec {
                    part: "frames",
                    key: "close_pressed",
                    kind: PropKind::Colour,
                    label: "Close pressed",
                },
            ],
        },
        "startmenu" => ElementSpec {
            title: "Start menu",
            props: vec![
                PropSpec {
                    part: "startmenu",
                    key: "left_theme",
                    kind: PropKind::Choice(&["follow", "light", "dark", "black"]),
                    label: "Left column",
                },
                PropSpec {
                    part: "startmenu",
                    key: "width",
                    kind: PropKind::Int(360, 1000),
                    label: "Width (px; drag its side edge)",
                },
                PropSpec {
                    part: "startmenu",
                    key: "height",
                    kind: PropKind::Int(380, 1400),
                    label: "Height (px; drag its far edge)",
                },
                PropSpec {
                    part: "startmenu",
                    key: "right_width",
                    kind: PropKind::Int(120, 320),
                    label: "Right column width (px)",
                },
                PropSpec {
                    part: "startmenu",
                    key: "row_height",
                    kind: PropKind::Int(20, 64),
                    label: "Program row height (px)",
                },
                PropSpec {
                    part: "startmenu",
                    key: "icon_size",
                    kind: PropKind::Int(16, 48),
                    label: "Program icon size (px; at most the row height - 2)",
                },
                PropSpec {
                    part: "startmenu",
                    key: "font_px",
                    kind: PropKind::Int(9, 24),
                    label: "Text size (px)",
                },
                PropSpec {
                    part: "startmenu",
                    key: "font_role",
                    kind: PropKind::Choice(&["ui", "mono", "serif", "symbol"]),
                    label: "Font",
                },
            ],
        },
        "desktopicons" => ElementSpec {
            title: "Desktop icons",
            props: vec![
                PropSpec {
                    part: "desktop",
                    key: "icon_size",
                    kind: PropKind::Int(16, 256),
                    label: "Icon size (px; 32 small, 48 medium, 96 large)",
                },
                PropSpec {
                    part: "desktop",
                    key: "label.font",
                    kind: PropKind::Font,
                    label: "Name font (an installed family)",
                },
                PropSpec {
                    part: "desktop",
                    key: "label.shadow",
                    kind: PropKind::Bool,
                    label: "Shadow under the names",
                },
                PropSpec {
                    part: "desktop",
                    key: "label.lines",
                    kind: PropKind::Int(1, 5),
                    label: "Lines of a long name",
                },
            ],
        },
        "notes" => ElementSpec {
            title: "Notification Center",
            props: vec![
                PropSpec {
                    part: "notes",
                    key: "panel_width",
                    kind: PropKind::Int(320, 640),
                    label: "Panel width (px; drag its inner edge)",
                },
                PropSpec {
                    part: "notes",
                    key: "tile_columns",
                    kind: PropKind::Int(3, 5),
                    label: "Quick actions per row",
                },
                PropSpec {
                    part: "notes",
                    key: "tile_height",
                    kind: PropKind::Int(44, 84),
                    label: "Quick action height (px)",
                },
                PropSpec {
                    part: "notes",
                    key: "accent_tiles",
                    kind: PropKind::Bool,
                    label: "Lit quick actions in the accent colour",
                },
                PropSpec {
                    part: "notes",
                    key: "toast_corner",
                    kind: PropKind::Choice(TOAST_CORNERS),
                    label: "Where notifications pop up (auto = next to the clock)",
                },
                PropSpec {
                    part: "mode",
                    key: "apps",
                    kind: PropKind::Choice(&["dark", "light"]),
                    label: "Apps",
                },
                PropSpec {
                    part: "mode",
                    key: "shell",
                    kind: PropKind::Choice(&["dark", "light"]),
                    label: "Taskbar, Start, notifications",
                },
                PropSpec {
                    part: "accent",
                    key: "accent",
                    kind: PropKind::ColourOpt("accent"),
                    label: "Accent colour (Start, selections, ticks)",
                },
            ],
        },
        "alttab" => ElementSpec {
            title: "Task switcher",
            props: vec![PropSpec {
                part: "alttab",
                key: "thumb_height",
                kind: PropKind::Int(48, 400),
                label: "Picture height (drag its lower edge)",
            }],
        },
        "mode" => ElementSpec {
            title: "Dark and light mode",
            props: vec![
                PropSpec {
                    part: "mode",
                    key: "apps",
                    kind: PropKind::Choice(&["dark", "light"]),
                    label: "Apps",
                },
                PropSpec {
                    part: "mode",
                    key: "shell",
                    kind: PropKind::Choice(&["dark", "light"]),
                    label: "Taskbar, Start, notifications",
                },
                PropSpec {
                    part: "accent",
                    key: "accent",
                    kind: PropKind::ColourOpt("accent"),
                    label: "Accent colour (Start, selections, ticks)",
                },
            ],
        },
        _ => ElementSpec {
            title: "Title bar",
            props: vec![
                PropSpec {
                    part: "frames",
                    key: "title_active",
                    kind: PropKind::Colour,
                    label: "Active window",
                },
                PropSpec {
                    part: "frames",
                    key: "title_inactive",
                    kind: PropKind::Colour,
                    label: "Inactive window",
                },
                PropSpec {
                    part: "frames",
                    key: "title_height",
                    kind: PropKind::Int(40, 120),
                    label: "Height (device px at 200 %; drag its lower edge)",
                },
                PropSpec {
                    part: "frames",
                    key: "title_alignment",
                    kind: PropKind::Choice(&["left", "center", "right"]),
                    label: "Title text",
                },
                PropSpec {
                    part: "frames",
                    key: "corner_radius",
                    kind: PropKind::Int(0, 12),
                    label: "Rounded top corners (px; drag the corner marker)",
                },
            ],
        },
    }
}

pub fn default_values() -> BTreeMap<String, Map<String, Value>> {
    let mut m = BTreeMap::new();
    let mut mode = Map::new();
    mode.insert("apps".into(), json!("dark"));
    mode.insert("shell".into(), json!("dark"));
    m.insert("mode".into(), mode);

    let mut tb = Map::new();
    tb.insert("edge".into(), json!("bottom"));
    tb.insert("size".into(), json!("normal"));
    tb.insert("height".into(), json!("auto"));
    tb.insert("accent".into(), json!(false));
    tb.insert("tasks.gap".into(), json!(2));
    for &c in BAR_COLOURS {
        tb.insert(format!("colors.{c}"), Value::Null);
    }
    m.insert("taskbar".into(), tb);

    let mut fr = Map::new();
    fr.insert("title_height".into(), json!(60));
    fr.insert("border".into(), json!(2));
    fr.insert("border_color".into(), json!("#4c4e51"));
    fr.insert("title_active".into(), json!("#000000"));
    fr.insert("title_inactive".into(), json!("#2a2a2a"));
    fr.insert("text_active".into(), json!("#ffffff"));
    fr.insert("text_inactive".into(), json!("#aaaaaa"));
    fr.insert("close_hover".into(), json!("#c42b1c"));
    fr.insert("close_pressed".into(), json!("#b93427"));
    fr.insert("title_alignment".into(), json!("left"));
    fr.insert("accent_border".into(), json!(false));
    fr.insert("accent_color".into(), json!("#0078d7"));
    fr.insert("button_style".into(), json!("classic"));
    fr.insert("corner_radius".into(), json!(0));
    fr.insert("title_font".into(), json!("role:ui"));
    fr.insert("title_font_size".into(), json!(9));
    fr.insert("title_font_bold".into(), json!(true));
    m.insert("frames".into(), fr);

    let mut at = Map::new();
    at.insert("thumb_height".into(), json!(180));
    m.insert("alttab".into(), at);

    let mut acc = Map::new();
    acc.insert("accent".into(), Value::Null);
    m.insert("accent".into(), acc);

    let mut notes = Map::new();
    notes.insert("panel_width".into(), json!(396));
    notes.insert("tile_columns".into(), json!(4));
    notes.insert("tile_height".into(), json!(58));
    notes.insert("accent_tiles".into(), json!(true));
    notes.insert("toast_corner".into(), json!("auto"));
    m.insert("notes".into(), notes);

    let mut sm = Map::new();
    sm.insert("left_theme".into(), json!("follow"));
    sm.insert("width".into(), json!(407));
    sm.insert("right_width".into(), json!(151));
    sm.insert("height".into(), json!(443));
    sm.insert("row_height".into(), json!(30));
    sm.insert("icon_size".into(), json!(24));
    sm.insert("font_px".into(), json!(13));
    sm.insert("font_role".into(), json!("ui"));
    m.insert("startmenu".into(), sm);

    let mut wp = Map::new();
    wp.insert("image".into(), json!(""));
    wp.insert("style".into(), json!("fill"));
    wp.insert("color".into(), json!("#1b2b44"));
    wp.insert("mode".into(), json!("color"));
    m.insert("wallpaper".into(), wp);

    let mut desk = Map::new();
    desk.insert("icon_size".into(), json!(48));
    desk.insert("label.font".into(), json!(ui_family()));
    desk.insert("label.shadow".into(), json!(true));
    desk.insert("label.lines".into(), json!(2));
    m.insert("desktop".into(), desk);

    m
}

pub fn pair_problem(
    values: &BTreeMap<String, Map<String, Value>>,
    part: &str,
    key: &str,
    value: &Value,
) -> Option<String> {
    if part == "startmenu" && (key == "icon_size" || key == "row_height") {
        let icon = if key == "icon_size" {
            value.as_i64()
        } else {
            values
                .get("startmenu")
                .and_then(|m| m.get("icon_size"))
                .and_then(Value::as_i64)
        };
        let row = if key == "row_height" {
            value.as_i64()
        } else {
            values
                .get("startmenu")
                .and_then(|m| m.get("row_height"))
                .and_then(Value::as_i64)
        };
        if let (Some(ic), Some(rh)) = (icon, row) {
            if ic > rh - 2 {
                return Some(format!(
                    "the icon size can be at most the row height - 2 ({})",
                    rh - 2
                ));
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct UndoStep {
    pub part: String,
    pub key: String,
    pub old: Value,
    pub new: Value,
}

#[derive(Debug, Clone)]
pub struct Scene {
    pub values: BTreeMap<String, Map<String, Value>>,
    pub applied: BTreeMap<String, Map<String, Value>>,
    /// `Ok(())` when editable, `Err(reason)` when not installed or unreadable.
    pub readable: BTreeMap<String, Result<(), String>>,
    pub undo_stack: Vec<UndoStep>,
    pub redo_stack: Vec<UndoStep>,
    pub synced_once: bool,
    pub backup: Option<PathBuf>,
}

impl Scene {
    pub fn blank() -> Self {
        let vals = default_values();
        let readable = vals
            .keys()
            .map(|k| (k.clone(), Err("not read yet".to_string())))
            .collect();
        Self {
            applied: vals.clone(),
            values: vals,
            readable,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            synced_once: false,
            backup: None,
        }
    }

    pub fn load() -> Self {
        let defs = default_values();
        let ids: BTreeSet<String> = defs.keys().cloned().collect();
        let snap = presets::snapshot(Some(&ids), "Snapshot");
        let have: BTreeSet<String> = presets::available_part_ids().into_iter().collect();
        let snap_parts = snap.get("parts").and_then(Value::as_object);
        let snap_unr = snap.get("unreadable").and_then(Value::as_object);

        let mut values = BTreeMap::new();
        let mut readable = BTreeMap::new();
        for (pid, dmap) in defs {
            let mut merged = dmap.clone();
            if let Some(got) = snap_parts
                .and_then(|p| p.get(&pid))
                .and_then(Value::as_object)
            {
                for (k, v) in got {
                    if merged.contains_key(k) {
                        merged.insert(k.clone(), normalize_prop(&pid, k, v.clone()));
                    }
                }
            }
            let r = if !have.contains(&pid) {
                Err("not installed".to_string())
            } else if let Some(why) = snap_unr.and_then(|u| u.get(&pid)).and_then(Value::as_str) {
                Err(why.to_string())
            } else {
                Ok(())
            };
            values.insert(pid.clone(), merged);
            readable.insert(pid, r);
        }
        Self {
            applied: values.clone(),
            values,
            readable,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            synced_once: false,
            backup: None,
        }
    }

    pub fn get(&self, part: &str, key: &str) -> Value {
        self.values
            .get(part)
            .and_then(|m| m.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub fn get_str(&self, part: &str, key: &str, default: &str) -> String {
        self.values
            .get(part)
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .unwrap_or(default)
            .to_string()
    }

    pub fn get_i64(&self, part: &str, key: &str, default: i64) -> i64 {
        self.values
            .get(part)
            .and_then(|m| m.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(default)
    }

    pub fn get_bool(&self, part: &str, key: &str, default: bool) -> bool {
        self.values
            .get(part)
            .and_then(|m| m.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    pub fn editable(&self, part: &str) -> bool {
        self.readable
            .get(part)
            .map(Result::is_ok)
            .unwrap_or(false)
    }

    pub fn set(&mut self, part: &str, key: &str, value: Value, merge: bool) -> bool {
        let value = normalize_prop(part, key, value);
        let old = self.get(part, key);
        if old == value {
            return false;
        }
        let merged = if merge {
            if let Some(last) = self.undo_stack.last_mut() {
                if last.part == part && last.key == key {
                    last.new = value.clone();
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if !merged {
            self.undo_stack.push(UndoStep {
                part: part.to_string(),
                key: key.to_string(),
                old,
                new: value.clone(),
            });
        }
        self.redo_stack.clear();
        self.values
            .entry(part.to_string())
            .or_default()
            .insert(key.to_string(), value);
        true
    }

    pub fn undo(&mut self) -> Option<(String, String)> {
        let step = self.undo_stack.pop()?;
        self.values
            .entry(step.part.clone())
            .or_default()
            .insert(step.key.clone(), step.old.clone());
        let ret = (step.part.clone(), step.key.clone());
        self.redo_stack.push(step);
        Some(ret)
    }

    pub fn redo(&mut self) -> Option<(String, String)> {
        let step = self.redo_stack.pop()?;
        self.values
            .entry(step.part.clone())
            .or_default()
            .insert(step.key.clone(), step.new.clone());
        let ret = (step.part.clone(), step.key.clone());
        self.undo_stack.push(step);
        Some(ret)
    }

    pub fn pending(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for (pid, vals) in &self.values {
            if !self.editable(pid) {
                continue;
            }
            let app_vals = self.applied.get(pid);
            let mut diff = Map::new();
            for (k, v) in vals {
                let prev = app_vals.and_then(|m| m.get(k));
                if prev != Some(v) {
                    diff.insert(k.clone(), v.clone());
                }
            }
            if !diff.is_empty() {
                out.insert(pid.clone(), Value::Object(diff));
            }
        }
        out
    }

    pub fn pending_count(&self) -> usize {
        self.pending()
            .values()
            .filter_map(Value::as_object)
            .map(Map::len)
            .sum()
    }

    pub fn sync(&mut self) -> Result<Option<ApplyResult>, store::StoreError> {
        let pend = self.pending();
        if pend.is_empty() {
            return Ok(None);
        }
        let need_backup = !self.synced_once
            || !self
                .backup
                .as_ref()
                .map(|p| p.exists())
                .unwrap_or(false);
        let backup_ids: BTreeSet<String> = self
            .values
            .keys()
            .filter(|p| self.editable(p))
            .cloned()
            .collect();
        let pre = json!({
            "format": presets::FORMAT,
            "kind": presets::KIND,
            "name": "Live editor",
            "parts": pend,
        });
        let res = presets::apply_preset(&pre, need_backup, Some(&backup_ids))?;
        if need_backup {
            self.backup = res.backup.clone();
        }
        self.synced_once = true;
        for (pid, r) in &res.parts {
            if let Some(p_obj) = pend.get(pid).and_then(Value::as_object) {
                for k in &r.done {
                    if let Some(v) = p_obj.get(k) {
                        self.applied
                            .entry(pid.clone())
                            .or_default()
                            .insert(k.clone(), v.clone());
                    }
                }
            }
        }
        Ok(Some(res))
    }

    pub fn to_preset(&self, name: &str) -> Value {
        let mut parts = Map::new();
        for (pid, vals) in &self.values {
            if self.editable(pid) {
                parts.insert(pid.clone(), Value::Object(vals.clone()));
            }
        }
        json!({
            "format": presets::FORMAT,
            "kind": presets::KIND,
            "name": name,
            "author": "",
            "made": store::format_date_today(),
            "parts": parts,
        })
    }

    pub fn taskbar_thickness(&self) -> i32 {
        if let Some(h) = self
            .values
            .get("taskbar")
            .and_then(|m| m.get("height"))
            .and_then(Value::as_i64)
        {
            return h as i32;
        }
        match self.get_str("taskbar", "size", "normal").as_str() {
            "small" => 30,
            "large" => 48,
            _ => 40,
        }
    }

    pub fn toast_corner(&self) -> String {
        let c = self.get_str("notes", "toast_corner", "auto");
        if matches!(
            c.as_str(),
            "bottom-right" | "top-right" | "bottom-left" | "top-left"
        ) {
            return c;
        }
        match self.get_str("taskbar", "edge", "bottom").as_str() {
            "top" => "top-right".into(),
            "left" => "bottom-left".into(),
            _ => "bottom-right".into(),
        }
    }

    pub fn accent(&self) -> String {
        self.values
            .get("accent")
            .and_then(|m| m.get("accent"))
            .and_then(Value::as_str)
            .and_then(shell_theme::parse_hex)
            .unwrap_or_else(|| DEFAULT_ACCENT.to_string())
    }

    pub fn shown_colour(&self, part: &str, extra: &str) -> String {
        if part == "accent" {
            self.accent()
        } else {
            self.bar_colour(extra)
        }
    }

    pub fn bar_colour(&self, name: &str) -> String {
        let key = format!("colors.{name}");
        if let Some(hex) = self
            .values
            .get("taskbar")
            .and_then(|m| m.get(&key))
            .and_then(Value::as_str)
            .and_then(shell_theme::parse_hex)
        {
            return hex;
        }
        if name == "accent" {
            return self.accent();
        }
        let light = self.get_str("mode", "shell", "dark") == "light";
        bar_look_color(light, name).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_style_round_trips_classic_modern_dots() {
        for &v in BUTTON_STYLES {
            assert_eq!(normalize_button_style(v), v);
            let mut sc = Scene::blank();
            sc.readable.insert("frames".into(), Ok(()));
            sc.set("frames", "button_style", json!("classic"), false);
            sc.set("frames", "button_style", json!(v), false);
            assert_eq!(sc.get_str("frames", "button_style", "?"), v, "set -> get");
            let preset = sc.to_preset("Round trip");
            let saved = preset.pointer("/parts/frames/button_style").and_then(Value::as_str);
            assert_eq!(saved, Some(v), "preset carries {v}");
        }
        assert_eq!(BUTTON_STYLES, &["classic", "modern", "dots"]);
        // The picker offers exactly these values.
        let spec = element_spec("close");
        let prop = spec.props.iter().find(|p| p.key == "button_style").expect("button_style prop");
        assert!(matches!(prop.kind, PropKind::Choice(c) if c == BUTTON_STYLES));
    }

    #[test]
    fn button_style_defaults_to_classic_and_migrates_old_values() {
        assert_eq!(Scene::blank().get_str("frames", "button_style", "?"), "classic");
        for (old, new) in [("current", "classic"), ("flat", "classic"), ("outline", "classic"), (" MODERN ", "modern"), ("Dots", "dots"), ("bubbles", "classic")] {
            assert_eq!(normalize_button_style(old), new, "{old}");
            let mut sc = Scene::blank();
            sc.set("frames", "button_style", json!(old), false);
            assert_eq!(sc.get_str("frames", "button_style", "?"), new, "{old} stored as {new}");
        }
        // Presets written by older Studio builds are migrated before they are applied.
        let legacy = json!({"parts": {"frames": {"button_style": "outline", "border": 2}, "taskbar": {"button_style": "flat"}}});
        let fixed = presets::normalize_preset(&legacy);
        assert_eq!(fixed.pointer("/parts/frames/button_style"), Some(&json!("classic")));
        assert_eq!(fixed.pointer("/parts/frames/border"), Some(&json!(2)));
        assert_eq!(fixed.pointer("/parts/taskbar/button_style"), Some(&json!("flat")), "other parts untouched");
        let modern = json!({"parts": {"frames": {"button_style": "dots"}}});
        assert_eq!(presets::normalize_preset(&modern), modern);
        // Other keys are never touched.
        let mut sc = Scene::blank();
        sc.set("frames", "title_alignment", json!("Center"), false);
        assert_eq!(sc.get_str("frames", "title_alignment", "?"), "Center");
    }
}
