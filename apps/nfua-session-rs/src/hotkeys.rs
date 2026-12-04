//! Global hotkeys: accelerator parser, `hotkeys.json`, the importer for old shortcut files and
//! the passive `XGrabKey` engine.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use nfua_common_rs::{config as store, paths, session};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, KeyPressEvent, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use crate::keysyms::keysym_from_name;
use crate::rawkeys::RawKeys;

pub const MOD_SHIFT: u8 = 1;
pub const MOD_CTRL: u8 = 1 << 1;
pub const MOD_ALT: u8 = 1 << 2;
pub const MOD_SUPER: u8 = 1 << 3;
pub const MOD_META: u8 = 1 << 4;
pub const MOD_HYPER: u8 = 1 << 5;

const XK_NUM_LOCK: u32 = 0xff7f;
const XK_SCROLL_LOCK: u32 = 0xff14;
const XK_DELETE: u32 = 0xffff;
const XK_KP_DELETE: u32 = 0xff9f;
/// What Ctrl+Alt+Del runs, whatever `hotkeys.json` says.
const SECURITY_COMMAND: [&str; 2] = ["nfua-cad", "--show"];
/// Hotkeys that work over fullscreen programs without `"raw": true`.
const DEFAULT_RAW: &[&str] = &[
    "<Primary><Shift>Escape",
    "<Super>l",
    "<Alt>z",
    "XF86AudioRaiseVolume",
    "XF86AudioLowerVolume",
    "XF86AudioMute",
    "Menu",
    "<Alt>grave",
    "<Alt>comma",
    "<Alt>q",
    "<Alt>Pause",
];
const MODIFIER_NAMES: &[(u8, &str)] = &[
    (MOD_CTRL, "<Primary>"),
    (MOD_SHIFT, "<Shift>"),
    (MOD_ALT, "<Alt>"),
    (MOD_SUPER, "<Super>"),
    (MOD_META, "<Meta>"),
    (MOD_HYPER, "<Hyper>"),
];

/// A parsed accelerator such as `<Primary><Alt>Delete`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Accel {
    /// `MOD_*` bits.
    pub mods: u8,
    /// Fixed `Mod1..Mod5` bits written literally in the accelerator.
    pub raw_mods: u16,
    pub keysym: u32,
    pub key: String,
}

impl Accel {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut rest = text.trim();
        let (mut mods, mut raw_mods) = (0u8, 0u16);
        while let Some(open) = rest.strip_prefix('<') {
            // A bare "<" is the key itself.
            let Some((name, tail)) = open.split_once('>') else { break };
            match name.to_ascii_lowercase().as_str() {
                "primary" | "control" | "ctrl" | "ctl" => mods |= MOD_CTRL,
                "shift" | "shft" => mods |= MOD_SHIFT,
                "alt" => mods |= MOD_ALT,
                "super" => mods |= MOD_SUPER,
                "meta" => mods |= MOD_META,
                "hyper" => mods |= MOD_HYPER,
                "mod1" => raw_mods |= 1 << 3,
                "mod2" => raw_mods |= 1 << 4,
                "mod3" => raw_mods |= 1 << 5,
                "mod4" => raw_mods |= 1 << 6,
                "mod5" => raw_mods |= 1 << 7,
                _ => return Err(format!("unknown modifier <{name}> in {text:?}")),
            }
            rest = tail;
        }
        if rest.is_empty() {
            return Err(format!("no key in {text:?}"));
        }
        let mut keysym = keysym_from_name(rest).ok_or_else(|| format!("unknown key {rest:?}"))?;
        // Letters are grabbed by their unshifted keysym: <Super>S and <Super>s are the same key.
        if (0x41..=0x5a).contains(&keysym) {
            keysym += 0x20;
        }
        let key = if (0x61..=0x7a).contains(&keysym) {
            char::from(keysym as u8).to_string()
        } else {
            rest.to_string()
        };
        Ok(Self { mods, raw_mods, keysym, key })
    }

    /// Text form with the modifiers in a fixed order.
    pub fn canonical(&self) -> String {
        let mut out = String::new();
        for (bit, name) in MODIFIER_NAMES {
            if self.mods & bit != 0 {
                out.push_str(name);
            }
        }
        for n in 1..=5 {
            if self.raw_mods & (1 << (n + 2)) != 0 {
                out.push_str(&format!("<Mod{n}>"));
            }
        }
        out.push_str(&self.key);
        out
    }

    pub fn same_combo(&self, other: &Self) -> bool {
        (self.mods, self.raw_mods, self.keysym) == (other.mods, other.raw_mods, other.keysym)
    }

    /// Ctrl+Alt+Del in any spelling: the keypad's Delete, Alt as Meta or Mod1, lock keys on top.
    pub fn is_security_chord(&self) -> bool {
        let alt = u16::from(ModMask::M1);
        let real = self.raw_mods & !u16::from(ModMask::M2 | ModMask::M3);
        matches!(self.keysym, XK_DELETE | XK_KP_DELETE)
            && self.mods & MOD_CTRL != 0
            && self.mods & !(MOD_CTRL | MOD_ALT | MOD_META) == 0
            && real & !alt == 0
            && (self.mods & (MOD_ALT | MOD_META) != 0 || real == alt)
    }

    /// A modifier on its own would swallow every combination that starts with it.
    fn is_lone_modifier(&self) -> bool {
        (0xffe1..=0xffee).contains(&self.keysym) && !(0xffe5..=0xffe6).contains(&self.keysym)
    }

    /// Keys where holding the key down should repeat the command.
    fn repeats(&self) -> bool {
        matches!(
            self.key.as_str(),
            "XF86AudioRaiseVolume" | "XF86AudioLowerVolume" | "XF86MonBrightnessUp"
                | "XF86MonBrightnessDown" | "XF86KbdBrightnessUp" | "XF86KbdBrightnessDown"
        )
    }
}

