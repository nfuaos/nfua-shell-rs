//! Start Logo Dynamic Rules (`logo-patterns.json`), `--logo-patterns`, `--logo-check`,
//! and `--logo-render` (`patterns.py`, `logorules.py`, `logorender.py` parity).
//!
//! **NFUA 3×3 LOGO RULE #1:** Every square of the 3×3 grid is rendered with STRICT 90° SHARP
//! CORNERS (`rx=0`, `ry=0`, exact integer pixel rectangles — NEVER rounded!).

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use nfua_common_rs::dialogs;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::glyphs::{logo_grid_geometry, Rgb};
use crate::palette::parse_hex_color;

pub const CONTRACT_VERSION: i64 = 1;
pub const RULE_PRIORITY: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SquareSpec {
    Base,
    Ink,
    Accent,
    Off,
    Color(Rgb),
}

impl SquareSpec {
    pub fn parse(s: &str) -> Result<Self, String> {
        let low = s.trim().to_ascii_lowercase();
        match low.as_str() {
            "base" => Ok(Self::Base),
            "ink" => Ok(Self::Ink),
            "accent" => Ok(Self::Accent),
            "off" => Ok(Self::Off),
            "red" => Ok(Self::Color((0xe8, 0x11, 0x23))),
            "green" => Ok(Self::Color((0x16, 0xc6, 0x0c))),
            "blue" => Ok(Self::Color(dialogs::NFUA_LOGO_BLUE)),
            "yellow" => Ok(Self::Color(dialogs::NFUA_LOGO_YELLOW)),
            _ => {
                if let Some(rgb) = parse_hex_color(&low) {
                    Ok(Self::Color(rgb))
                } else {
                    Err(format!(
                        "{s:?} is not #rrggbb / ink / accent / off / base"
                    ))
                }
            }
        }
    }

