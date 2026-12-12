//! Presets engine (parts, snapshot, plan, apply + backup, roll back, `.nfua-theme` zip,
//! user presets library) mirroring `nfua_studio/presets.py`.

use crate::apply as applymod;
use crate::catalog::{apps_dir, Catalog};
use crate::gate;
use crate::iconlook;
use crate::packs;
use crate::store::{self, format_date_today, format_timestamp_now, SHORT};
use crate::userlayer::{self, ChoiceEntry};
use crate::zipio;
use nfua_common_rs::{config, i18n};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme as shell_theme;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const FORMAT: i64 = 1;
pub const KIND: &str = "nfua-theme";
pub const EXT: &str = ".nfua-theme";
pub const LIST_NAME: &str = "theme.json";
pub const DEFAULT_NAME: &str = "NFUA default";
pub const FONT_ROLES: &[&str] = &["ui", "mono", "serif", "symbol"];
pub const WALLPAPER_STYLES: &[&str] = &["fill", "fit", "stretch", "center", "tile", "span"];
pub const WALLPAPER_MODES: &[&str] = &["picture", "color", "slideshow"];

pub struct HookSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub app: &'static str,
    pub keys: &'static [&'static str],
    pub set_json: bool,
}

pub const HOOK_PARTS: &[HookSpec] = &[
    HookSpec {
        id: "taskbar",
        title: "Taskbar",
        app: "nfua-taskbar",
        keys: &[
            "accent",
            "alignment",
            "autohide",
            "edge",
            "hard_edge",
            "height",
            "rows",
            "size",
            "small_buttons",
            "style",
            "vertical_width",
            "search.mode",
            "search.box_width",
            "search.icon_size",
            "tasks.button_width",
            "tasks.combine",
            "tasks.gap",
            "tasks.icon_size",
            "tasks.icon_scale",
            "tasks.icon_fill",
            "tasks.label_width",
            "tasks.optical_size",
            "tasks.progress_look",
            "tasks.running_line_px",
            "tasks.running_style",
            "tasks.badges",
            "tray.icon_size",
            "tray.padding",
            "peek.width",
            "start.logo_pattern",
            "start.logo_colours",
            "start.logo_gap",
            "start.logo_off",
            "start.logo_low_contrast",
            "start.width",
            "taskview.icon_size",
            "network.icon_size",
            "volume.icon_size",
            "actioncenter.icon_size",
            "clock.padding",
            "colors.background",
            "colors.edge",
            "colors.hover",
            "colors.pressed",
            "colors.running",
            "colors.running_line",
            "colors.active",
            "colors.active_line",
            "colors.text",
            "colors.accent",
            "colors.flyout",
        ],
        set_json: false,
    },
    HookSpec {
        id: "startmenu",
        title: "Start menu",
        app: "nfua-startmenu",
        keys: &[
            "left_theme",
            "home_max",
            "hover_ms",
            "width",
            "right_width",
            "height",
            "row_height",
            "icon_size",
            "font_px",
            "font_role",
        ],
        set_json: false,
    },
    HookSpec {
        id: "frames",
        title: "Window frames",
        app: "nfua-frames",
        keys: &[
            "title_height",
            "border",
            "border_color",
            "title_active",
            "title_inactive",
            "text_active",
            "text_inactive",
            "close_hover",
            "close_pressed",
            "title_alignment",
            "show_app_icon",
            "button_layout",
            "accent_border",
            "accent_color",
            "button_style",
            "corner_radius",
            "title_font",
            "title_font_size",
            "title_font_bold",
        ],
        set_json: true,
    },
    HookSpec {
        id: "alttab",
        title: "Task switcher",
        app: "nfua-alttab",
        keys: &["thumb_height", "font_px", "scale"],
        set_json: false,
    },
    HookSpec {
        id: "notes",
        title: "Notification Center",
        app: "nfua-actioncenter",
        keys: &[
            "panel_width",
            "tile_columns",
            "tile_height",
            "accent_tiles",
            "toast_corner",
        ],
        set_json: false,
    },
    HookSpec {
        id: "desktop",
        title: "Desktop icons",
        app: "nfua-desktop",
        keys: &[
            "icon_size",
            "label.font",
            "label.size_pt",
            "label.smooth",
            "label.shadow",
            "label.lines",
            "label.line_height",
            "label.letter_spacing",
        ],
        set_json: false,
    },
];

pub fn part_title(pid: &str) -> String {
    match pid {
        "mode" => "Dark and light mode".into(),
        "accent" => "Accent colour".into(),
        "fonts" => "Fonts by role".into(),
        "icons" => "Icons".into(),
        "iconlook" => "Icon look".into(),
        "wallpaper" => "Desktop background".into(),
        other => HOOK_PARTS
            .iter()
            .find(|h| h.id == other)
            .map(|h| h.title.to_string())
            .unwrap_or_else(|| other.to_string()),
    }
}

pub fn tr_part_title(pid: &str) -> String {
    i18n::tr_dyn(&part_title(pid)).into_owned()
}

pub fn value_text(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "on" } else { "off" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
    }
}

pub fn show_value(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => i18n::tr(if *b { "On" } else { "Off" }).into(),
        Value::Object(o) if o.contains_key("source") => {
            let src = o.get("source").and_then(Value::as_str).unwrap_or("");
            match o.get("tint").and_then(Value::as_bool) {
                Some(true) => format!("{src}  ({})", i18n::tr_dyn("recoloured")),
                Some(false) => format!("{src}  ({})", i18n::tr_dyn("own colours")),
                None => src.to_string(),
            }
        }
        Value::Array(_) | Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
    }
}

fn check_harness_fence(program: &Path) -> Result<(), String> {
    if env::var("NFUA_HARNESS")
        .map(|v| v.is_empty())
        .unwrap_or(true)
    {
        return Ok(());
    }
    let real_home = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .to_string()
        } else {
            String::new()
        }
    };
    if real_home.is_empty() {
        return Ok(());
    }
    let real = fs::canonicalize(&real_home).unwrap_or_else(|_| PathBuf::from(&real_home));
    let fake_home = env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|h| fs::canonicalize(&h).unwrap_or_else(|_| PathBuf::from(h)));
    let rp = fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    let local_bin = real.join(".local");
    if rp.starts_with(&local_bin)
        || (rp.starts_with(&real)
            && fake_home
                .as_ref()
                .map(|fh| fh == &real || !rp.starts_with(fh))
                .unwrap_or(true))
    {
        let base = program
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("program");
        return Err(format!("a test never runs the real {base}"));
    }
    Ok(())
}