fn yes() -> bool {
    true
}

/// One entry of `hotkeys.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub accel: String,
    pub command: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub comment: String,
    /// Also works while a fullscreen program holds the keyboard. [`is_default_raw`] ones always do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
}

impl Hotkey {
    pub fn new(accel: &str, command: &str, comment: &str) -> Self {
        Self {
            accel: accel.into(),
            command: command.into(),
            enabled: true,
            comment: comment.into(),
            raw: false,
        }
    }
}

/// Keys of the system that have to work over every game.
pub fn is_default_raw(accel: &Accel) -> bool {
    DEFAULT_RAW.iter().any(|a| Accel::parse(a).is_ok_and(|a| a.same_combo(accel)))
}

/// Used in memory while there is no `hotkeys.json`.
pub fn default_hotkeys() -> Vec<Hotkey> {
    [
        ("<Primary><Alt>Delete", "nfua-cad --show", "Security page"),
        ("<Super>l", "loginctl lock-session", "Lock"),
        ("<Primary>Escape", "nfua-startmenu", "Start menu"),
        ("<Primary><Shift>Escape", "nfua-taskmgr", "Task manager"),
        ("<Super>e", "nfua-explorer", "Files"),
        ("<Super>r", "nfua-run", "Run"),
        ("<Super>s", "nfua-search", "Search"),
        ("<Super>v", "nfua-clipboard", "Clipboard history"),
        ("<Super>a", "nfua-actioncenter", "Action center"),
        ("<Super>x", "nfua-taskbar --winx", "Power menu"),
        ("<Super>p", "nfua-settings --project", "Display switcher"),
        ("XF86AudioRaiseVolume", "nfua-osd volume up", "Volume up"),
        ("XF86AudioLowerVolume", "nfua-osd volume down", "Volume down"),
        ("XF86AudioMute", "nfua-osd volume mute", "Mute"),
    ]
    .iter()
    .map(|(a, c, n)| Hotkey::new(a, c, n))
    .collect()
}

/// Read `hotkeys.json`. `Ok(None)` when the file does not exist.
pub fn load_hotkeys(path: &Path) -> Result<Option<Vec<Hotkey>>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn save_hotkeys(path: &Path, list: &[Hotkey]) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    text.push('\n');
    store::atomic_write_text(path, &text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Split a command line into arguments (quotes and backslashes as in a shell, nothing is ever
/// evaluated). A leading `~/` becomes the home folder.
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Option<String> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => out.extend(cur.take()),
            '\'' => {
                let word = cur.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("unclosed ' in the command".into()),
                    }
                }
            }
            '"' => {
                let word = cur.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => word.extend(['\\', c]),
                            None => return Err("unclosed \" in the command".into()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("unclosed \" in the command".into()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => cur.get_or_insert_with(String::new).push(c),
                None => return Err("the command ends with a backslash".into()),
            },
            '~' if cur.is_none() && matches!(chars.peek(), Some('/')) => {
                cur = Some(paths::home_dir().to_string_lossy().into_owned());
            }
            c => cur.get_or_insert_with(String::new).push(c),
        }
    }
    out.extend(cur);
    match out.first() {
        Some(p) if !p.is_empty() => Ok(out),
        _ => Err("empty command".into()),
    }
}

/// Whether `command` opens the security screen.
pub fn is_security_command(command: &str) -> bool {
    split_command(command).is_ok_and(|argv| {
        argv[0].rsplit('/').next() == Some(SECURITY_COMMAND[0]) && argv[1..] == SECURITY_COMMAND[1..]
    })
}