    pub fn as_json_string(&self) -> String {
        match self {
            Self::Base => "base".into(),
            Self::Ink => "ink".into(),
            Self::Accent => "accent".into(),
            Self::Off => "off".into(),
            Self::Color((r, g, b)) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlowColor {
    Accent,
    Fixed(Rgb),
}

impl GlowColor {
    pub fn as_json_string(&self) -> String {
        match self {
            Self::Accent => "accent".into(),
            Self::Fixed((r, g, b)) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoGlow {
    pub colour: GlowColor,
    pub strength: u8,
    pub size: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoAnim {
    None,
    Pulse,
    Breathe,
}

impl LogoAnim {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pulse => "pulse",
            Self::Breathe => "breathe",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoPattern {
    pub name: String,
    pub squares: [SquareSpec; 9],
    pub off_dark: bool,
    pub glow: Option<LogoGlow>,
    pub anim: LogoAnim,
    pub period_ms: u32,
}

impl LogoPattern {
    pub fn to_json(&self) -> Value {
        let sq: Vec<String> = self.squares.iter().map(SquareSpec::as_json_string).collect();
        let glow = self.glow.as_ref().map(|g| {
            json!({
                "colour": g.colour.as_json_string(),
                "strength": g.strength,
                "size": g.size,
            })
        });
        json!({
            "name": self.name,
            "squares": sq,
            "off": if self.off_dark { "dark" } else { "hidden" },
            "glow": glow,
            "anim": self.anim.as_str(),
            "period_ms": self.period_ms,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchBy {
    Process,
    Exe,
    WmClass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchWhen {
    Running,
    Front,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoRule {
    pub by: MatchBy,
    pub value: String,
    pub when: MatchWhen,
    pub pattern: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct LogoPatternsFile {
    pub patterns: BTreeMap<String, LogoPattern>,
    pub rules: Vec<LogoRule>,
}

#[derive(Debug, Clone, Default)]
pub struct WindowProgram {
    pub pid: u32,
    pub process: String,
    pub exe: String,
    pub cmdline: Vec<String>,
    pub wm_class: String,
    pub instance: String,
    pub title: String,
    pub front: bool,
}

pub fn logo_patterns_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_LOGO_PATTERNS") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskbar")
        .join("logo-patterns.json")
}

pub fn builtin_patterns() -> Vec<(&'static str, i64, LogoPattern)> {
    let mk = |name: &str, sq: [&str; 9], off_dark: bool, glow: Option<(&str, u8, u8)>| {
        let squares = std::array::from_fn(|i| SquareSpec::parse(sq[i]).unwrap_or(SquareSpec::Base));
        let glow = glow.and_then(|(c, s, sz)| {
            let colour = if c == "accent" {
                GlowColor::Accent
            } else {
                GlowColor::Fixed(parse_hex_color(c)?)
            };
            Some(LogoGlow {
                colour,
                strength: s,
                size: sz,
            })
        });
        LogoPattern {
            name: name.to_string(),
            squares,
            off_dark,
            glow,
            anim: LogoAnim::None,
            period_ms: 2400,
        }
    };
    vec![
        ("builtin:base", 0, mk("Plain logo", ["base"; 9], false, None)),
        (
            "builtin:clock",
            40,
            mk(
                "Clock timer running",
                [
                    "accent", "accent", "accent", "accent", "#ffd400", "accent", "accent",
                    "accent", "accent",
                ],
                false,
                None,
            ),
        ),
        (
            "builtin:preset-max-fps",
            45,
            mk("Preset: Max FPS", ["base"; 9], false, Some(("#ff374b", 60, 100))),
        ),
        (
            "builtin:preset-max-smoothness",
            45,
            mk(
                "Preset: Max Smoothness",
                ["base"; 9],
                false,
                Some(("#a855f7", 60, 100)),
            ),
        ),
        (
            "builtin:preset-max-beauty",
            45,
            mk(
                "Preset: Max Beauty",
                ["base"; 9],
                false,
                Some(("#38bdf8", 60, 100)),
            ),
        ),
        (
            "builtin:game",
            50,
            mk(
                "Game Mode",
                ["off", "green", "off", "green", "off", "green", "off", "green", "off"],
                false,
                None,
            ),
        ),
        (
            "builtin:mic",
            80,
            mk(
                "Microphone in use",
                ["base", "base", "base", "base", "red", "base", "base", "base", "base"],
                false,
                None,
            ),
        ),
        (
            "builtin:camera",
            81,
            mk(
                "Camera in use",
                [
                    "base", "base", "base", "#008080", "base", "#008080", "base", "base", "base",
                ],
                false,
                None,
            ),
        ),
        (
            "builtin:clock-ringing",
            90,
            mk("Clock: time is up", ["accent"; 9], false, None),
        ),
    ]
}

pub fn lookup_builtin(id: &str) -> Option<LogoPattern> {
    builtin_patterns()
        .into_iter()
        .find(|(bid, _, _)| *bid == id)
        .map(|(_, _, p)| p)
}

fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn check_pattern(val: &Value, where_ctx: &str) -> Result<LogoPattern, Vec<String>> {
    let Some(obj) = val.as_object() else {
        return Err(vec![format!("{where_ctx}: an object")]);
    };
    let mut bad = Vec::new();

    let name = match obj.get("name") {
        None => String::new(),
        Some(Value::String(s)) if s.len() <= 60 => s.clone(),
        _ => {
            bad.push(format!("{where_ctx}: name: text up to 60 characters"));
            String::new()
        }
    };

    let mut squares = [
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
        SquareSpec::Base,
    ];
    match obj.get("squares").and_then(Value::as_array) {
        Some(arr) if arr.len() == 9 => {
            for (k, item) in arr.iter().enumerate() {
                match item.as_str().map(SquareSpec::parse) {
                    Some(Ok(spec)) => squares[k] = spec,
                    Some(Err(e)) => bad.push(format!("{where_ctx}: squares[{k}]: {e}")),
                    None => bad.push(format!(
                        "{where_ctx}: squares[{k}]: must be #rrggbb / ink / accent / off / base"
                    )),
                }
            }
        }
        _ => bad.push(format!("{where_ctx}: squares: 9 entries")),
    }

    let off_dark = match obj.get("off") {
        None => false,
        Some(Value::String(s)) if s == "hidden" => false,
        Some(Value::String(s)) if s == "dark" => true,
        _ => {
            bad.push(format!("{where_ctx}: off: hidden or dark"));
            false
        }
    };

    let glow = match obj.get("glow") {
        None | Some(Value::Null) => None,
        Some(Value::Object(gobj)) => {
            let colour = match gobj.get("colour").and_then(Value::as_str) {
                Some("accent") => Some(GlowColor::Accent),
                Some(s) => parse_hex_color(s).map(GlowColor::Fixed),
                None => None,
            };
            if colour.is_none() {
                bad.push(format!("{where_ctx}: glow.colour: #rrggbb or accent"));
            }
            let strength = match gobj.get("strength") {
                None => 60u8,
                Some(v) => match v.as_f64() {
                    Some(n) if (0.0..=100.0).contains(&n) => n.round() as u8,
                    _ => {
                        bad.push(format!("{where_ctx}: glow.strength: 0 to 100"));
                        60
                    }
                },
            };
            let size = match gobj.get("size") {
                None => 100u8,
                Some(v) => match v.as_f64() {
                    Some(n) if (40.0..=100.0).contains(&n) => n.round() as u8,
                    _ => {
                        bad.push(format!("{where_ctx}: glow.size: 40 to 100"));
                        100
                    }
                },
            };
            colour.map(|c| LogoGlow {
                colour: c,
                strength,
                size,
            })
        }
        _ => {
            bad.push(format!("{where_ctx}: glow: null or an object"));
            None
        }
    };

    let anim = match obj.get("anim") {
        None => LogoAnim::None,
        Some(Value::String(s)) if s == "none" => LogoAnim::None,
        Some(Value::String(s)) if s == "pulse" => LogoAnim::Pulse,
        Some(Value::String(s)) if s == "breathe" => LogoAnim::Breathe,
        _ => {
            bad.push(format!("{where_ctx}: anim: none, pulse or breathe"));
            LogoAnim::None
        }
    };

    let period_ms = match obj.get("period_ms") {
        None => 2400u32,
        Some(v) => match v.as_i64() {
            Some(n) if (600..=10000).contains(&n) => n as u32,
            _ => {
                bad.push(format!("{where_ctx}: period_ms: 600 to 10000"));
                2400
            }
        },
    };

    if !bad.is_empty() {
        return Err(bad);
    }
    Ok(LogoPattern {
        name,
        squares,
        off_dark,
        glow,
        anim,
        period_ms,
    })
}

pub fn check_patterns_json(val: &Value) -> Result<LogoPatternsFile, Vec<String>> {
    let Some(obj) = val.as_object() else {
        return Err(vec!["the file holds one object".into()]);
    };
    let mut bad = Vec::new();
    match obj.get("version").and_then(Value::as_i64) {
        Some(v) if v == CONTRACT_VERSION => {}
        Some(v) => bad.push(format!(
            "version {v}: this taskbar reads version {CONTRACT_VERSION}"
        )),
        None => bad.push(format!(
            "version: {CONTRACT_VERSION} (this taskbar reads version {CONTRACT_VERSION})"
        )),
    }

    let mut out_patterns = BTreeMap::new();
    match obj.get("patterns") {
        None => {}
        Some(Value::Object(pmap)) => {
            for (pid, pval) in pmap {
                if !id_ok(pid) || pid.starts_with("builtin:") {
                    bad.push(format!(
                        "pattern id {pid:?}: 1-40 letters, digits, - _ . (builtin: is reserved)"
                    ));
                    continue;
                }
                match check_pattern(pval, &format!("pattern {pid}")) {
                    Ok(p) => {
                        out_patterns.insert(pid.clone(), p);
                    }
                    Err(mut errs) => bad.append(&mut errs),
                }
            }
        }
        _ => bad.push("patterns: an object {id: pattern}".into()),
    }

    let mut out_rules = Vec::new();
    match obj.get("rules") {
        None => {}
        Some(Value::Array(rarr)) => {
            for (idx, rval) in rarr.iter().enumerate() {
                let where_r = format!("rule {}", idx + 1);
                let Some(robj) = rval.as_object() else {
                    bad.push(format!("{where_r}: an object"));
                    continue;
                };
                let prog_ok = robj.get("program").and_then(Value::as_object).and_then(|po| {
                    let by = match po.get("by").and_then(Value::as_str) {
                        Some("process") => MatchBy::Process,
                        Some("exe") => MatchBy::Exe,
                        Some("wm_class") => MatchBy::WmClass,
                        _ => return None,
                    };
                    let val_str = po.get("value").and_then(Value::as_str)?.trim();
                    if val_str.is_empty() || val_str.len() > 260 {
                        return None;
                    }
                    Some((by, val_str.to_lowercase()))
                });
                let Some((by, value)) = prog_ok else {
                    bad.push(format!(
                        "{where_r}: program: {{by: process / exe / wm_class, value: text}}"
                    ));
                    continue;
                };

                let when = match robj.get("when") {
                    None => MatchWhen::Running,
                    Some(Value::String(s)) if s == "running" => MatchWhen::Running,
                    Some(Value::String(s)) if s == "front" => MatchWhen::Front,
                    _ => {
                        bad.push(format!("{where_r}: when: running or front"));
                        MatchWhen::Running
                    }
                };

                let pat_id = robj
                    .get("pattern")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !out_patterns.contains_key(&pat_id) && lookup_builtin(&pat_id).is_none() {
                    bad.push(format!("{where_r}: pattern {pat_id:?}: none of that id"));
                }

                let enabled = match robj.get("enabled") {
                    None => true,
                    Some(Value::Bool(b)) => *b,
                    _ => {
                        bad.push(format!("{where_r}: enabled: true or false"));
                        true
                    }
                };

                out_rules.push(LogoRule {
                    by,
                    value,
                    when,
                    pattern: pat_id,
                    enabled,
                });
            }
        }
        _ => bad.push("rules: a list".into()),
    }

    if !bad.is_empty() {
        return Err(bad);
    }
    Ok(LogoPatternsFile {
        patterns: out_patterns,
        rules: out_rules,
    })
}

pub fn read_patterns_file(path: &Path) -> Result<LogoPatternsFile, String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let val: Value = serde_json::from_str(&text)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            check_patterns_json(&val).map_err(|errs| errs.join("\n"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LogoPatternsFile::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn listing_json(data: &LogoPatternsFile) -> Vec<Value> {
    let mut out = Vec::new();
    for (id, prio, pat) in builtin_patterns() {
        let mut v = pat.to_json();
        if let Some(m) = v.as_object_mut() {
            m.insert("id".into(), json!(id));
            m.insert("priority".into(), json!(prio));
            m.insert("builtin".into(), json!(true));
        }
        out.push(v);
    }
    for (id, pat) in &data.patterns {
        let mut v = pat.to_json();
        if let Some(m) = v.as_object_mut() {
            m.insert("id".into(), json!(id));
            m.insert("priority".into(), json!(RULE_PRIORITY));
            m.insert("builtin".into(), json!(false));
        }
        out.push(v);
    }
    out
}

pub fn resolve_pattern(data: &LogoPatternsFile, pid: &str) -> Option<LogoPattern> {
    if let Some(b) = lookup_builtin(pid) {
        return Some(b);
    }
    data.patterns.get(pid).cloned()
}

pub fn program_of(
    pid: u32,
    wm_class: &str,
    instance: &str,
    title: &str,
    front: bool,
) -> WindowProgram {
    let mut out = WindowProgram {
        pid,
        process: String::new(),
        exe: String::new(),
        cmdline: Vec::new(),
        wm_class: wm_class.to_string(),
        instance: instance.to_string(),
        title: title.to_string(),
        front,
    };
    if pid > 0 {
        if let Ok(c) = fs::read_to_string(format!("/proc/{pid}/comm")) {
            out.process = c.trim().to_string();
        }
        if let Ok(e) = fs::read_link(format!("/proc/{pid}/exe")) {
            out.exe = e.to_string_lossy().into_owned();
        }
        if let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) {
            out.cmdline = bytes
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .take(64)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
        }
    }
    out
}

pub fn matches_rule(rule: &LogoRule, prog: &WindowProgram) -> bool {
    let v = &rule.value;
    let hit = match rule.by {
        MatchBy::Process => {
            let v15: String = v.chars().take(15).collect();
            prog.process.to_lowercase() == v15
        }
        MatchBy::Exe => {
            let exe_low = prog.exe.to_lowercase();
            let base = Path::new(&exe_low)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            exe_low == *v
                || base == v.as_str()
                || (!v.contains('/')
                    && prog.cmdline.iter().any(|a| {
                        let norm = a.replace('\\', "/");
                        Path::new(&norm)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .map(|s| s.to_lowercase() == *v)
                            .unwrap_or(false)
                    }))
        }
        MatchBy::WmClass => {
            prog.wm_class.to_lowercase() == *v || prog.instance.to_lowercase() == *v
        }
    };
    hit && (rule.when == MatchWhen::Running || prog.front)
}

pub fn winning_rule(data: &LogoPatternsFile, programs: &[WindowProgram]) -> Option<(usize, String)> {
    for (idx, rule) in data.rules.iter().enumerate() {
        if rule.enabled && programs.iter().any(|p| matches_rule(rule, p)) {
            return Some((idx, rule.pattern.clone()));
        }
    }
    None
}

/// Render a strict 90°-sharp-corner 3×3 NFUA Start logo pattern directly to an RGBA buffer
/// (width = `px`, height = `px`). NEVER rounds corners (`rx = 0` guaranteed)!
pub fn render_logo_rgba(
    pat: &LogoPattern,
    px: u32,
    light: bool,
    accent: Rgb,
    base_pattern: &str,
    base_colours: &str,
) -> Vec<u8> {
    let n = px.max(8) as i32;
    let mut buf = vec![0u8; (n as usize) * (n as usize) * 4];
    let (m, sq, gap) = logo_grid_geometry(n);
    let ink: Rgb = if light { (0x18, 0x18, 0x18) } else { (0xff, 0xff, 0xff) };
    let off_col: Rgb = if light { (0x90, 0x90, 0x90) } else { (0x44, 0x44, 0x44) };

    let base_mask = match base_pattern {
        "plus" => "010111010",
        "crosshair" => "010101010",
        "x" => "101010101",
        "corners" => "101000101",
        "ring" => "111101111",
        "centre" => "000010000",
        _ => "111111111",
    };

    for i in 0..9 {
        let base_on = base_mask.as_bytes().get(i).copied() == Some(b'1');
        let base_rgb: Option<Rgb> = if !base_on {
            None
        } else {
            Some(match base_colours {
                "nfua" => {
                    if i == 4 {
                        dialogs::NFUA_LOGO_YELLOW
                    } else {
                        dialogs::NFUA_LOGO_BLUE
                    }
                }
                "esports" => {
                    if i == 4 {
                        (0x38, 0xbd, 0xf8)
                    } else {
                        (0x00, 0x78, 0xd7)
                    }
                }
                "ua-dual" => {
                    if i < 6 {
                        (0x00, 0x78, 0xff)
                    } else {
                        (0xff, 0xd5, 0x00)
                    }
                }
                "ua-left-flag" => match i {
                    3 => (0x00, 0x78, 0xff),
                    6 => (0xff, 0xd5, 0x00),
                    _ => ink,
                },
                _ => ink,
            })
        };

        let col: Option<Rgb> = match pat.squares[i] {
            SquareSpec::Base => base_rgb,
            SquareSpec::Ink => Some(ink),
            SquareSpec::Accent => Some(accent),
            SquareSpec::Off => {
                if pat.off_dark {
                    Some(off_col)
                } else {
                    None
                }
            }
            SquareSpec::Color(c) => Some(c),
        };

        let Some((r, g, b)) = col else { continue };
        let row = (i / 3) as i32;
        let col_i = (i % 3) as i32;
        let sx = m + col_i * (sq + gap);
        let sy = m + row * (sq + gap);
        // STRICT 90° SHARP CORNERS — solid axis-aligned integer square!
        for dy in 0..sq {
            let py = sy + dy;
            if py < 0 || py >= n {
                continue;
            }
            for dx in 0..sq {
                let px_i = sx + dx;
                if px_i < 0 || px_i >= n {
                    continue;
                }
                let o = ((py * n + px_i) as usize) * 4;
                buf[o] = r;
                buf[o + 1] = g;
                buf[o + 2] = b;
                buf[o + 3] = 255;
            }
        }
    }
    buf
}

fn save_rgba_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let file = File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| format!("png write: {e}"))
}

/// CLI implementation for `--logo-render PATTERN.json --size N --scale S --look dark|light --out FILE.png ...`.
pub fn cli_logo_render(
    argv: &[String],
    base_pattern: &str,
    base_colours: &str,
    accent: Rgb,
) -> (i32, String) {
    let usage = "usage: nfua-taskbar --logo-render PATTERN.json --size N --scale S --look dark|light --out FILE.png [--button --style classic|modern --bar-size small|normal|large] [--phase 0..1]";
    if argv.is_empty() || argv[0].starts_with("--") {
        return (2, usage.into());
    }
    let pat_file = &argv[0];
    let opt = |flag: &str| -> Option<&str> {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .map(String::as_str)
    };
    let button = argv.iter().any(|a| a == "--button");
    let size: i32 = match opt("--size") {
        Some(s) => match s.parse::<i32>() {
            Ok(v) => v,
            Err(_) => return (2, "--size: whole number".into()),
        },
        None => 0,
    };
    let scale: f32 = match opt("--scale") {
        Some(s) => match s.parse::<f32>() {
            Ok(v) => v,
            Err(_) => return (2, "--scale: 1 to 4".into()),
        },
        None => 1.0,
    };
    let phase: f32 = match opt("--phase") {
        Some(s) => match s.parse::<f32>() {
            Ok(v) => v,
            Err(_) => return (2, "--phase: 0 to 1".into()),
        },
        None => 0.0,
    };
    let look = opt("--look").unwrap_or("dark");
    let style = opt("--style").unwrap_or("classic");
    let bar_size = opt("--bar-size").unwrap_or("normal");
    let Some(out_path) = opt("--out") else {
        return (2, usage.into());
    };
    if !matches!(look, "dark" | "light")
        || !(1.0..=4.0).contains(&scale)
        || !(0.0..=1.0).contains(&phase)
        || !matches!(style, "classic" | "modern")
        || !matches!(bar_size, "small" | "normal" | "large")
        || (size != 0 && !(8..=64).contains(&size))
        || (size == 0 && !button)
    {
        return (2, usage.into());
    }

    let raw_txt = match fs::read_to_string(pat_file) {
        Ok(t) => t,
        Err(e) => return (1, format!("{pat_file}: {e}")),
    };
    let raw_val: Value = match serde_json::from_str(&raw_txt) {
        Ok(v) => v,
        Err(e) => return (1, format!("{pat_file}: {e}")),
    };
    let pat = if let Some(bname) = raw_val
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("builtin"))
        .and_then(Value::as_str)
    {
        let bid = if bname.starts_with("builtin:") {
            bname.to_string()
        } else {
            format!("builtin:{bname}")
        };
        match lookup_builtin(&bid) {
            Some(p) => p,
            None => return (1, format!("no built-in pattern {bname:?}")),
        }
    } else {
        match check_pattern(&raw_val, "pattern") {
            Ok(p) => p,
            Err(errs) => return (1, errs.join("; ")),
        }
    };

    let light = look == "light";
    if !button {
        let px = (size as f32 * scale).round().max(8.0) as u32;
        let rgba = render_logo_rgba(&pat, px, light, accent, base_pattern, base_colours);
        return match save_rgba_png(Path::new(out_path), px, px, &rgba) {
            Ok(()) => (0, format!("{px}x{px}")),
            Err(e) => (1, e),
        };
    }

    let (bh_l, bw_l, auto_logo) = match (style, bar_size) {
        ("classic", "small") => (30, 38, 12),
        ("classic", "large") => (48, 60, 20),
        ("modern", "small") => (30, 28, 12),
        ("modern", "large") => (60, 54, 24),
        ("modern", _) => (48, 44, 20),
        (_, _) => (40, 50, 16),
    };
    let logo_l = if size > 0 { size } else { auto_logo };
    let w = (bw_l as f32 * scale).round().max(8.0) as u32;
    let h = (bh_l as f32 * scale).round().max(8.0) as u32;
    let logo_px = (logo_l as f32 * scale).round().max(8.0) as u32;
    let bg: Rgb = if light { (0xee, 0xee, 0xee) } else { (0x10, 0x10, 0x10) };

    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for p in rgba.as_chunks_mut::<4>().0 {
        p[0] = bg.0;
        p[1] = bg.1;
        p[2] = bg.2;
        p[3] = 255;
    }

    if let Some(ref g) = pat.glow {
        let gcol = match g.colour {
            GlowColor::Accent => accent,
            GlowColor::Fixed(c) => c,
        };
        let peak = (g.strength as f32 / 100.0).clamp(0.0, 1.0);
        let cx = w as f32 * 0.5;
        let cy = h as f32 * 0.5;
        let rx = (w as f32 * 0.5 * (g.size as f32 / 100.0)).max(1.0);
        let ry = (h as f32 * 0.5 * (g.size as f32 / 100.0)).max(1.0);
        for py in 0..h {
            let dy = (py as f32 + 0.5 - cy) / ry;
            for px_i in 0..w {
                let dx = (px_i as f32 + 0.5 - cx) / rx;
                let r2 = dx * dx + dy * dy;
                if r2 < 1.0 {
                    let f = (-2.6 * r2).exp() * (1.0 - r2).powf(1.5);
                    let a = (peak * f).clamp(0.0, 1.0);
                    let o = ((py * w + px_i) as usize) * 4;
                    rgba[o] = (gcol.0 as f32 * a + rgba[o] as f32 * (1.0 - a)).round() as u8;
                    rgba[o + 1] =
                        (gcol.1 as f32 * a + rgba[o + 1] as f32 * (1.0 - a)).round() as u8;
                    rgba[o + 2] =
                        (gcol.2 as f32 * a + rgba[o + 2] as f32 * (1.0 - a)).round() as u8;
                }
            }
        }
    }

    let logo = render_logo_rgba(&pat, logo_px, light, accent, base_pattern, base_colours);
    let ox = (w.saturating_sub(logo_px)) / 2;
    let oy = (h.saturating_sub(logo_px)) / 2;
    for ly in 0..logo_px {
        for lx in 0..logo_px {
            let lo = ((ly * logo_px + lx) as usize) * 4;
            if logo[lo + 3] > 0 && ox + lx < w && oy + ly < h {
                let doff = (((oy + ly) * w + (ox + lx)) as usize) * 4;
                rgba[doff] = logo[lo];
                rgba[doff + 1] = logo[lo + 1];
                rgba[doff + 2] = logo[lo + 2];
                rgba[doff + 3] = 255;
            }
        }
    }

    match save_rgba_png(Path::new(out_path), w, h, &rgba) {
        Ok(()) => (0, format!("{w}x{h}")),
        Err(e) => (1, e),
    }
}