fn resolve_app_argv(app: &str) -> Option<(PathBuf, Vec<String>)> {
    if let Some(cmd) = applymod::find_command(app) {
        return Some((cmd, Vec::new()));
    }
    if let Some(base) = apps_dir() {
        let script = base.join(app).join("run.py");
        if script.is_file() {
            if let Some(py) = applymod::find_command("python3") {
                return Some((py, vec![script.to_string_lossy().to_string()]));
            }
        }
    }
    None
}

fn app_available(app: &str) -> bool {
    resolve_app_argv(app).is_some()
}

fn run_app_hook(app: &str, args: &[String]) -> Result<(i32, String, String), String> {
    let Some((prog, mut prefix)) = resolve_app_argv(app) else {
        return Err(format!("{app} is not installed"));
    };
    check_harness_fence(&prog)?;
    if let Some(first_script) = prefix.first() {
        check_harness_fence(Path::new(first_script))?;
    }
    prefix.extend_from_slice(args);
    let out = Command::new(&prog)
        .args(&prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("{app} did not answer ({e})"))?;
    let rc = out.status.code().unwrap_or(1);
    Ok((
        rc,
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

fn hook_read(app: &str, keys: Option<&[&str]>) -> Result<Map<String, Value>, String> {
    let (_, stdout, stderr) = run_app_hook(app, &["--status".to_string()])?;
    let st: Value = serde_json::from_str(&stdout).map_err(|_| {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let short: String = detail.chars().take(200).collect();
        format!("{app} --status gave no JSON ({short})")
    })?;
    let Some(settings) = st.get("settings").and_then(Value::as_object) else {
        return Err(format!("{app} --status has no settings"));
    };
    match keys {
        None => Ok(settings.clone()),
        Some(ks) => {
            let mut out = Map::new();
            for &k in ks {
                if let Some(v) = settings.get(k) {
                    out.insert(k.to_string(), v.clone());
                }
            }
            Ok(out)
        }
    }
}

#[derive(Debug, Clone)]
pub struct PartWriteOutcome {
    pub done: Vec<String>,
    pub refused: BTreeMap<String, String>,
    pub error: Option<String>,
}

impl PartWriteOutcome {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("done".into(), json!(self.done));
        obj.insert("refused".into(), json!(self.refused));
        if let Some(err) = &self.error {
            obj.insert("error".into(), json!(err));
        }
        Value::Object(obj)
    }

    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.refused.is_empty()
    }
}

fn hook_write(
    app: &str,
    allowed_keys: Option<&[&str]>,
    set_json: bool,
    values: &Map<String, Value>,
) -> Result<PartWriteOutcome, String> {
    let mut filtered: BTreeMap<String, Value> = BTreeMap::new();
    for (k, v) in values {
        if allowed_keys
            .map(|ks| ks.contains(&k.as_str()))
            .unwrap_or(true)
        {
            filtered.insert(k.clone(), v.clone());
        }
    }
    if filtered.is_empty() {
        return Ok(PartWriteOutcome {
            done: Vec::new(),
            refused: BTreeMap::new(),
            error: None,
        });
    }
    if set_json {
        let mut obj = Map::new();
        for (k, v) in &filtered {
            obj.insert(k.clone(), v.clone());
        }
        let payload = serde_json::to_string(&Value::Object(obj)).unwrap_or_default();
        let (rc, _, _) = run_app_hook(app, &["--set-json".into(), payload])?;
        if rc == 0 {
            return Ok(PartWriteOutcome {
                done: filtered.keys().cloned().collect(),
                refused: BTreeMap::new(),
                error: None,
            });
        }
    } else {
        let mut args = vec!["--set".to_string()];
        for (k, v) in &filtered {
            args.push(format!("{k}={}", value_text(v)));
        }
        let (rc, _, _) = run_app_hook(app, &args)?;
        if rc == 0 {
            return Ok(PartWriteOutcome {
                done: filtered.keys().cloned().collect(),
                refused: BTreeMap::new(),
                error: None,
            });
        }
    }
    // Fallback key by key so one refused key does not block the rest
    let mut done = Vec::new();
    let mut refused = BTreeMap::new();
    for (k, v) in &filtered {
        let (rc, stdout, stderr) =
            run_app_hook(app, &["--set".into(), format!("{k}={}", value_text(v))])?;
        if rc == 0 {
            done.push(k.clone());
        } else {
            let msg = if !stderr.trim().is_empty() {
                stderr.trim().lines().last().unwrap_or("refused")
            } else if !stdout.trim().is_empty() {
                stdout.trim().lines().last().unwrap_or("refused")
            } else {
                "refused"
            };
            refused.insert(k.clone(), msg.chars().take(200).collect());
        }
    }
    Ok(PartWriteOutcome {
        done,
        refused,
        error: None,
    })
}

/// Ordered list of all part IDs available on this system.
pub fn available_part_ids() -> Vec<String> {
    let mut out = vec![
        "mode".to_string(),
        "accent".to_string(),
        "fonts".to_string(),
        "icons".to_string(),
    ];
    if !iconlook::load().families.is_empty() {
        out.push("iconlook".to_string());
    }
    for h in HOOK_PARTS {
        if app_available(h.app) {
            out.push(h.id.to_string());
        }
    }
    if app_available("nfua-desktop") {
        out.push("wallpaper".to_string());
    }
    out
}

pub fn read_part(pid: &str) -> Result<Map<String, Value>, String> {
    match pid {
        "mode" => {
            let snap = shell_theme::current_theme();
            let mut m = Map::new();
            m.insert("apps".into(), json!(snap.apps_mode.as_str()));
            m.insert("shell".into(), json!(snap.shell_mode.as_str()));
            Ok(m)
        }
        "accent" => {
            let raw = config::read(&shell_theme::theme_file());
            let acc = raw
                .get("accent")
                .and_then(Value::as_str)
                .and_then(shell_theme::parse_hex);
            let mut m = Map::new();
            m.insert(
                "accent".into(),
                acc.map(|s| json!(s)).unwrap_or(Value::Null),
            );
            Ok(m)
        }
        "fonts" => {
            let raw = config::read(&shell_theme::font_roles_file());
            let mut m = Map::new();
            for &r in FONT_ROLES {
                let val = raw.get(r).cloned().unwrap_or(Value::Null);
                m.insert(r.to_string(), val);
            }
            Ok(m)
        }
        "icons" => {
            let ch = userlayer::user_choices();
            let mut m = Map::new();
            for (k, v) in ch {
                m.insert(k, v.to_json());
            }
            Ok(m)
        }
        "iconlook" => {
            let data = iconlook::load();
            let choices = userlayer::user_choices();
            let mut out = Map::new();
            let mut app_cache: BTreeMap<String, Option<Map<String, Value>>> = BTreeMap::new();
            for fam in &data.families {
                if fam.kind == "slots" {
                    let cur = iconlook::current_slots(&data, fam, &choices);
                    out.insert(
                        fam.id.clone(),
                        cur.map(|s| json!(s)).unwrap_or(Value::Null),
                    );
                    continue;
                }
                let Some(app) = &fam.app else {
                    continue;
                };
                let Some(key) = &fam.key else {
                    continue;
                };
                if !app_cache.contains_key(app) {
                    let settings = if app_available(app) {
                        hook_read(app, None).ok()
                    } else {
                        None
                    };
                    app_cache.insert(app.clone(), settings);
                }
                let Some(Some(settings)) = app_cache.get(app) else {
                    continue;
                };
                let Some(v) = settings.get(key) else {
                    continue;
                };
                let matched = fam
                    .variants
                    .iter()
                    .find(|var| var.value.as_ref() == Some(v))
                    .map(|var| var.id.clone());
                out.insert(
                    fam.id.clone(),
                    matched.map(|s| json!(s)).unwrap_or(Value::Null),
                );
            }
            Ok(out)
        }
        "wallpaper" => {
            let s = hook_read("nfua-desktop", None)?;
            if !s.contains_key("wallpaper.image") && !s.contains_key("wallpaper.color") {
                return Err(
                    "the desktop's --status has no wallpaper settings (an older desktop)".into(),
                );
            }
            let image = s
                .get("wallpaper.image")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let style = s
                .get("wallpaper.style")
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .unwrap_or("fill")
                .to_string();
            let color = s
                .get("wallpaper.color")
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .unwrap_or("#000000")
                .to_string();
            let raw_mode = s
                .get("wallpaper.mode")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mode = if WALLPAPER_MODES.contains(&raw_mode) {
                raw_mode.to_string()
            } else if !image.is_empty() {
                "picture".to_string()
            } else {
                "color".to_string()
            };
            let mut m = Map::new();
            m.insert("mode".into(), json!(mode));
            m.insert("image".into(), json!(image));
            m.insert("style".into(), json!(style));
            m.insert("color".into(), json!(color));
            Ok(m)
        }
        other => {
            if let Some(h) = HOOK_PARTS.iter().find(|h| h.id == other) {
                hook_read(h.app, Some(h.keys))
            } else {
                Err(format!("unknown part {other}"))
            }
        }
    }
}

pub fn write_part(pid: &str, values: &Map<String, Value>) -> Result<PartWriteOutcome, String> {
    match pid {
        "mode" => {
            let mut changes = Map::new();
            let mut done = Vec::new();
            let mut refused = BTreeMap::new();
            for (k, v) in values {
                if (k == "apps" || k == "shell")
                    && matches!(v.as_str(), Some("dark" | "light"))
                {
                    changes.insert(k.clone(), v.clone());
                    done.push(k.clone());
                } else {
                    refused.insert(k.clone(), "needs dark or light".into());
                }
            }
            done.sort();
            if !changes.is_empty() {
                if let Some(a) = changes.get("apps").cloned() {
                    changes.insert("mode".into(), a);
                }
                config::merge_write(&shell_theme::theme_file(), &changes, &[], true)?;
            }
            Ok(PartWriteOutcome {
                done,
                refused,
                error: None,
            })
        }
        "accent" => {
            let mut refused = BTreeMap::new();
            for k in values.keys() {
                if k != "accent" {
                    refused.insert(k.clone(), "unknown key".into());
                }
            }
            let Some(val) = values.get("accent") else {
                return Ok(PartWriteOutcome {
                    done: Vec::new(),
                    refused,
                    error: None,
                });
            };
            let path = shell_theme::theme_file();
            match val {
                Value::Null => {
                    config::merge_write(&path, &Map::new(), &["accent"], true)?;
                }
                Value::String(s) => {
                    let Some(norm) = shell_theme::parse_hex(s) else {
                        refused.insert("accent".into(), "needs a colour like #1a2b3c".into());
                        return Ok(PartWriteOutcome {
                            done: Vec::new(),
                            refused,
                            error: None,
                        });
                    };
                    let mut ch = Map::new();
                    ch.insert("accent".into(), json!(norm));
                    config::merge_write(&path, &ch, &[], true)?;
                }
                _ => {
                    refused.insert("accent".into(), "needs a colour like #1a2b3c".into());
                    return Ok(PartWriteOutcome {
                        done: Vec::new(),
                        refused,
                        error: None,
                    });
                }
            }
            Ok(PartWriteOutcome {
                done: vec!["accent".into()],
                refused,
                error: None,
            })
        }
        "fonts" => {
            let path = shell_theme::font_roles_file();
            let mut changes = Map::new();
            let mut removals: Vec<&str> = Vec::new();
            let mut done = Vec::new();
            let mut refused = BTreeMap::new();
            for (r, v) in values {
                if !FONT_ROLES.contains(&r.as_str()) {
                    refused.insert(r.clone(), "unknown role".into());
                    continue;
                }
                match v {
                    Value::Null => {
                        if let Some(&static_r) = FONT_ROLES.iter().find(|&&x| x == r) {
                            removals.push(static_r);
                        }
                        done.push(r.clone());
                    }
                    Value::String(s) if !s.trim().is_empty() => {
                        changes.insert(r.clone(), json!(s.trim()));
                        done.push(r.clone());
                    }
                    Value::Object(o) if o.get("family").and_then(Value::as_str).is_some() => {
                        changes.insert(r.clone(), Value::Object(o.clone()));
                        done.push(r.clone());
                    }
                    _ => {
                        refused.insert(r.clone(), "needs a font family or null".into());
                    }
                }
            }
            done.sort();
            if !changes.is_empty() || !removals.is_empty() {
                config::merge_write(&path, &changes, &removals, true)?;
            }
            Ok(PartWriteOutcome {
                done,
                refused,
                error: None,
            })
        }
        "icons" => {
            let now = userlayer::user_choices();
            let mut changes: BTreeMap<String, Option<ChoiceEntry>> = BTreeMap::new();
            for s in now.keys() {
                if !values.contains_key(s) {
                    changes.insert(s.clone(), None);
                }
            }
            for (s, e) in values {
                if let Some(src) = e.get("source").and_then(Value::as_str) {
                    changes.insert(
                        s.clone(),
                        Some(ChoiceEntry {
                            source: src.to_string(),
                            tint: e.get("tint").and_then(Value::as_bool),
                        }),
                    );
                }
            }
            if !changes.is_empty() {
                store::save(&changes, "Preset icons").map_err(|e| e.to_string())?;
            }
            let mut done: Vec<String> = values.keys().cloned().collect();
            done.sort();
            Ok(PartWriteOutcome {
                done,
                refused: BTreeMap::new(),
                error: None,
            })
        }
        "iconlook" => {
            let data = iconlook::load();
            let mut done: Vec<String> = Vec::new();
            let mut refused: BTreeMap<String, String> = BTreeMap::new();
            let mut slot_changes: BTreeMap<String, Option<ChoiceEntry>> = BTreeMap::new();
            let mut by_app: BTreeMap<String, Vec<(String, String, Value)>> = BTreeMap::new();

            for (fid, v) in values {
                let Some(fam) = data.families.iter().find(|f| &f.id == fid) else {
                    refused.insert(fid.clone(), "no such icon family".into());
                    continue;
                };
                if v.is_null() {
                    continue;
                }
                let Some(vid) = v.as_str() else {
                    refused.insert(fid.clone(), "variant must be text".into());
                    continue;
                };
                let Some(var) = fam.variants.iter().find(|x| x.id == vid) else {
                    let avail = fam
                        .variants
                        .iter()
                        .map(|x| x.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    refused.insert(fid.clone(), format!("no variant '{vid}' (has {avail})"));
                    continue;
                };
                if fam.kind == "slots" {
                    match iconlook::slot_changes(&data, fam, vid) {
                        Ok((ch, missing)) => {
                            slot_changes.extend(ch);
                            done.push(fid.clone());
                            if !missing.is_empty() {
                                refused.insert(
                                    format!("{fid}.missing"),
                                    format!(
                                        "no picture in the set for: {} (those keep the apps' own)",
                                        missing.join(", ")
                                    ),
                                );
                            }
                        }
                        Err(e) => {
                            refused.insert(fid.clone(), e.chars().take(200).collect());
                        }
                    }
                } else if let (Some(app), Some(key), Some(val)) =
                    (&fam.app, &fam.key, &var.value)
                {
                    by_app
                        .entry(app.clone())
                        .or_default()
                        .push((fid.clone(), key.clone(), val.clone()));
                }
            }

            if !slot_changes.is_empty() {
                if let Err(e) = store::save(&slot_changes, "Icon look") {
                    let err_s: String = e.to_string().chars().take(200).collect();
                    let slot_fids: BTreeSet<String> = data
                        .families
                        .iter()
                        .filter(|f| f.kind == "slots")
                        .map(|f| f.id.clone())
                        .collect();
                    done.retain(|fid| {
                        if slot_fids.contains(fid) {
                            refused.insert(fid.clone(), err_s.clone());
                            false
                        } else {
                            true
                        }
                    });
                }
            }

            for (app, items) in by_app {
                if !app_available(&app) {
                    for (fid, _, _) in items {
                        refused.insert(fid, format!("{app} is not installed"));
                    }
                    continue;
                }
                let mut map = Map::new();
                for (_, k, v) in &items {
                    map.insert(k.clone(), v.clone());
                }
                match hook_write(&app, None, false, &map) {
                    Ok(res) => {
                        for (fid, k, _) in items {
                            if res.done.contains(&k) {
                                done.push(fid);
                            } else {
                                refused.insert(
                                    fid,
                                    res.refused
                                        .get(&k)
                                        .cloned()
                                        .unwrap_or_else(|| "refused".into()),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        for (fid, _, _) in items {
                            refused.insert(fid, e.clone());
                        }
                    }
                }
            }
            done.sort();
            Ok(PartWriteOutcome {
                done,
                refused,
                error: None,
            })
        }
        "wallpaper" => {
            let mut refused = BTreeMap::new();
            let mut send = Map::new();
            for (k, v) in values {
                match k.as_str() {
                    "mode" => {
                        if v.as_str().map(|s| WALLPAPER_MODES.contains(&s)).unwrap_or(false) {
                            send.insert("wallpaper.mode".into(), v.clone());
                        } else {
                            refused.insert(
                                k.clone(),
                                format!("needs one of {}", WALLPAPER_MODES.join(", ")),
                            );
                        }
                    }
                    "style" => {
                        if v.as_str().map(|s| WALLPAPER_STYLES.contains(&s)).unwrap_or(false) {
                            send.insert("wallpaper.style".into(), v.clone());
                        } else {
                            refused.insert(
                                k.clone(),
                                format!("needs one of {}", WALLPAPER_STYLES.join(", ")),
                            );
                        }
                    }
                    "image" => {
                        let s = v.as_str().unwrap_or("");
                        if !s.is_empty() && !Path::new(s).is_file() {
                            refused.insert(k.clone(), format!("the picture is not there: {s}"));
                        } else {
                            send.insert("wallpaper.image".into(), json!(s));
                        }
                    }
                    "color" => {
                        send.insert("wallpaper.color".into(), v.clone());
                    }
                    _ => {
                        refused.insert(k.clone(), "unknown key".into());
                    }
                }
            }
            let r = hook_write("nfua-desktop", None, false, &send)?;
            let done = r
                .done
                .into_iter()
                .map(|k| k.strip_prefix("wallpaper.").unwrap_or(&k).to_string())
                .collect();
            for (k, why) in r.refused {
                refused.insert(k.strip_prefix("wallpaper.").unwrap_or(&k).to_string(), why);
            }
            Ok(PartWriteOutcome {
                done,
                refused,
                error: None,
            })
        }
        other => {
            if let Some(h) = HOOK_PARTS.iter().find(|h| h.id == other) {
                hook_write(h.app, Some(h.keys), h.set_json, values)
            } else {
                Err(format!("unknown part {other}"))
            }
        }
    }
}

pub fn snapshot(ids: Option<&BTreeSet<String>>, name: &str) -> Value {
    let mut parts_obj = Map::new();
    let mut unreadable = Map::new();
    for pid in available_part_ids() {
        if let Some(filter) = ids {
            if !filter.contains(&pid) {
                continue;
            }
        }
        match read_part(&pid) {
            Ok(m) => {
                parts_obj.insert(pid, Value::Object(m));
            }
            Err(e) => {
                unreadable.insert(pid, json!(e));
            }
        }
    }
    let mut root = Map::new();
    root.insert("format".into(), json!(FORMAT));
    root.insert("kind".into(), json!(KIND));
    root.insert("name".into(), json!(name));
    root.insert("author".into(), json!(""));
    root.insert("made".into(), json!(format_date_today()));
    root.insert("parts".into(), Value::Object(parts_obj));
    if !unreadable.is_empty() {
        root.insert("unreadable".into(), Value::Object(unreadable));
    }
    Value::Object(root)
}

pub fn check_preset(preset: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(obj) = preset.as_object() else {
        return vec![format!("not a preset of format {FORMAT}")];
    };
    if obj.get("kind").and_then(Value::as_str) != Some(KIND)
        || obj.get("format").and_then(Value::as_i64) != Some(FORMAT)
    {
        return vec![format!("not a preset of format {FORMAT}")];
    }
    let Some(parts) = obj.get("parts").and_then(Value::as_object) else {
        return vec!["\"parts\" must be an object".to_string()];
    };
    for (pid, v) in parts {
        if !v.is_object() {
            out.push(format!("part {pid} must be an object"));
        }
    }
    out
}

pub fn backup_dir() -> PathBuf {
    paths::app_dir(XdgKind::State, SHORT)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::State).join("nfua").join(SHORT))
        .join("preset-backups")
}

pub fn backups() -> Vec<PathBuf> {
    let d = backup_dir();
    let Ok(rd) = fs::read_dir(&d) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    names.into_iter().map(|n| d.join(n)).collect()
}

#[derive(Debug, Clone)]
pub struct ApplyResult {
    pub name: String,
    pub backup: Option<PathBuf>,
    pub parts: BTreeMap<String, PartWriteOutcome>,
    pub launchers: Option<Value>,
}

impl ApplyResult {
    pub fn ok(&self) -> bool {
        self.parts.values().all(PartWriteOutcome::is_ok)
    }

    pub fn as_dict(&self) -> Value {
        let mut pm = Map::new();
        for (k, v) in &self.parts {
            pm.insert(k.clone(), v.to_json());
        }
        json!({
            "preset": self.name,
            "backup": self.backup.as_ref().map(|p| p.to_string_lossy().to_string()),
            "ok": self.ok(),
            "parts": pm,
            "launchers": self.launchers,
        })
    }
}

/// Copy of `preset` with values older Studio builds wrote mapped onto today's ones:
/// `frames.button_style` becomes `"classic"` / `"modern"` / `"dots"` (the values `nfua-wm`,
/// Personalization and Settings read). Everything else is untouched.
pub fn normalize_preset(preset: &Value) -> Value {
    let mut out = preset.clone();
    if let Some(style) = out.pointer_mut("/parts/frames/button_style") {
        if let Some(raw) = style.as_str() {
            *style = Value::String(crate::scene::normalize_button_style(raw).to_string());
        }
    }
    out
}

pub fn apply_preset(
    preset: &Value,
    backup: bool,
    extra_backup_ids: Option<&BTreeSet<String>>,
) -> Result<ApplyResult, store::StoreError> {
    gate::check().map_err(store::StoreError::Refused)?;
    let normalized = normalize_preset(preset);
    let preset = &normalized;
    let bad = check_preset(preset);
    if !bad.is_empty() {
        return Err(store::StoreError::Failed(bad.join("; ")));
    }
    let avail = available_part_ids();
    let avail_set: BTreeSet<String> = avail.iter().cloned().collect();
    let Some(parts_obj) = preset.get("parts").and_then(Value::as_object) else {
        return Err(store::StoreError::Failed("\"parts\" must be an object".into()));
    };
    let want: Vec<String> = avail
        .iter()
        .filter(|pid| parts_obj.contains_key(*pid))
        .cloned()
        .collect();

    let mut backup_path: Option<PathBuf> = None;
    let mut unreadable: BTreeMap<String, String> = BTreeMap::new();

    if backup {
        let mut ids: BTreeSet<String> = want.iter().cloned().collect();
        if let Some(ex) = extra_backup_ids {
            ids.extend(ex.iter().cloned());
        }
        let pname = preset
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("preset");
        let mut snap = snapshot(Some(&ids), &format!("Before {pname}"));
        if let Some(unr) = snap
            .as_object_mut()
            .and_then(|o| o.remove("unreadable"))
            .and_then(|v| v.as_object().cloned())
        {
            for (k, v) in unr {
                unreadable.insert(k, v.as_str().unwrap_or("").to_string());
            }
        }
        let has_parts = snap
            .get("parts")
            .and_then(Value::as_object)
            .map(|o| !o.is_empty())
            .unwrap_or(false);
        let want_has_unreadable = want.iter().any(|w| unreadable.contains_key(w));
        if has_parts || !want_has_unreadable {
            let d = backup_dir();
            let _ = fs::create_dir_all(&d);
            let p = d.join(format!(
                "before-{}-{}.json",
                format_timestamp_now(),
                std::process::id()
            ));
            let text = serde_json::to_string_pretty(&snap).unwrap_or_default() + "\n";
            config::atomic_write_text(&p, &text)
                .map_err(|e| store::StoreError::Failed(e.to_string()))?;
            backup_path = Some(p);
        }
    }

    let touches_icons = want
        .iter()
        .any(|w| (w == "icons" || w == "iconlook") && !unreadable.contains_key(w));
    let icons_before = if touches_icons {
        Some(userlayer::user_choices())
    } else {
        None
    };

    let mut res = ApplyResult {
        name: preset
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        backup: backup_path,
        parts: BTreeMap::new(),
        launchers: None,
    };

    for pid in &want {
        if let Some(why) = unreadable.get(pid) {
            res.parts.insert(
                pid.clone(),
                PartWriteOutcome {
                    done: Vec::new(),
                    refused: BTreeMap::new(),
                    error: Some(format!(
                        "cannot read current settings for backup ({why}); refused overwrite"
                    )),
                },
            );
            continue;
        }
        let vals = parts_obj
            .get(pid)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        match write_part(pid, &vals) {
            Ok(outcome) => {
                res.parts.insert(pid.clone(), outcome);
            }
            Err(e) => {
                res.parts.insert(
                    pid.clone(),
                    PartWriteOutcome {
                        done: Vec::new(),
                        refused: BTreeMap::new(),
                        error: Some(e),
                    },
                );
            }
        }
    }

    for pid in parts_obj.keys() {
        if !avail_set.contains(pid) {
            res.parts.insert(
                pid.clone(),
                PartWriteOutcome {
                    done: Vec::new(),
                    refused: BTreeMap::new(),
                    error: Some("not on this system (skipped)".into()),
                },
            );
        }
    }

    if let Some(before) = icons_before {
        let after = userlayer::user_choices();
        res.launchers = applymod::after_change(&before, &after, false);
    }

    Ok(res)
}

pub fn roll_back() -> Result<Option<ApplyResult>, store::StoreError> {
    gate::check().map_err(store::StoreError::Refused)?;
    let have = backups();
    let Some(last) = have.last() else {
        return Ok(None);
    };
    let text = fs::read_to_string(last).map_err(|e| store::StoreError::Failed(e.to_string()))?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| store::StoreError::Failed(e.to_string()))?;
    let mut res = apply_preset(&data, false, None)?;
    let has_err = res.parts.values().any(|r| r.error.is_some());
    if has_err {
        res.backup = Some(last.clone());
    } else {
        let _ = fs::remove_file(last);
    }
    Ok(Some(res))
}

pub fn fresh_parts() -> Value {
    let mut fonts = Map::new();
    for &r in FONT_ROLES {
        fonts.insert(r.to_string(), Value::Null);
    }
    json!({
        "mode": {"apps": "dark", "shell": "dark"},
        "accent": {"accent": null},
        "fonts": fonts,
        "icons": {},
    })
}

pub fn system_default_file() -> Option<PathBuf> {
    let dirs = env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".to_string());
    for d in dirs.split(':') {
        if d.starts_with('/') {
            let p = Path::new(d)
                .join("nfua")
                .join(SHORT)
                .join("default-preset.json");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn builtin_default() -> Value {
    let mut out = json!({
        "format": FORMAT,
        "kind": KIND,
        "name": DEFAULT_NAME,
        "author": "NFUA OS",
        "builtin": true,
        "parts": fresh_parts(),
    });
    if let Some(p) = system_default_file() {
        let bad = match fs::read_to_string(&p) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(data) => {
                    let b = check_preset(&data);
                    if b.is_empty() {
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("parts".into(), data["parts"].clone());
                            obj.insert("source".into(), json!(p.to_string_lossy()));
                        }
                    }
                    b
                }
                Err(e) => vec![e.to_string().chars().take(200).collect()],
            },
            Err(e) => vec![e.to_string().chars().take(200).collect()],
        };
        if !bad.is_empty() {
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "notes".into(),
                    json!([format!("{} not used: {}", p.display(), bad.join("; "))]),
                );
            }
        }
    }
    out
}