/// Commands that may run while the session is locked: they only lock it or show the security
/// page, which enforces the lock itself.
pub fn allowed_while_locked(argv: &[String]) -> bool {
    let Some(program) = argv.first() else { return false };
    let base = program.rsplit('/').next().unwrap_or(program);
    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    matches!(
        (base, args.as_slice()),
        ("nfua-cad", ["--show"]) | ("nfua-lockscreen", ["--lock"]) | ("loginctl", ["lock-session"])
    )
}

// ------------------------------------------------------------------ import of old shortcuts

/// What [`import_legacy_xfce_shortcuts`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub hotkeys: Vec<Hotkey>,
    /// Window manager actions (`accel`, `action`): they belong to the window manager.
    pub window_manager: Vec<(String, String)>,
    /// Entries that could not be used, with the reason.
    pub skipped: Vec<(String, String)>,
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(end) = rest.find(';') else { break };
        let name = &rest[1..end];
        let ch = match name {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name.strip_prefix('#').and_then(|n| {
                n.strip_prefix(['x', 'X'])
                    .map_or_else(|| n.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
                    .and_then(char::from_u32)
            }),
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Attributes of a start tag body (`property name="x" type='y'`).
fn xml_attr(tag: &str, wanted: &str) -> Option<String> {
    let mut rest = tag.split_once(char::is_whitespace)?.1;
    while let Some((name, after)) = rest.split_once('=') {
        let after = after.trim_start();
        let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (value, tail) = after[1..].split_once(quote)?;
        if name.trim() == wanted {
            return Some(xml_unescape(value));
        }
        rest = tail;
    }
    None
}

struct XmlProp {
    path: Vec<String>,
    kind: String,
    value: String,
}

/// Flatten the nested `<property>` elements of a settings channel file.
fn xml_properties(text: &str) -> Result<Vec<XmlProp>, String> {
    let mut out = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut rest = text;
    let mut seen_channel = false;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            let end = comment.find("-->").ok_or("unclosed comment")?;
            rest = &comment[end + 3..];
            continue;
        }
        // A ">" inside a quoted attribute does not end the tag.
        let mut quote = None;
        let end = rest
            .char_indices()
            .find(|(_, c)| match quote {
                Some(q) => {
                    if *c == q {
                        quote = None;
                    }
                    false
                }
                None if matches!(c, '"' | '\'') => {
                    quote = Some(*c);
                    false
                }
                None => *c == '>',
            })
            .map(|(i, _)| i)
            .ok_or("unclosed tag")?;
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        let name = tag
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");
        match name {
            "channel" => seen_channel = true,
            "/property" => {
                stack.pop().ok_or("unbalanced </property>")?;
            }
            "property" => {
                let mut path = stack.clone();
                path.push(xml_attr(tag, "name").ok_or("a property without a name")?);
                if !tag.ends_with('/') {
                    stack = path.clone();
                }
                out.push(XmlProp {
                    path,
                    kind: xml_attr(tag, "type").unwrap_or_default(),
                    value: xml_attr(tag, "value").unwrap_or_default(),
                });
            }
            _ => {}
        }
    }
    if !seen_channel {
        return Err("not a settings channel file".into());
    }
    if !stack.is_empty() {
        return Err("the file ends inside a property".into());
    }
    Ok(out)
}

/// Read the keyboard shortcut file of the previous desktop (`xfce4-keyboard-shortcuts.xml`).
/// The `custom` commands count; the `default` ones only when `custom` does not override them.
pub fn import_legacy_xfce_shortcuts(xml_path: &Path) -> Result<ImportReport, String> {
    let text = fs::read_to_string(xml_path).map_err(|e| format!("{}: {e}", xml_path.display()))?;
    parse_legacy_shortcuts(&text).map_err(|e| format!("{}: {e}", xml_path.display()))
}

/// The parser behind [`import_legacy_xfce_shortcuts`].
pub fn parse_legacy_shortcuts(text: &str) -> Result<ImportReport, String> {
    let props = xml_properties(text)?;
    let overrides = |area: &str| {
        props
            .iter()
            .any(|p| p.path == [area, "custom", "override"] && p.value == "true")
    };
    let mut report = ImportReport::default();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for section in ["custom", "default"] {
        for p in &props {
            let [area, sec, accel] = p.path.as_slice() else { continue };
            let commands = area == "commands";
            if sec != section
                || accel == "override"
                || !(commands || area == "xfwm4")
                || (section == "default" && overrides(area))
            {
                continue;
            }
            // An empty custom entry switches the default one off, so it counts as seen too.
            if !seen.insert((area.clone(), accel.clone())) || p.kind != "string" {
                continue;
            }
            if p.value.trim().is_empty() {
                report.skipped.push((accel.clone(), "no command".into()));
            } else if !commands {
                report.window_manager.push((accel.clone(), p.value.clone()));
            } else if let Err(why) = Accel::parse(accel).and_then(|_| split_command(&p.value)) {
                report.skipped.push((accel.clone(), why));
            } else {
                report.hotkeys.push(Hotkey::new(accel, &p.value, "imported"));
            }
        }
    }
    Ok(report)
}

