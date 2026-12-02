//! Key combinations: Xfce accelerator form (`<Primary><Alt>Delete`) <-> modifiers + keysym.
//! 1:1 port of `nfua_keybinder/combo.py`.

use std::collections::BTreeSet;

/// Canonical display and accelerator order for modifiers.
pub const MODS: [&str; 4] = ["ctrl", "shift", "alt", "super"];

/// Ordered modifier set (`ctrl`, `shift`, `alt`, `super`).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mods {
    bits: u8,
}

impl Mods {
    pub const EMPTY: Self = Self { bits: 0 };
    pub const CTRL: u8 = 1 << 0;
    pub const SHIFT: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const SUPER: u8 = 1 << 3;

    pub fn new() -> Self {
        Self::EMPTY
    }

    pub fn from_names<'a>(iter: impl IntoIterator<Item = &'a str>) -> Self {
        let mut m = Self::EMPTY;
        for name in iter {
            m.insert(name);
        }
        m
    }

    pub fn insert(&mut self, name: &str) {
        if let Some(bit) = bit_of(name) {
            self.bits |= bit;
        }
    }

    pub fn remove(&mut self, name: &str) {
        if let Some(bit) = bit_of(name) {
            self.bits &= !bit;
        }
    }

    pub fn toggle(&mut self, name: &str) {
        if let Some(bit) = bit_of(name) {
            self.bits ^= bit;
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        bit_of(name).map(|b| (self.bits & b) != 0).unwrap_or(false)
    }

    pub fn without(&self, name: &str) -> Self {
        let mut c = self.clone();
        c.remove(name);
        c
    }

    pub fn is_empty(&self) -> bool {
        self.bits == 0
    }

    pub fn len(&self) -> usize {
        self.bits.count_ones() as usize
    }

    pub fn to_vec(&self) -> Vec<&'static str> {
        MODS.iter().copied().filter(|m| self.contains(m)).collect()
    }
}

fn bit_of(name: &str) -> Option<u8> {
    match name {
        "ctrl" => Some(Mods::CTRL),
        "shift" => Some(Mods::SHIFT),
        "alt" => Some(Mods::ALT),
        "super" => Some(Mods::SUPER),
        _ => None,
    }
}

pub fn mod_text(m: &str) -> &'static str {
    match m {
        "ctrl" => "Ctrl",
        "shift" => "Shift",
        "alt" => "Alt",
        "super" => "Super",
        _ => "",
    }
}

pub fn accel_of(m: &str) -> &'static str {
    match m {
        "ctrl" => "<Primary>",
        "shift" => "<Shift>",
        "alt" => "<Alt>",
        "super" => "<Super>",
        _ => "",
    }
}

pub fn mod_alias(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "primary" | "control" | "ctrl" | "ctl" => Some("ctrl"),
        "shift" => Some("shift"),
        "alt" | "mod1" => Some("alt"),
        "super" | "mod4" | "meta" | "hyper" => Some("super"),
        _ => None,
    }
}

pub fn mod_keysyms(m: &str) -> &'static [&'static str] {
    match m {
        "ctrl" => &["Control_L", "Control_R"],
        "shift" => &["Shift_L", "Shift_R"],
        "alt" => &["Alt_L", "Alt_R"],
        "super" => &["Super_L", "Super_R"],
        _ => &[],
    }
}

/// Readable names of keysyms that are not one printable character.
pub const KEY_TEXT: &[(&str, &str)] = &[
    ("Escape", "Esc"),
    ("BackSpace", "Backspace"),
    ("Return", "Enter"),
    ("KP_Enter", "Num Enter"),
    ("Prior", "Page Up"),
    ("Page_Up", "Page Up"),
    ("Next", "Page Down"),
    ("Page_Down", "Page Down"),
    ("Scroll_Lock", "Scroll Lock"),
    ("Caps_Lock", "Caps Lock"),
    ("Num_Lock", "Num Lock"),
    ("Print", "Print Screen"),
    ("Sys_Req", "SysRq"),
    ("Pause", "Pause"),
    ("Break", "Break"),
    ("Insert", "Insert"),
    ("Delete", "Delete"),
    ("Home", "Home"),
    ("End", "End"),
    ("Left", "Left"),
    ("Right", "Right"),
    ("Up", "Up"),
    ("Down", "Down"),
    ("space", "Space"),
    ("Tab", "Tab"),
    ("ISO_Left_Tab", "Tab"),
    ("Menu", "Menu"),
    ("Multi_key", "Compose"),
    ("grave", "`"),
    ("asciitilde", "~"),
    ("minus", "-"),
    ("equal", "="),
    ("bracketleft", "["),
    ("bracketright", "]"),
    ("backslash", "\\"),
    ("semicolon", ";"),
    ("apostrophe", "'"),
    ("comma", ","),
    ("period", "."),
    ("slash", "/"),
    ("less", "<"),
    ("greater", ">"),
    ("plus", "+"),
    ("XF86AudioMute", "Mute"),
    ("XF86AudioLowerVolume", "Volume Down"),
    ("XF86AudioRaiseVolume", "Volume Up"),
    ("XF86AudioPlay", "Play/Pause"),
    ("XF86AudioPause", "Pause media"),
    ("XF86AudioStop", "Stop media"),
    ("XF86AudioPrev", "Previous track"),
    ("XF86AudioNext", "Next track"),
    ("XF86AudioMicMute", "Mic Mute"),
    ("XF86MonBrightnessUp", "Brightness Up"),
    ("XF86MonBrightnessDown", "Brightness Down"),
    ("XF86HomePage", "Home Page"),
    ("HomePage", "Home Page"),
    ("XF86Mail", "Mail"),
    ("XF86WWW", "Web"),
    ("XF86Search", "Search"),
    ("XF86Calculator", "Calculator"),
    ("XF86Display", "Display"),
    ("XF86PowerOff", "Power"),
    ("XF86Sleep", "Sleep"),
    ("XF86Explorer", "My Computer"),
    ("XF86Favorites", "Favourites"),
    ("XF86Tools", "Media Player"),
    ("XF86Back", "Back"),
    ("XF86Forward", "Forward"),
    ("Super_L", "Super"),
    ("Super_R", "Super"),
    ("Control_L", "Ctrl"),
    ("Control_R", "Ctrl"),
    ("Shift_L", "Shift"),
    ("Shift_R", "Shift"),
    ("Alt_L", "Alt"),
    ("Alt_R", "Alt"),
    ("ISO_Level3_Shift", "AltGr"),
];