pub fn builtin_looks() -> Vec<Value> {
    let data = iconlook::load();
    let mut out = Vec::new();
    for (name, look) in &data.looks {
        if !look.is_empty() {
            out.push(json!({
                "format": FORMAT,
                "kind": KIND,
                "name": name,
                "author": "NFUA OS",
                "builtin": true,
                "parts": {"iconlook": look},
            }));
        }
    }
    out
}

pub fn library_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, SHORT)
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join(SHORT))
        .join("presets")
}

pub fn user_presets() -> Vec<(PathBuf, Value)> {
    let d = library_dir();
    let Ok(rd) = fs::read_dir(&d) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    let mut out = Vec::new();
    for n in names {
        let p = d.join(&n);
        if let Ok(text) = fs::read_to_string(&p) {
            if let Ok(data) = serde_json::from_str::<Value>(&text) {
                if check_preset(&data).is_empty() {
                    out.push((p, data));
                }
            }
        }
    }
    out
}

pub fn store_preset(preset: &Value, explicit_path: Option<&Path>) -> Result<PathBuf, store::StoreError> {
    gate::check().map_err(store::StoreError::Refused)?;
    let d = library_dir();
    fs::create_dir_all(&d).map_err(|e| store::StoreError::Failed(e.to_string()))?;
    let path = if let Some(p) = explicit_path {
        p.to_path_buf()
    } else {
        let raw_name = preset
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("preset")
            .to_lowercase();
        let safe: String = raw_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '-'
                }
            })
            .take(40)
            .collect();
        let stem = if safe.is_empty() { "preset" } else { &safe };
        let mut p = d.join(format!("{stem}.json"));
        let mut n = 1u32;
        while p.exists() {
            n += 1;
            p = d.join(format!("{stem}-{n}.json"));
        }
        p
    };
    let text = serde_json::to_string_pretty(preset)
        .map_err(|e| store::StoreError::Failed(e.to_string()))?
        + "\n";
    config::atomic_write_text(&path, &text)
        .map_err(|e| store::StoreError::Failed(e.to_string()))?;
    Ok(path)
}