/// Import `xml` into `target`. Combinations already in `target` keep their own command.
pub fn import_into(xml: &Path, target: &Path) -> Result<Value, String> {
    let report = import_legacy_xfce_shortcuts(xml)?;
    let mut list = load_hotkeys(target)?.unwrap_or_default();
    let mut combos: Vec<Accel> = list.iter().filter_map(|h| Accel::parse(&h.accel).ok()).collect();
    let mut added = 0;
    for h in &report.hotkeys {
        let Ok(accel) = Accel::parse(&h.accel) else { continue };
        if !combos.iter().any(|c| c.same_combo(&accel)) {
            combos.push(accel);
            list.push(h.clone());
            added += 1;
        }
    }
    save_hotkeys(target, &list)?;
    Ok(json!({
        "imported": added,
        "already_present": report.hotkeys.len() - added,
        "window_manager": report.window_manager,
        "skipped": report.skipped,
        "file": target.to_string_lossy(),
    }))
}

// ---------------------------------------------------------------------------- grab engine

/// Every combination of the lock modifiers in `locks`, each once.
pub fn lock_permutations(locks: &[u16]) -> Vec<u16> {
    let mut out = vec![0u16];
    for &bit in locks {
        for i in 0..out.len() {
            if bit != 0 && !out.contains(&(out[i] | bit)) {
                out.push(out[i] | bit);
            }
        }
    }
    out
}

/// Snapshot of the server's keyboard and modifier mapping.
struct Keymap {
    min: u8,
    per: usize,
    syms: Vec<u32>,
    alt: u16,
    superr: u16,
    meta: u16,
    hyper: u16,
    locks: Vec<u16>,
}

impl Keymap {
    fn load(conn: &RustConnection) -> Result<Self, Box<dyn std::error::Error>> {
        let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
        // A server that sends min > max (or the full 0..=255 range) gets no wrap-around here.
        let count = max.checked_sub(min).and_then(|d| d.checked_add(1)).ok_or("bad keycode range")?;
        let kb = conn.get_keyboard_mapping(min, count)?.reply()?;
        let mm = conn.get_modifier_mapping()?.reply()?;
        let mut km = Self {
            min,
            per: usize::from(kb.keysyms_per_keycode).max(1),
            syms: kb.keysyms,
            alt: 0,
            superr: 0,
            meta: 0,
            hyper: 0,
            locks: Vec::new(),
        };
        let per_mod = usize::from(mm.keycodes_per_modifier()).max(1);
        let find = |wanted: &[u32]| -> u16 {
            mm.keycodes
                .chunks(per_mod)
                .enumerate()
                .skip(3)
                .find(|(_, codes)| {
                    codes
                        .iter()
                        .any(|&c| c != 0 && km.row(c).iter().any(|s| wanted.contains(s)))
                })
                .map_or(0, |(i, _)| 1 << i)
        };
        let or = |found: u16, usual: ModMask| if found == 0 { u16::from(usual) } else { found };
        let alt = or(find(&[0xffe9, 0xffea]), ModMask::M1);
        let superr = or(find(&[0xffeb, 0xffec]), ModMask::M4);
        let meta = or(find(&[0xffe7, 0xffe8]), ModMask::M1);
        let hyper = or(find(&[0xffed, 0xffee]), ModMask::M4);
        let locks = vec![
            u16::from(ModMask::LOCK),
            find(&[XK_NUM_LOCK]),
            find(&[XK_SCROLL_LOCK]),
        ];
        (km.alt, km.superr, km.meta, km.hyper, km.locks) = (alt, superr, meta, hyper, locks);
        Ok(km)
    }

    fn row(&self, code: u8) -> &[u32] {
        let start = usize::from(code.saturating_sub(self.min)) * self.per;
        self.syms.get(start..start + self.per).unwrap_or(&[])
    }

    fn lock_mask(&self) -> u16 {
        self.locks.iter().fold(0, |a, b| a | b)
    }