pub fn key_text_lookup(keysym: &str) -> Option<&'static str> {
    KEY_TEXT.iter().find(|&&(k, _)| k == keysym).map(|&(_, v)| v)
}

/// Reverse lookup from human-readable key text (case-insensitive) to keysym.
pub fn keysym_from_human(human: &str) -> Option<&'static str> {
    let low = human.to_ascii_lowercase();
    KEY_TEXT
        .iter()
        .rev()
        .find(|&&(_, v)| v.to_ascii_lowercase() == low)
        .map(|&(k, _)| k)
}

/// `Alt+S`-style readable name of one keysym.
pub fn key_text(keysym: Option<&str>) -> String {
    let Some(ks) = keysym else {
        return String::new();
    };
    if let Some(t) = key_text_lookup(ks) {
        return t.to_string();
    }
    if let Some(rest) = ks.strip_prefix("KP_") {
        return format!("Num {}", key_text_lookup(rest).unwrap_or(rest));
    }
    if ks.chars().count() == 1 {
        return ks.to_uppercase();
    }
    if let Some(rest) = ks.strip_prefix("XF86") {
        let mut out = String::with_capacity(rest.len() + 4);
        let chars: Vec<char> = rest.chars().collect();
        for (i, &ch) in chars.iter().enumerate() {
            if i > 0 && chars[i - 1].is_ascii_lowercase() && ch.is_ascii_uppercase() {
                out.push(' ');
            }
            out.push(ch);
        }
        return out;
    }
    ks.to_string()
}

/// Parse `<Primary><Alt>Delete` -> `(Mods({ctrl, alt}), "Delete")`.
/// Returns `None` if an unknown modifier appears or no keysym follows.
pub fn parse_accel(accel: &str) -> Option<(Mods, String)> {
    let mut mods = Mods::new();
    let mut pos = 0usize;
    let bytes = accel.as_bytes();
    while pos < bytes.len() && bytes[pos] == b'<' {
        let end_rel = accel[pos + 1..].find(['<', '>'])?;
        let end = pos + 1 + end_rel;
        if bytes[end] != b'>' {
            break;
        }
        let inner = &accel[pos + 1..end];
        let name = mod_alias(inner)?;
        mods.insert(name);
        pos = end + 1;
    }
    let key = &accel[pos..];
    if key.is_empty() {
        return None;
    }
    Some((mods, key.to_string()))
}

pub fn to_accel(mods: &Mods, keysym: Option<&str>) -> String {
    let mut s = String::new();
    for m in MODS {
        if mods.contains(m) {
            s.push_str(accel_of(m));
        }
    }
    if let Some(k) = keysym {
        s.push_str(k);
    }
    s
}

/// Format `Ctrl+Alt+Delete`; modifier-only chords end with the last modifier.
pub fn text(mods: &Mods, keysym: Option<&str>, trigger: Option<&str>) -> String {
    let mut parts: Vec<String> = MODS
        .iter()
        .filter(|&&m| mods.contains(m))
        .map(|&m| mod_text(m).to_string())
        .collect();
    if let Some(ks) = keysym {
        parts.push(key_text(Some(ks)));
    }
    let mut s = parts.join("+");
    match trigger {
        Some("tap") => s.push_str(" (tap)"),
        Some("release") => s.push_str(" (on release)"),
        _ => {}
    }
    s
}

pub fn layer_name(mods: &Mods) -> String {
    let parts: Vec<&str> = MODS
        .iter()
        .filter(|&&m| mods.contains(m))
        .map(|&m| mod_text(m))
        .collect();
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("+")
    }
}

/// Parse `'ctrl+alt'` / `'none'` / `''` -> `Mods`.
pub fn layer_from_text(s: &str) -> Result<Mods, String> {
    let mut out = Mods::new();
    let trimmed = s.trim().to_ascii_lowercase();
    for part in trimmed.split(|c: char| c == '+' || c == ',' || c.is_ascii_whitespace()) {
        if part.is_empty() || part == "none" {
            continue;
        }
        let Some(name) = mod_alias(part) else {
            return Err(format!("unknown modifier: {part}"));
        };
        out.insert(name);
    }
    Ok(out)
}

#[allow(dead_code)]
pub fn all_layers() -> Vec<Mods> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for mask in 0u8..16u8 {
        let mut m = Mods::new();
        for (i, &name) in MODS.iter().enumerate() {
            if (mask & (1 << i)) != 0 {
                m.insert(name);
            }
        }
        if seen.insert((m.len(), m.clone())) {
            out.push(m);
        }
    }
    out.sort_by_key(|m| (m.len(), m.to_vec()));
    out
}