pub fn delete_preset(path: &Path) -> Result<(), store::StoreError> {
    gate::check().map_err(store::StoreError::Refused)?;
    let lib = fs::canonicalize(library_dir()).unwrap_or_else(|_| library_dir());
    let par = path
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .unwrap_or_else(|| path.parent().unwrap_or_else(|| Path::new("")).to_path_buf());
    if par != lib {
        return Err(store::StoreError::Failed(
            "only presets in the user's list can be deleted".into(),
        ));
    }
    fs::remove_file(path).map_err(|e| store::StoreError::Failed(e.to_string()))
}

pub fn save_file(preset: &Value, dest: &Path) -> Result<PathBuf, String> {
    let mut data = preset.clone();
    let mut items: Vec<(String, Vec<u8>)> = Vec::new();
    let work = env::temp_dir().join(format!(
        "nfua-studio-theme-{}-{}",
        std::process::id(),
        format_timestamp_now()
    ));

    let res = (|| -> Result<PathBuf, String> {
        if let Some(icons_obj) = data
            .get("parts")
            .and_then(|p| p.get("icons"))
            .and_then(Value::as_object)
            .cloned()
        {
            if !icons_obj.is_empty() {
                let mut choices = BTreeMap::new();
                for (sid, e) in &icons_obj {
                    if let Some(src) = e.get("source").and_then(Value::as_str) {
                        choices.insert(
                            sid.clone(),
                            ChoiceEntry {
                                source: src.to_string(),
                                tint: e.get("tint").and_then(Value::as_bool),
                            },
                        );
                    }
                }
                let pack_dir = work.join("pack");
                fs::create_dir_all(&work).map_err(|e| e.to_string())?;
                let pname = data.get("name").and_then(Value::as_str).unwrap_or("");
                let exp = packs::export_pack(&pack_dir, pname, "", Some(&choices))?;
                let list_text = fs::read_to_string(pack_dir.join(packs::LIST_NAME))
                    .map_err(|e| e.to_string())?;
                let list_val: Value =
                    serde_json::from_str(&list_text).map_err(|e| e.to_string())?;
                let _ = fs::remove_file(pack_dir.join(packs::LIST_NAME));
                if let Some(parts) = data.get_mut("parts").and_then(Value::as_object_mut) {
                    parts.insert("icons".into(), list_val["slots"].clone());
                }
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("missing_icons".into(), exp["missing"].clone());
                }
                collect_dir_items(&pack_dir, &pack_dir, &mut items)?;
            }
        }

        if let Some(wp) = data
            .get_mut("parts")
            .and_then(|p| p.get_mut("wallpaper"))
            .and_then(Value::as_object_mut)
        {
            if let Some(img) = wp.get("image").and_then(Value::as_str).map(String::from) {
                let img_p = Path::new(&img);
                if !img.is_empty() && img_p.is_file() {
                    let fname = img_p.file_name().unwrap_or_default().to_string_lossy();
                    let rel = format!("wallpaper/{fname}");
                    if let Ok(bytes) = fs::read(img_p) {
                        wp.insert("image".into(), json!(rel));
                        items.push((rel, bytes));
                    }
                }
            }
        }

        let json_bytes =
            (serde_json::to_string_pretty(&data).map_err(|e| e.to_string())? + "\n").into_bytes();
        items.insert(0, (LIST_NAME.to_string(), json_bytes));
        zipio::write_zip(dest, &items)?;
        Ok(dest.to_path_buf())
    })();

    if work.is_dir() {
        let _ = fs::remove_dir_all(&work);
    }
    res
}