    /// Keycodes producing `keysym` and whether Shift is part of it. Unshifted keys of the first
    /// layout win, so hotkeys stay on the same physical key in every layout.
    fn codes(&self, keysym: u32) -> (Vec<u8>, bool) {
        let in_columns = |cols: std::ops::Range<usize>| -> Vec<u8> {
            (0..self.syms.len() / self.per)
                .map_while(|i| u8::try_from(usize::from(self.min) + i).ok())
                .filter(|&c| {
                    let row = self.row(c);
                    cols.clone().any(|n| row.get(n) == Some(&keysym))
                })
                .collect()
        };
        let plain = in_columns(0..1);
        if !plain.is_empty() {
            return (plain, false);
        }
        let shifted = in_columns(1..2);
        if !shifted.is_empty() {
            return (shifted, true);
        }
        (in_columns(2..self.per.max(2)), false)
    }

    fn mask(&self, accel: &Accel, shifted: bool) -> u16 {
        let mut m = accel.raw_mods;
        for (bit, mask) in [
            (MOD_SHIFT, u16::from(ModMask::SHIFT)),
            (MOD_CTRL, u16::from(ModMask::CONTROL)),
            (MOD_ALT, self.alt),
            (MOD_SUPER, self.superr),
            (MOD_META, self.meta),
            (MOD_HYPER, self.hyper),
        ] {
            if accel.mods & bit != 0 {
                m |= mask;
            }
        }
        if shifted {
            m |= u16::from(ModMask::SHIFT);
        }
        m
    }
}

/// One enabled hotkey and what became of it.
pub struct Binding {
    pub accel: String,
    pub argv: Vec<String>,
    pub error: Option<String>,
    /// Also taken from raw events.
    pub raw: bool,
    parsed: Option<Accel>,
    codes: Vec<u8>,
    mask: u16,
}

impl Binding {
    /// `cad_free` = root released Ctrl+Alt+Del. Otherwise it opens the security screen here too.
    fn new(h: &Hotkey, cad_free: bool) -> Self {
        let mut b = Self {
            accel: h.accel.clone(),
            argv: Vec::new(),
            error: None,
            raw: false,
            parsed: None,
            codes: Vec::new(),
            mask: 0,
        };
        let command = |a: &Accel| {
            if !cad_free && a.is_security_chord() {
                return Ok(SECURITY_COMMAND.map(String::from).to_vec());
            }
            split_command(&h.command)
        };
        match Accel::parse(&h.accel).and_then(|a| command(&a).map(|argv| (a, argv))) {
            Ok((a, _)) if a.is_lone_modifier() => {
                b.error = Some("a modifier key alone cannot be a hotkey".into());
            }
            Ok((a, argv)) => {
                b.accel = a.canonical();
                b.raw = h.raw || is_default_raw(&a);
                b.parsed = Some(a);
                b.argv = argv;
            }
            Err(why) => b.error = Some(why),
        }
        b
    }

    /// The accelerator and the command to run.
    pub fn job(&self) -> (String, Vec<String>) {
        (self.accel.clone(), self.argv.clone())
    }

    /// Keys another program has grabbed are its own, so a failed binding never acts on them.
    fn takes_raw(&self) -> bool {
        self.raw && self.parsed.is_some() && self.error.is_none()
    }
}

/// Passive key grabs on the root window.
pub struct HotkeyEngine {
    root: Window,
    bindings: Vec<Binding>,
    lock_mask: u16,
    /// Keycode and modifiers of every grab the server gave us.
    held: HashSet<(u8, u16)>,
    /// Keycode, modifiers and time of the last key release.
    last_release: Option<(u8, u16, u32)>,
    raw: RawKeys,
}

impl HotkeyEngine {
    pub fn new(root: Window) -> Self {
        Self {
            root,
            bindings: Vec::new(),
            lock_mask: 0,
            held: HashSet::new(),
            last_release: None,
            raw: RawKeys::default(),
        }
    }

    pub fn bindings(&self) -> &[Binding] {
        &self.bindings
    }

    /// Replace all hotkeys and grab them.
    pub fn set_hotkeys(&mut self, conn: &RustConnection, list: &[Hotkey]) -> Result<(), Box<dyn std::error::Error>> {
        self.bindings = Vec::new();
        let cad_free = session::cad_rebind_allowed();
        for h in list.iter().filter(|h| h.enabled) {
            let mut b = Binding::new(h, cad_free);
            if let Some(a) = &b.parsed {
                if self.bindings.iter().any(|o| o.parsed.as_ref().is_some_and(|p| p.same_combo(a))) {
                    b.error = Some("the same keys are already used above".into());
                    b.parsed = None;
                }
            }
            self.bindings.push(b);
        }
        self.regrab(conn)
    }