fn collect_dir_items(root: &Path, cur: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    if !cur.is_dir() {
        return Ok(());
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(cur)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_dir_items(root, &p, out)?;
        } else if p.is_file() {
            let rel = p
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&p).map_err(|e| e.to_string())?;
            out.push((rel, bytes));
        }
    }
    Ok(())
}

pub fn load_or_peek_file(
    path: &Path,
    cat: &Catalog,
    keep: bool,
) -> Result<(Value, Vec<String>), String> {
    let mut notes = Vec::new();
    if zipio::is_zip_file(path) {
        let temp = env::temp_dir().join(format!(
            "nfua-studio-theme-in-{}-{}",
            std::process::id(),
            format_timestamp_now()
        ));
        let res = (|| -> Result<(Value, Vec<String>), String> {
            let root = zipio::safe_unzip(path, &temp, LIST_NAME)?;
            let text = fs::read_to_string(root.join(LIST_NAME))
                .map_err(|e| format!("not a preset that can be read ({e})"))?;
            let mut data: Value = serde_json::from_str(&text)
                .map_err(|e| format!("not a preset that can be read ({e})"))?;
            let bad = check_preset(&data);
            if !bad.is_empty() {
                return Err(bad.join("; "));
            }
            if let Some(icons) = data
                .get("parts")
                .and_then(|p| p.get("icons"))
                .and_then(Value::as_object)
                .cloned()
            {
                if !icons.is_empty() {
                    let pack_list = json!({
                        "format": packs::FORMAT,
                        "kind": packs::KIND,
                        "name": data.get("name").and_then(Value::as_str).unwrap_or(""),
                        "slots": icons,
                    });
                    fs::write(
                        root.join(packs::LIST_NAME),
                        serde_json::to_string(&pack_list).unwrap_or_default(),
                    )
                    .map_err(|e| e.to_string())?;
                    let plan = packs::plan_import(&root, cat)?;
                    for r in &plan.rows {
                        if r.level == "error" || !r.known {
                            notes.push(format!("{}: {}", r.slot, r.messages.join("; ")));
                        }
                    }
                    if keep {
                        let kept = packs::keep_icons(&plan, "packs")?;
                        let mut kept_obj = Map::new();
                        for (k, v) in kept {
                            kept_obj.insert(k, v.to_json());
                        }
                        if let Some(parts) = data.get_mut("parts").and_then(Value::as_object_mut) {
                            parts.insert("icons".into(), Value::Object(kept_obj));
                        }
                    }
                }
            }
            if keep {
                if let Some(wp) = data
                    .get_mut("parts")
                    .and_then(|p| p.get_mut("wallpaper"))
                    .and_then(Value::as_object_mut)
                {
                    if let Some(rel) = wp
                        .get("image")
                        .and_then(Value::as_str)
                        .filter(|s| s.starts_with("wallpaper/"))
                        .map(String::from)
                    {
                        let src = root.join(&rel);
                        if !packs::inside_root(&src, &root) || !src.is_file() {
                            notes.push("wallpaper: the picture is missing from the preset".into());
                            wp.insert("image".into(), json!(""));
                        } else {
                            let wp_dir = paths::app_dir(XdgKind::Data, SHORT)
                                .unwrap_or_else(|_| {
                                    paths::xdg_base(XdgKind::Data).join("nfua").join(SHORT)
                                })
                                .join("wallpapers");
                            let _ = fs::create_dir_all(&wp_dir);
                            let fname = src.file_name().unwrap_or_default().to_string_lossy();
                            let dest =
                                wp_dir.join(format!("{}-{fname}", format_timestamp_now()));
                            if fs::copy(&src, &dest).is_ok() {
                                wp.insert("image".into(), json!(dest.to_string_lossy()));
                            }
                        }
                    }
                }
            }
            Ok((data, notes))
        })();
        let _ = fs::remove_dir_all(&temp);
        return res;
    }

    let text = fs::read_to_string(path)
        .map_err(|e| format!("not a preset that can be read ({e})"))?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| format!("not a preset that can be read ({e})"))?;
    let bad = check_preset(&data);
    if !bad.is_empty() {
        return Err(bad.join("; "));
    }
    Ok((data, notes))
}

pub fn find_preset(
    name_or_path: &str,
    cat: &Catalog,
    peek: bool,
) -> Result<(Value, Vec<String>), String> {
    let mut builtins = vec![builtin_default()];
    builtins.extend(builtin_looks());
    for b in builtins {
        if b.get("name").and_then(Value::as_str) == Some(name_or_path) {
            return Ok((b, Vec::new()));
        }
    }
    for (_, data) in user_presets() {
        if data.get("name").and_then(Value::as_str) == Some(name_or_path) {
            return Ok((data, Vec::new()));
        }
    }
    let p = Path::new(name_or_path);
    if p.is_file() {
        return load_or_peek_file(p, cat, !peek);
    }
    Err(format!("no preset named '{name_or_path}' and no such file"))
}

pub fn plan(preset: &Value) -> Result<Value, String> {
    let bad = check_preset(preset);
    if !bad.is_empty() {
        return Err(bad.join("; "));
    }
    let avail: BTreeSet<String> = available_part_ids().into_iter().collect();
    let Some(parts_obj) = preset.get("parts").and_then(Value::as_object) else {
        return Err("\"parts\" must be an object".into());
    };
    let mut parts_diff = Map::new();
    let mut skipped = Map::new();

    for (pid, want_val) in parts_obj {
        if !avail.contains(pid) {
            skipped.insert(pid.clone(), json!("not on this system"));
            continue;
        }
        let now = match read_part(pid) {
            Ok(m) => m,
            Err(e) => {
                skipped.insert(pid.clone(), json!(e));
                continue;
            }
        };
        let want = want_val.as_object().cloned().unwrap_or_default();
        let mut diff = Map::new();
        if pid == "icons" {
            let mut keys: BTreeSet<&String> = BTreeSet::new();
            keys.extend(now.keys());
            keys.extend(want.keys());
            for k in keys {
                let a = now.get(k).cloned().unwrap_or(Value::Null);
                let b = want.get(k).cloned().unwrap_or(Value::Null);
                if a != b {
                    diff.insert(k.clone(), json!([a, b]));
                }
            }
        } else {
            let allowed = HOOK_PARTS
                .iter()
                .find(|h| h.id == pid)
                .map(|h| h.keys);
            let mut keys: Vec<&String> = want.keys().collect();
            keys.sort();
            for k in keys {
                if let Some(ks) = allowed {
                    if !ks.contains(&k.as_str()) {
                        continue;
                    }
                }
                let a = now.get(k).cloned().unwrap_or(Value::Null);
                let b = want[k].clone();
                if a != b {
                    diff.insert(k.clone(), json!([a, b]));
                }
            }
        }
        parts_diff.insert(pid.clone(), Value::Object(diff));
    }

    let mut out = json!({
        "preset": preset.get("name").and_then(Value::as_str).unwrap_or(""),
        "parts": parts_diff,
        "skipped": skipped,
    });

    // Launcher plan preview if icons / iconlook changed
    let now_choices = userlayer::user_choices();
    let mut target = now_choices.clone();
    if let Some(icons_obj) = parts_obj.get("icons").and_then(Value::as_object) {
        target.clear();
        for (sid, e) in icons_obj {
            if let Some(src) = e.get("source").and_then(Value::as_str) {
                target.insert(
                    sid.clone(),
                    ChoiceEntry {
                        source: src.to_string(),
                        tint: e.get("tint").and_then(Value::as_bool),
                    },
                );
            }
        }
    }
    if let Some(look_obj) = parts_obj.get("iconlook").and_then(Value::as_object) {
        let data = iconlook::load();
        for (fid, v) in look_obj {
            if let Some(vid) = v.as_str() {
                if let Some(fam) = data.families.iter().find(|f| &f.id == fid && f.kind == "slots") {
                    if let Ok((ch, _)) = iconlook::slot_changes(&data, fam, vid) {
                        for (sid, e) in ch {
                            match e {
                                None => {
                                    target.remove(&sid);
                                }
                                Some(ent) => {
                                    target.insert(sid, ent);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let apps = applymod::launcher_apps(&now_choices, &target);
    if !apps.is_empty() {
        let back: Vec<String> = apps
            .iter()
            .filter(|a| !target.contains_key(&format!("{a}.app")))
            .cloned()
            .collect();
        let back_note = if back.is_empty() {
            String::new()
        } else {
            format!(" (the installed ones come back for {})", back.join(", "))
        };
        out["launchers"] = json!({
            "apps": apps,
            "back_to_installed": back,
            "then": format!("the library renders their launcher icons{back_note}; the Start menu's --restart when a file changed"),
        });
    }

    Ok(out)
}

pub fn listing() -> Value {
    let mut items = Vec::new();
    let mut builtins = vec![builtin_default()];
    builtins.extend(builtin_looks());
    for b in builtins {
        let mut pkeys: Vec<String> = b
            .get("parts")
            .and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        pkeys.sort();
        items.push(json!({
            "name": b["name"],
            "builtin": true,
            "parts": pkeys,
        }));
    }
    for (path, data) in user_presets() {
        let mut pkeys: Vec<String> = data
            .get("parts")
            .and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        pkeys.sort();
        items.push(json!({
            "name": data.get("name").and_then(Value::as_str).unwrap_or(""),
            "path": path.to_string_lossy(),
            "author": data.get("author").and_then(Value::as_str).unwrap_or(""),
            "parts": pkeys,
        }));
    }
    let parts_list: Vec<Value> = available_part_ids()
        .into_iter()
        .map(|pid| {
            let ks = HOOK_PARTS
                .iter()
                .find(|h| h.id == pid)
                .map(|h| json!(h.keys))
                .unwrap_or(Value::Null);
            json!({
                "id": pid,
                "title": part_title(&pid),
                "keys": ks,
            })
        })
        .collect();
    json!({
        "presets": items,
        "parts": parts_list,
        "backups": backups().len(),
    })
}