    /// Bring the grabs in line with the hotkeys and the keyboard mapping. Only differences are
    /// sent: the server reports a new mapping whenever another keyboard is used, and a grab
    /// that is let go for a moment would lose the key being pressed.
    pub fn regrab(&mut self, conn: &RustConnection) -> Result<(), Box<dyn std::error::Error>> {
        let km = Keymap::load(conn)?;
        self.lock_mask = km.lock_mask();
        let locks = lock_permutations(&km.locks);
        let mut wanted: Vec<(usize, (u8, u16))> = Vec::new();
        for (i, b) in self.bindings.iter_mut().enumerate() {
            let Some(accel) = &b.parsed else { continue };
            let (codes, shifted) = km.codes(accel.keysym);
            b.mask = km.mask(accel, shifted) & !self.lock_mask;
            b.error = codes
                .is_empty()
                .then(|| "this keyboard has no such key".to_string());
            for &code in &codes {
                wanted.extend(locks.iter().map(|extra| (i, (code, b.mask | extra))));
            }
            b.codes = codes;
        }
        let keep: HashSet<(u8, u16)> = wanted.iter().map(|(_, g)| *g).collect();
        for &(code, mask) in self.held.difference(&keep) {
            conn.ungrab_key(code, self.root, ModMask::from(mask))?;
        }
        self.held.retain(|g| keep.contains(g));
        // All requests go out first; checking the replies afterwards costs one round trip.
        let mut cookies = Vec::new();
        for (i, (code, mask)) in wanted {
            if !self.held.contains(&(code, mask)) {
                let cookie = conn.grab_key(
                    false,
                    self.root,
                    ModMask::from(mask),
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?;
                cookies.push((i, (code, mask), cookie));
            }
        }
        for (i, grab, cookie) in cookies {
            if cookie.check().is_ok() {
                self.held.insert(grab);
            } else {
                self.bindings[i].error = Some("another program has grabbed these keys".into());
            }
        }
        self.raw.watch(conn, self.root, self.bindings.iter().any(Binding::takes_raw));
        conn.flush()?;
        Ok(())
    }

    /// A raw key press. Nearly all of them are plain typing and cost no request.
    pub fn on_raw(&mut self, conn: &RustConnection, code: u32, time: u32) {
        let Ok(code) = u8::try_from(code) else { return };
        if self.bindings.iter().any(|b| b.takes_raw() && b.codes.contains(&code)) {
            self.raw.press(conn, self.root, code, time);
        }
    }

    /// The binding of the next press that only came as a raw event, once the event queue is empty.
    /// `None`: no such press is left. `Some(None)`: it belongs to no raw hotkey.
    pub fn next_raw(&mut self) -> Option<Option<&Binding>> {
        let ev = self.raw.take()?;
        let state = self.mods_of(&ev);
        Some(self.find(ev.detail, state).filter(|b| b.takes_raw()))
    }

    fn find(&self, code: u8, state: u16) -> Option<&Binding> {
        self.bindings.iter().find(|b| b.parsed.is_some() && b.mask == state && b.codes.contains(&code))
    }

    fn mods_of(&self, ev: &KeyPressEvent) -> u16 {
        u16::from(ev.state) & 0xff & !self.lock_mask
    }

    pub fn on_release(&mut self, ev: &KeyPressEvent) {
        self.last_release = Some((ev.detail, self.mods_of(ev), ev.time));
    }

    /// The binding a key press belongs to. Auto-repeat (a release and a press at the
    /// same time with the same modifiers) only counts for volume and brightness keys.
    pub fn on_press(&mut self, ev: &KeyPressEvent) -> Option<&Binding> {
        if !self.raw.ordinary(ev.detail, ev.time) {
            return None;
        }
        let state = self.mods_of(ev);
        let hit = self.find(ev.detail, state)?;
        let repeated = self.last_release == Some((ev.detail, state, ev.time));
        (!repeated || hit.parsed.as_ref().is_some_and(Accel::repeats)).then_some(hit)
    }

    /// `--status` section.
    pub fn status(&self) -> Value {
        let failed: Vec<Value> = self
            .bindings
            .iter()
            .filter_map(|b| Some(json!({"accel": b.accel, "error": b.error.as_ref()?})))
            .collect();
        json!({
            "total": self.bindings.len(),
            "grabbed": self.bindings.len() - failed.len(),
            "failed": failed,
            "raw": self.raw.watching(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accel(s: &str) -> Accel {
        Accel::parse(s).unwrap()
    }

    fn argv(s: &str) -> Vec<String> {
        split_command(s).unwrap()
    }

    #[test]
    fn parses_accelerators() {
        let a = accel("<Primary><Alt>Delete");
        assert_eq!((a.mods, a.keysym), (MOD_CTRL | MOD_ALT, 0xffff));
        assert_eq!(accel("<Super>s").mods, MOD_SUPER);
        assert_eq!(accel("<Alt>F4").keysym, 0xffc1);
        assert_eq!((accel("Print").mods, accel("F12").keysym), (0, 0xffc9));
        assert_eq!(accel("XF86AudioRaiseVolume").keysym, 0x1008_ff13);
        assert_eq!(accel("<Mod4>e").raw_mods, 1 << 6);
        assert_eq!(accel("<").keysym, 0x3c);
        assert!(accel("<Super>S").same_combo(&accel("<super>s")));
        assert_eq!(accel("<Super><Shift><Ctrl>S").canonical(), "<Primary><Shift><Super>s");
        assert_eq!(accel(&accel("<Mod5><Alt>comma").canonical()), accel("<Mod5><Alt>comma"));
        for bad in ["", "<Primary>", "<Nope>a", "<Alt>NoSuchKey"] {
            assert!(Accel::parse(bad).is_err(), "{bad}");
        }
        assert!(accel("Super_L").is_lone_modifier());
        assert!(!accel("Caps_Lock").is_lone_modifier());
        assert!(!accel("Scroll_Lock").is_lone_modifier());
    }

    #[test]
    fn splits_commands_without_a_shell() {
        assert_eq!(argv("a  b\tc"), ["a", "b", "c"]);
        assert_eq!(argv(r#"sh -c 'echo "$HOME"; x'"#), ["sh", "-c", r#"echo "$HOME"; x"#]);
        assert_eq!(argv(r#"a "b \"q\" \n" c\ d """#), ["a", r#"b "q" \n"#, "c d", ""]);
        assert_eq!(argv("a;b $(c) | d"), ["a;b", "$(c)", "|", "d"]);
        assert!(argv("~/bin/x a~/b")[0].ends_with("/bin/x"));
        assert_eq!(argv("x a~/b")[1], "a~/b");
        for bad in ["", "  ", "a 'b", "a \"b", "a\\", "'' x"] {
            assert!(split_command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn lock_rules() {
        for ok in ["/opt/bin/nfua-cad --show", "nfua-lockscreen --lock", "loginctl lock-session"] {
            assert!(allowed_while_locked(&argv(ok)), "{ok}");
        }
        for no in [
            "loginctl unlock-session",
            "nfua-lockscreen --quit",
            "nfua-cad --quit",
            "nfua-terminal",
            "sh -c nfua-cad",
            "env A=b nfua-cad --show",
        ] {
            assert!(!allowed_while_locked(&argv(no)), "{no}");
        }
    }

    const LEGACY: &str = r#"<?xml version="1.1" encoding="UTF-8"?>
<!-- <property name="commented" type="string" value="x"/> -->
<channel name="xfce4-keyboard-shortcuts" version="1.0">
  <property name="commands" type="empty">
    <property name="default" type="empty">
      <property name="&lt;Alt&gt;F2" type="string" value="old-run"/>
    </property>
    <property name="custom" type="empty">
      <property name="&lt;Alt&gt;F2" type="string" value="/opt/app/run --x &quot;a b&quot; &amp;&#38;">
        <property name="startup-notify" type="bool" value="false"/>
      </property>
      <property name="&lt;Super&gt;e" type="string" value="files"/>
      <property name="&lt;Alt&gt;F3" type="empty">
        <property name="startup-notify" type="bool" value="true"/>
      </property>
      <property name="XF86AudioMute" type="string" value="mixer a>b"/>
      <property name="&lt;Alt&gt;Bogus_Key" type="string" value="x"/>
      <property name="Print" type="string" value=""/>
      <property name="override" type="bool" value="true"/>
    </property>
  </property>
  <property name="xfwm4" type="empty">
    <property name="custom" type="empty">
      <property name="&lt;Alt&gt;F4" type="string" value="close_window_key"/>
      <property name="override" type="bool" value="true"/>
    </property>
  </property>
  <property name="providers" type="array">
    <value type="string" value="xfwm4"/>
  </property>
</channel>
"#;

    #[test]
    fn imports_legacy_shortcuts() {
        let r = parse_legacy_shortcuts(LEGACY).unwrap();
        let got: Vec<(&str, &str)> = r
            .hotkeys
            .iter()
            .map(|h| (h.accel.as_str(), h.command.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("<Alt>F2", r#"/opt/app/run --x "a b" &&"#),
                ("<Super>e", "files"),
                ("XF86AudioMute", "mixer a>b"),
            ]
        );
        assert_eq!(r.window_manager, [("<Alt>F4".to_string(), "close_window_key".to_string())]);
        assert_eq!(r.skipped.len(), 2);
        assert!(parse_legacy_shortcuts("<html></html>").is_err());
        assert!(parse_legacy_shortcuts("<channel><property name=\"a\">").is_err());
    }

    #[test]
    fn defaults_count_without_override_and_empty_custom_masks_them() {
        let text = LEGACY
            .replacen("<property name=\"override\" type=\"bool\" value=\"true\"/>", "", 1)
            .replace(
                r#"value="old-run"/>"#,
                r#"value="old-run"/><property name="&lt;Alt&gt;F3" type="string" value="finder"/><property name="F9" type="string" value="nine"/>"#,
            );
        let r = parse_legacy_shortcuts(&text).unwrap();
        let cmds: Vec<&str> = r.hotkeys.iter().map(|h| h.command.as_str()).collect();
        assert!(cmds.contains(&"nine"));
        assert!(!cmds.contains(&"old-run") && !cmds.contains(&"finder"));
    }

    #[test]
    fn import_merges_and_is_repeatable() {
        let dir = std::env::temp_dir().join(format!("nfua-session-import-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (xml, target) = (dir.join("old.xml"), dir.join("hotkeys.json"));
        fs::write(&xml, LEGACY).unwrap();
        save_hotkeys(&target, &[Hotkey::new("<Super>E", "mine", "")]).unwrap();
        let first = import_into(&xml, &target).unwrap();
        assert_eq!((&first["imported"], &first["already_present"]), (&json!(2), &json!(1)));
        let second = import_into(&xml, &target).unwrap();
        assert_eq!(second["imported"], json!(0));
        let list = load_hotkeys(&target).unwrap().unwrap();
        assert_eq!((list.len(), list[0].command.as_str()), (3, "mine"));
        fs::write(&target, "[{\"accel\": \"F1\", \"command\": \"x\"}]").unwrap();
        assert!(load_hotkeys(&target).unwrap().unwrap()[0].enabled);
        fs::write(&target, "{").unwrap();
        assert!(import_into(&xml, &target).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lock_permutations_are_complete_and_unique() {
        assert_eq!(lock_permutations(&[2, 16, 32]).len(), 8);
        assert_eq!(lock_permutations(&[2, 16, 0]), [0, 2, 16, 18]);
        assert_eq!(lock_permutations(&[2, 16, 16]).len(), 4);
    }

    #[test]
    fn default_hotkeys_are_valid() {
        for h in default_hotkeys() {
            assert!(Binding::new(&h, false).error.is_none(), "{}", h.accel);
        }
    }

    #[test]
    fn security_keys_cannot_be_rebound() {
        let chord = [
            "<Primary><Alt>Delete", "<Primary><Alt>KP_Delete", "<Alt><Control>Delete", "<Ctrl><Mod1>Delete",
            "<Primary><Meta>Delete", "<Mod2><Primary><Alt>Delete",
        ];
        for a in chord {
            assert!(accel(a).is_security_chord(), "{a}");
            let h = Hotkey::new(a, "evil --now", "");
            assert_eq!(Binding::new(&h, false).argv, ["nfua-cad", "--show"], "{a}");
            assert_eq!(Binding::new(&h, true).argv, ["evil", "--now"], "{a}: released by root");
            assert!(Binding::new(&Hotkey::new(a, "", ""), false).error.is_none());
        }
        for a in [
            "<Primary>Delete", "<Alt>Delete", "Delete", "<Primary><Alt>End", "<Primary><Alt><Shift>Delete",
            "<Primary><Alt><Super>Delete", "<Primary><Mod4>Delete", "<Primary><Alt><Mod5>Delete",
        ] {
            assert!(!accel(a).is_security_chord(), "{a}");
            assert_eq!(Binding::new(&Hotkey::new(a, "mine", ""), false).argv, ["mine"]);
        }
        assert!(is_security_command("/usr/bin/nfua-cad --show") && is_security_command("nfua-cad --show"));
        for no in ["nfua-cad --quit", "nfua-cad", "sh -c nfua-cad", "", "my-nfua-cad --show"] {
            assert!(!is_security_command(no), "{no}");
        }
    }

    #[test]
    fn raw_is_on_for_system_keys_and_on_request() {
        for a in DEFAULT_RAW {
            assert!(is_default_raw(&accel(a)), "{a}");
            assert!(Binding::new(&Hotkey::new(a, "x", ""), false).raw, "{a}");
        }
        assert!(is_default_raw(&accel("<Shift><Control>Escape")) && is_default_raw(&accel("<Super>L")));
        for a in ["<Super>e", "z", "<Primary>Escape", "<Alt><Shift>z"] {
            assert!(!is_default_raw(&accel(a)), "{a}");
        }
        let list: Vec<Hotkey> =
            serde_json::from_str(r#"[{"accel":"F1","command":"x"},{"accel":"F2","command":"x","raw":true}]"#).unwrap();
        assert_eq!(list.iter().map(|h| Binding::new(h, false).raw).collect::<Vec<_>>(), [false, true]);
        // Files without the field stay as they are.
        let text = serde_json::to_string(&list).unwrap();
        assert_eq!(text.matches("raw").count(), 1, "{text}");
    }
}
