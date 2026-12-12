//! HUD hotkeys: X11 keysym naming, human-readable labels, conflict checks against the session's
//! `hotkeys.json`, and the sync that mirrors the six HUD bindings into that file.
//!
//! `HudConfig` is the source of truth for the six bindings; `hotkeys.json` (served by
//! `nfua-sessiond`) gets one entry per bound action running `nfua-hud-ctl <args>`. Only entries
//! that run exactly one of those six managed commands are rewritten on each sync (keeping their
//! `enabled` state); every other entry, including the user's own `nfua-hud-ctl …` keys such as
//! `zoom-reset` or `limit 144`, is left exactly as it is.

use std::path::Path;
use std::time::Duration;

use nfua_common_rs::ipc::{self, AskResult};
use nfua_hud::config::{HudAction, HudHotkeys};
use nfua_capture_proto::config::CaptureConfig;
use nfua_session_rs::hotkeys::{self, Accel, Hotkey, MOD_ALT, MOD_CTRL, MOD_HYPER, MOD_META, MOD_SHIFT, MOD_SUPER};
use crate::strings::{label, tr, trf};

/// Command name every HUD-owned `hotkeys.json` entry starts with.
pub const CTL_NAME: &str = "nfua-hud-ctl";
/// Installed controller used in new entries when present (absolute, so a minimal session
/// `PATH` still finds it).
pub const CTL_INSTALLED: &str = "/usr/local/bin/nfua-hud-ctl";

/// `ctl` path written into new entries.
pub fn ctl_command() -> String {
    if Path::new(CTL_INSTALLED).is_file() {
        CTL_INSTALLED.into()
    } else {
        CTL_NAME.into()
    }
}

// ---------------------------------------------------------------------------------------------
// Keysym naming
// ---------------------------------------------------------------------------------------------

/// Named keysyms a HUD binding is likely to use (X11 `keysymdef.h` names).
const NAMED: &[(u32, &str)] = &[
    (0xff08, "BackSpace"),
    (0xff09, "Tab"),
    (0xff0d, "Return"),
    (0xff13, "Pause"),
    (0xff14, "Scroll_Lock"),
    (0xff1b, "Escape"),
    (0xff50, "Home"),
    (0xff51, "Left"),
    (0xff52, "Up"),
    (0xff53, "Right"),
    (0xff54, "Down"),
    (0xff55, "Prior"),
    (0xff56, "Next"),
    (0xff57, "End"),
    (0xff61, "Print"),
    (0xff63, "Insert"),
    (0xff67, "Menu"),
    (0xff7f, "Num_Lock"),
    (0xff8d, "KP_Enter"),
    (0xff95, "KP_Home"),
    (0xff96, "KP_Left"),
    (0xff97, "KP_Up"),
    (0xff98, "KP_Right"),
    (0xff99, "KP_Down"),
    (0xff9a, "KP_Prior"),
    (0xff9b, "KP_Next"),
    (0xff9c, "KP_End"),
    (0xff9d, "KP_Begin"),
    (0xff9e, "KP_Insert"),
    (0xff9f, "KP_Delete"),
    (0xffaa, "KP_Multiply"),
    (0xffab, "KP_Add"),
    (0xffad, "KP_Subtract"),
    (0xffae, "KP_Decimal"),
    (0xffaf, "KP_Divide"),
    (0xffff, "Delete"),
    (0x20, "space"),
    (0x21, "exclam"),
    (0x22, "quotedbl"),
    (0x23, "numbersign"),
    (0x24, "dollar"),
    (0x25, "percent"),
    (0x26, "ampersand"),
    (0x27, "apostrophe"),
    (0x28, "parenleft"),
    (0x29, "parenright"),
    (0x2a, "asterisk"),
    (0x2b, "plus"),
    (0x2c, "comma"),
    (0x2d, "minus"),
    (0x2e, "period"),
    (0x2f, "slash"),
    (0x3a, "colon"),
    (0x3b, "semicolon"),
    (0x3c, "less"),
    (0x3d, "equal"),
    (0x3e, "greater"),
    (0x3f, "question"),
    (0x40, "at"),
    (0x5b, "bracketleft"),
    (0x5c, "backslash"),
    (0x5d, "bracketright"),
    (0x5e, "asciicircum"),
    (0x5f, "underscore"),
    (0x60, "grave"),
    (0x7b, "braceleft"),
    (0x7c, "bar"),
    (0x7d, "braceright"),
    (0x7e, "asciitilde"),
];

/// Accelerator key name of `keysym` that `keysym_from_name` maps back to the same keysym.
/// Letters come out lowercase (the session grabs letters by their unshifted keysym).
pub fn name_from_keysym(keysym: u32) -> Option<String> {
    if keysym == 0 {
        return None;
    }
    if let Some((_, n)) = NAMED.iter().find(|(k, _)| *k == keysym) {
        return Some((*n).into());
    }
    match keysym {
        0x30..=0x39 => return Some(char::from(keysym as u8).to_string()),
        0x41..=0x5a => return Some(char::from(keysym as u8 + 0x20).to_string()),
        0x61..=0x7a => return Some(char::from(keysym as u8).to_string()),
        0xffbe..=0xffe0 => return Some(format!("F{}", keysym - 0xffbe + 1)),
        0xffb0..=0xffb9 => return Some(format!("KP_{}", keysym - 0xffb0)),
        _ => {}
    }
    // Anything else (multimedia keys, other layouts): the raw value always round-trips.
    Some(format!("0x{keysym:x}"))
}

/// Modifier-only keysyms (Shift/Control/Caps/Alt/Super/Meta/Hyper/ISO_Level3/5 shifts).
pub fn is_modifier_keysym(ks: u32) -> bool {
    (0xffe1..=0xffee).contains(&ks) || (0xfe01..=0xfe13).contains(&ks) || ks == 0xff7e
}

/// Accelerator from a captured key press (`state` = X11 modifier mask).
pub fn accel_from_press(keysym: u32, state: u16) -> Option<String> {
    if is_modifier_keysym(keysym) {
        return None;
    }
    let key = name_from_keysym(keysym)?;
    let mut s = String::new();
    if state & 0x0004 != 0 {
        s.push_str("<Primary>");
    }
    if state & 0x0001 != 0 {
        s.push_str("<Shift>");
    }
    if state & 0x0008 != 0 {
        s.push_str("<Alt>");
    }
    if state & 0x0040 != 0 {
        s.push_str("<Super>");
    }
    s.push_str(&key);
    Some(s)
}

/// What a key press during a rebind means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Press {
    /// A modifier on its own: keep waiting for the key.
    Modifier,
    /// A combination that may be bound.
    Accel(String),
    /// Not bindable (the reason is shown, the rebind keeps waiting).
    Rejected(String),
}

/// AltGr (`ISO_Level3_Shift` = Mod5 on the usual layouts) is not representable in the session's
/// accelerators: dropping it would silently bind the bare key.
const STATE_MOD5: u16 = 0x0080;
const STATE_MOD3: u16 = 0x0020;

/// Classify a captured key press (`state` = X11 modifier mask).
pub fn classify_press(keysym: u32, state: u16) -> Press {
    if is_modifier_keysym(keysym) {
        return Press::Modifier;
    }
    if state & (STATE_MOD5 | STATE_MOD3) != 0 {
        return Press::Rejected(tr("AltGr combinations can't be bound, use Ctrl, Alt or Super").into());
    }
    let Some(accel) = accel_from_press(keysym, state) else {
        return Press::Modifier;
    };
    match validate_accel(&accel) {
        Some(why) => Press::Rejected(why),
        None => Press::Accel(accel),
    }
}

/// Keys that may be bound without a modifier: F13 and up, multimedia (XF86) and keypad keys.
fn bare_key_ok(keysym: u32) -> bool {
    (0xffca..=0xffe0).contains(&keysym) || (0x1008_0000..=0x1008_ffff).contains(&keysym) || (0xff80..=0xffbd).contains(&keysym)
}

/// Keys that type a character (Shift alone only changes which one).
fn is_printable(keysym: u32) -> bool {
    (0x20..=0x7e).contains(&keysym) || (0xa0..=0xff).contains(&keysym) || (0x100..=0x1fff).contains(&keysym) || keysym >= 0x0100_0000
}

/// F1..F12: games use them bare (plain F9 paused Dota 2), so they need at least Shift.
fn is_low_function_key(keysym: u32) -> bool {
    (0xffbe..=0xffc9).contains(&keysym)
}

/// `<Shift>F12` -> `Shift+F12`, `<Alt>bracketright` -> `Alt+]`. Empty -> `Unbound`.
pub fn display_accel(accel: &str) -> String {
    let mut rest = accel.trim();
    if rest.is_empty() {
        return "Unbound".into();
    }
    let mut parts: Vec<String> = Vec::new();
    while let Some(open) = rest.strip_prefix('<') {
        let Some((name, tail)) = open.split_once('>') else { break };
        parts.push(
            match name.to_ascii_lowercase().as_str() {
                "primary" | "control" | "ctrl" | "ctl" => "Ctrl",
                "shift" | "shft" => "Shift",
                "alt" | "mod1" => "Alt",
                "super" | "mod4" => "Super",
                "meta" => "Meta",
                "hyper" => "Hyper",
                other => return format!("{}{}", other, rest),
            }
            .into(),
        );
        rest = tail;
    }
    let key = match rest {
        "bracketleft" => "[".into(),
        "bracketright" => "]".into(),
        "minus" => "-".into(),
        "equal" => "=".into(),
        "plus" => "+".into(),
        "comma" => ",".into(),
        "period" => ".".into(),
        "slash" => "/".into(),
        "backslash" => "\\".into(),
        "semicolon" => ";".into(),
        "apostrophe" => "'".into(),
        "grave" => "`".into(),
        "space" => "Space".into(),
        "Prior" => "PgUp".into(),
        "Next" => "PgDn".into(),
        "Return" => "Enter".into(),
        "Escape" => "Esc".into(),
        "Scroll_Lock" => "ScrollLock".into(),
        k if k.chars().count() == 1 => k.to_ascii_uppercase(),
        k => k.replace('_', " "),
    };
    parts.push(key);
    parts.join("+")
}

/// Why `accel` cannot be bound (`None` = fine). Empty means "unbound" and is always fine.
pub fn validate_accel(accel: &str) -> Option<String> {
    if accel.trim().is_empty() {
        return None;
    }
    let a = match Accel::parse(accel) {
        Err(e) => return Some(trf("not a valid key combination: {0}", &[&e])),
        Ok(a) => a,
    };
    if a.is_security_chord() {
        return Some(tr("Ctrl+Alt+Del is reserved for the security page").into());
    }
    // Mod1 = Alt and Mod4 = Super on every NFUA layout.
    let strong = a.mods & (MOD_CTRL | MOD_ALT | MOD_SUPER | MOD_META | MOD_HYPER) != 0 || a.raw_mods & ((1 << 3) | (1 << 6)) != 0;
    if strong || bare_key_ok(a.keysym) {
        return None;
    }
    let shift = a.mods & MOD_SHIFT != 0;
    if is_printable(a.keysym) {
        return Some(if shift {
            tr("Shift with a typing key types a capital, add Ctrl, Alt or Super").into()
        } else {
            tr("a typing key alone would fire while you type, add Ctrl, Alt or Super").into()
        });
    }
    if shift {
        return None;
    }
    Some(if is_low_function_key(a.keysym) {
        tr("F1-F12 alone are game keys, add Shift, Ctrl, Alt or Super").into()
    } else {
        tr("a key alone would be taken from every app and game, add a modifier").into()
    })
}

/// Why `accel` must not be saved for `action` (`None` = free): another HUD action or an enabled
/// session entry already uses the same combination.
pub fn binding_conflict(hk: &HudHotkeys, action: HudAction, accel: &str, session: &[Hotkey]) -> Option<String> {
    let mine = Accel::parse(accel).ok()?;
    for other in HudAction::ALL.into_iter().filter(|&o| o != action) {
        if Accel::parse(hk.get(other)).is_ok_and(|o| o.same_combo(&mine)) {
            return Some(trf("{0} already uses {1}", &[&label(other.label()), &display_accel(accel)]));
        }
    }
    foreign_conflict(session, accel).map(|h| trf("{0} is already used by {1}", &[&display_accel(accel), &describe_entry(h)]))
}

// ---------------------------------------------------------------------------------------------
// hotkeys.json merge / conflicts
// ---------------------------------------------------------------------------------------------

/// Arguments of a HUD entry (`None` if the command is not `nfua-hud-ctl …`).
fn hud_args(h: &Hotkey) -> Option<Vec<String>> {
    let argv = hotkeys::split_command(&h.command)
        .unwrap_or_else(|_| h.command.split_whitespace().map(String::from).collect());
    let first = argv.first()?;
    let base = first.rsplit('/').next().unwrap_or(first);
    (base == CTL_NAME).then(|| argv[1..].to_vec())
}

#[cfg(test)]
fn is_hud_entry(h: &Hotkey) -> bool {
    hud_args(h).is_some()
}

/// The managed HUD action an entry runs: exactly one of the six `nfua-hud-ctl` commands this
/// sync writes, or the older installer's `record-toggle <secs>` entry (comment `nfua-hud …`).
/// The user's own entries (`show`, `preset full`, `zoom-reset`, `limit 144`, …) are not managed.
fn managed_action_of(h: &Hotkey) -> Option<HudAction> {
    let args = hud_args(h)?;
    let joined = args.join(" ");
    if let Some(a) = HudAction::ALL.into_iter().find(|a| a.ctl_args() == joined) {
        return Some(a);
    }
    match args.as_slice() {
        [verb, secs] if verb == "record-toggle" && secs.parse::<u32>().is_ok() && h.comment.trim_start().starts_with("nfua-hud") => {
            Some(HudAction::Record)
        }
        _ => None,
    }
}

/// `list` with the managed HUD entries replaced by one entry per bound action. Every other entry
/// keeps its order and content. A managed entry the user disabled stays disabled. Managed
/// entries are `raw`, so they also fire while a fullscreen game holds the keyboard.
pub fn merge_hud_hotkeys(list: &[Hotkey], hk: &HudHotkeys, ctl: &str) -> Vec<Hotkey> {
    let mut out: Vec<Hotkey> = list.iter().filter(|h| managed_action_of(h).is_none()).cloned().collect();
    for a in HudAction::ALL {
        let accel = hk.get(a).trim();
        if accel.is_empty() {
            continue;
        }
        let enabled = list
            .iter()
            .find(|h| managed_action_of(h) == Some(a))
            .is_none_or(|h| h.enabled);
        let mut e = Hotkey::new(
            accel,
            &format!("{ctl} {}", a.ctl_args()),
            &format!("nfua-hud: {}", a.label()),
        );
        e.raw = true;
        e.enabled = enabled;
        out.push(e);
    }
    out
}

/// Two accelerators name the same key combination (empty never matches).
pub fn same_combo(a: &str, b: &str) -> bool {
    match (Accel::parse(a), Accel::parse(b)) {
        (Ok(x), Ok(y)) => x.same_combo(&y),
        _ => false,
    }
}

/// One enabled `hotkeys.json` entry not managed by this sync (the user's own `nfua-hud-ctl`
/// keys included) that uses the same key combination as `accel`.
pub fn foreign_conflict<'a>(list: &'a [Hotkey], accel: &str) -> Option<&'a Hotkey> {
    let mine = Accel::parse(accel).ok()?;
    list.iter().find(|h| {
        h.enabled && managed_action_of(h).is_none() && Accel::parse(&h.accel).is_ok_and(|o| o.same_combo(&mine))
    })
}

/// Text naming a foreign entry: its comment, else its command.
pub fn describe_entry(h: &Hotkey) -> String {
    if h.comment.trim().is_empty() {
        h.command.clone()
    } else {
        h.comment.clone()
    }
}

// ---------------------------------------------------------------------------------------------
// Capture hotkeys (nfua-capture-ctl), opt-in
// ---------------------------------------------------------------------------------------------

/// Command name of the capture controller.
pub const CAP_CTL_NAME: &str = "nfua-capture-ctl";
const CAP_CTL_INSTALLED: &str = "/usr/local/bin/nfua-capture-ctl";
/// Marker appended to a desktop entry that the capture keys took over (removed on hand-back).
const TAKEN_OVER: &str = " [off: NFUA Capture]";

pub fn cap_ctl_command() -> String {
    if Path::new(CAP_CTL_INSTALLED).is_file() {
        CAP_CTL_INSTALLED.into()
    } else {
        CAP_CTL_NAME.into()
    }
}

/// The capture actions that get a hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapKey {
    Menu,
    Save,
    Record,
    Replay,
    Shot,
}

impl CapKey {
    pub const ALL: [CapKey; 5] = [CapKey::Menu, CapKey::Save, CapKey::Record, CapKey::Replay, CapKey::Shot];

    pub fn label(self) -> &'static str {
        match self {
            CapKey::Menu => "Capture Bar (in game)",
            CapKey::Save => "Save Instant Replay",
            CapKey::Record => "Start / Stop Recording",
            CapKey::Replay => "Instant Replay On / Off",
            CapKey::Shot => "Lossless Screenshot",
        }
    }

    pub fn ctl_args(self) -> &'static str {
        match self {
            CapKey::Menu => "menu",
            CapKey::Save => "save",
            CapKey::Record => "record toggle",
            CapKey::Replay => "replay toggle",
            CapKey::Shot => "shot",
        }
    }

    pub fn get(self, c: &CaptureConfig) -> &str {
        match self {
            CapKey::Menu => &c.key_menu,
            CapKey::Save => &c.key_save,
            CapKey::Record => &c.key_record,
            CapKey::Replay => &c.key_replay,
            CapKey::Shot => &c.key_shot,
        }
    }

    pub fn set(self, c: &mut CaptureConfig, accel: &str) {
        let v = accel.to_string();
        match self {
            CapKey::Menu => c.key_menu = v,
            CapKey::Save => c.key_save = v,
            CapKey::Record => c.key_record = v,
            CapKey::Replay => c.key_replay = v,
            CapKey::Shot => c.key_shot = v,
        }
    }

}

fn cap_managed(h: &Hotkey) -> Option<CapKey> {
    let argv = hotkeys::split_command(&h.command).unwrap_or_else(|_| h.command.split_whitespace().map(String::from).collect());
    let first = argv.first()?;
    if first.rsplit('/').next() != Some(CAP_CTL_NAME) {
        return None;
    }
    let joined = argv[1..].join(" ");
    CapKey::ALL.into_iter().find(|k| k.ctl_args() == joined)
}

fn is_overlay_entry(h: &Hotkey) -> bool {
    h.command.split_whitespace().next().is_some_and(|c| c.rsplit('/').next() == Some("nfua-overlay"))
}

/// `list` with the capture entries in line with `cap`. With capture keys on, a desktop overlay
/// entry on the same key is switched off (and marked); with them off, it is handed back.
pub fn merge_capture_hotkeys(list: &[Hotkey], cap: &CaptureConfig, ctl: &str) -> Vec<Hotkey> {
    let mut out: Vec<Hotkey> = list.iter().filter(|h| cap_managed(h).is_none()).cloned().collect();
    // Hand back everything we took over; it is taken again below if still needed.
    for h in out.iter_mut() {
        if let Some(c) = h.comment.strip_suffix(TAKEN_OVER) {
            h.comment = c.to_string();
            h.enabled = true;
        }
    }
    if !cap.hotkeys_enabled {
        return out;
    }
    for k in CapKey::ALL {
        let accel = k.get(cap).trim();
        let Ok(mine) = Accel::parse(accel) else { continue };
        for h in out.iter_mut() {
            if h.enabled && is_overlay_entry(h) && Accel::parse(&h.accel).is_ok_and(|o| o.same_combo(&mine)) {
                h.enabled = false;
                h.comment.push_str(TAKEN_OVER);
            }
        }
        let enabled = list.iter().find(|h| cap_managed(h) == Some(k)).is_none_or(|h| h.enabled);
        let mut e = Hotkey::new(accel, &format!("{ctl} {}", k.ctl_args()), &format!("nfua-capture: {}", k.label()));
        e.raw = true;
        e.enabled = enabled;
        out.push(e);
    }
    out
}

/// The list in use: the file, or the session's built-in list while there is none.
pub fn load_list(file: &Path) -> Result<Vec<Hotkey>, String> {
    Ok(hotkeys::effective_hotkeys(hotkeys::load_hotkeys(file)?))
}

/// `true` if `hotkeys.json` does not yet carry exactly the HUD entries `hk` wants.
pub fn needs_sync(file: &Path, hk: &HudHotkeys, ctl: &str, cap: Option<&CaptureConfig>) -> bool {
    match load_list(file) {
        Ok(list) => merge_all(&list, hk, ctl, cap) != list,
        Err(_) => false,
    }
}

fn merge_all(list: &[Hotkey], hk: &HudHotkeys, ctl: &str, cap: Option<&CaptureConfig>) -> Vec<Hotkey> {
    let hud = merge_hud_hotkeys(list, hk, ctl);
    match cap {
        Some(c) => merge_capture_hotkeys(&hud, c, &cap_ctl_command()),
        None => hud,
    }
}

/// Mirror `hk` into `file`, then ask the session on `sock` to reload. A list the session refuses
/// is put back. Returns a short human status.
pub fn sync_hotkeys_at(file: &Path, sock: &Path, hk: &HudHotkeys, ctl: &str, cap: Option<&CaptureConfig>) -> Result<String, String> {
    let old = std::fs::read_to_string(file).ok();
    let list = load_list(file)?;
    let merged = merge_all(&list, hk, ctl, cap);
    if merged == list && old.is_some() {
        return Ok("session hotkeys already up to date".into());
    }
    hotkeys::save_hotkeys(file, &merged)?;
    match ipc::ask(sock, "RELOAD-HOTKEYS", Duration::from_secs(3)) {
        AskResult::Reply(r) if r.starts_with("ERR") => {
            match &old {
                Some(t) => {
                    let _ = nfua_common_rs::config::atomic_write_text(file, t);
                }
                None => {
                    let _ = std::fs::remove_file(file);
                }
            }
            let _ = ipc::ask(sock, "RELOAD-HOTKEYS", Duration::from_secs(3));
            Err(format!("the session refused the hotkeys: {}", r[3..].trim()))
        }
        AskResult::Reply(r) => Ok(format!("hotkeys active ({})", r.trim_start_matches("OK").trim())),
        // Without a running session (or a slow one) the file is read at the next start/inotify.
        AskResult::NoServer | AskResult::NoReply => Ok("hotkeys saved (session picks them up)".into()),
    }
}

/// Sync with the real session files.
pub fn sync_hotkeys(hk: &HudHotkeys, cap: &CaptureConfig) -> Result<String, String> {
    sync_hotkeys_at(
        &nfua_session_rs::config::hotkeys_file(),
        &nfua_session_rs::config::socket_path(),
        hk,
        &ctl_command(),
        Some(cap),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_session_rs::keysyms::keysym_from_name;

    fn name_resolves_to(name: &str, keysym: u32) -> bool {
        keysym_from_name(name) == Some(keysym)
    }

    fn hk(accel: &str, cmd: &str) -> Hotkey {
        Hotkey::new(accel, cmd, "")
    }

    #[test]
    fn keysym_names_round_trip_through_the_session_parser() {
        let mut checked = 0;
        for ks in (0x20u32..=0x7e).chain(0xff08..=0xffff).chain([0x1008ff13, 0xfe03]) {
            if (0x41..=0x5a).contains(&ks) || is_modifier_keysym(ks) {
                continue;
            }
            let Some(n) = name_from_keysym(ks) else { continue };
            assert!(name_resolves_to(&n, ks), "{ks:#x} -> {n:?} must map back");
            checked += 1;
        }
        assert!(checked > 150);
        assert_eq!(name_from_keysym(0x5d).as_deref(), Some("bracketright"));
        assert_eq!(name_from_keysym(0xffc9).as_deref(), Some("F12"));
        assert_eq!(name_from_keysym(0x41).as_deref(), Some("a"), "letters lowercase");
        // Every default HUD accelerator parses in the session.
        for a in HudAction::ALL {
            assert!(Accel::parse(a.default_accel()).is_ok(), "{}", a.default_accel());
        }
    }

    #[test]
    fn capture_builds_session_accelerators() {
        assert_eq!(accel_from_press(0xffc9, 0x0001).as_deref(), Some("<Shift>F12"));
        assert_eq!(accel_from_press(0x5d, 0x0008).as_deref(), Some("<Alt>bracketright"));
        assert_eq!(accel_from_press(0x70, 0x0004 | 0x0040).as_deref(), Some("<Primary><Super>p"));
        assert_eq!(accel_from_press(0xffe1, 0x0001), None, "modifier alone is ignored");
        // NumLock (Mod2) / CapsLock in the state never leak into the binding.
        assert_eq!(accel_from_press(0xffc6, 0x0001 | 0x0010 | 0x0002).as_deref(), Some("<Shift>F9"));
        let a = Accel::parse(&accel_from_press(0x5b, 0x0008).unwrap()).unwrap();
        assert!(a.same_combo(&Accel::parse("<Alt>bracketleft").unwrap()));
    }

    #[test]
    fn human_labels() {
        assert_eq!(display_accel("<Shift>F12"), "Shift+F12");
        assert_eq!(display_accel("<Alt>bracketright"), "Alt+]");
        assert_eq!(display_accel("<Alt>bracketleft"), "Alt+[");
        assert_eq!(display_accel("<Primary><Shift>s"), "Ctrl+Shift+S");
        assert_eq!(display_accel(""), "Unbound");
        assert_eq!(display_accel("KP_Add"), "KP Add");
    }

    #[test]
    fn validation_refuses_junk_and_security_chord() {
        let g = crate::strings::tests::LocaleGuard::set("en");
        assert!(validate_accel("<Shift>F12").is_none());
        assert!(validate_accel("").is_none());
        assert!(validate_accel("<Bogus>F1").is_some());
        assert!(validate_accel("<Shift>NoSuchKey").is_some());
        assert!(validate_accel("<Primary><Alt>Delete").unwrap().contains("security"));
        assert!(validate_accel("<Control><Meta>KP_Delete").is_some());
        // The reason reads in the user's language.
        g.switch("uk");
        assert_eq!(validate_accel("<Primary><Alt>Delete").as_deref(), Some("Ctrl+Alt+Del зарезервовано для сторінки безпеки"));
        assert!(matches!(classify_press(0x5d, 0x0080), Press::Rejected(r) if r.starts_with("Комбінації з AltGr")));
    }

    #[test]
    fn merge_replaces_old_hud_entries_and_keeps_foreign_ones() {
        let mut old_f9 = hk("F9", "/usr/local/bin/nfua-hud-ctl record-toggle 60");
        old_f9.comment = "nfua-hud 60s benchmark record toggle".into();
        let mut old_toggle = hk("<Shift>F12", "/usr/local/bin/nfua-hud-ctl toggle");
        old_toggle.raw = true;
        let list = vec![
            hk("<Super>e", "nfua-explorer"),
            old_f9,
            hk("<Alt>z", "nfua-overlay --toggle"),
            old_toggle,
        ];
        let mut want = HudHotkeys::default();
        want.set(HudAction::ZoomOut, "");
        let merged = merge_hud_hotkeys(&list, &want, "/usr/local/bin/nfua-hud-ctl");
        // Foreign entries untouched, in order, first.
        assert_eq!(merged[0], list[0]);
        assert_eq!(merged[1], list[2]);
        let hud: Vec<&Hotkey> = merged.iter().filter(|h| is_hud_entry(h)).collect();
        assert_eq!(hud.len(), 5, "unbound zoom-out omitted");
        assert!(merged.iter().all(|h| h.accel != "F9"), "plain F9 (pauses Dota 2) is gone");
        let rec = hud.iter().find(|h| h.accel == "<Shift>F9").unwrap();
        assert_eq!(rec.command, "/usr/local/bin/nfua-hud-ctl record-toggle");
        assert_eq!(rec.comment, "nfua-hud: Record Benchmark");
        assert!(hud.iter().all(|h| h.raw), "managed HUD keys fire over fullscreen games");
        assert!(hud.iter().any(|h| h.accel == "<Alt>bracketright" && h.command.ends_with("zoom-in")));
        assert!(hud.iter().any(|h| h.command.ends_with("vsync next")));
        // Idempotent.
        assert_eq!(merge_hud_hotkeys(&merged, &want, "/usr/local/bin/nfua-hud-ctl"), merged);
        // Bare command name is recognised too.
        assert!(is_hud_entry(&hk("F1", "nfua-hud-ctl show")));
        assert!(!is_hud_entry(&hk("F1", "nfua-hud-settings")));
    }

    #[test]
    fn merge_keeps_user_hud_entries_and_disabled_state() {
        let mut off = hk("<Shift>F11", "/usr/local/bin/nfua-hud-ctl preset next");
        off.enabled = false;
        let mut user_rec = hk("<Primary>F9", "nfua-hud-ctl record-toggle 30");
        user_rec.comment = "my 30 s run".into();
        let list = vec![
            hk("<Alt>0", "nfua-hud-ctl zoom-reset"),
            hk("<Alt>p", "nfua-hud-ctl pos tl"),
            hk("<Alt>l", "nfua-hud-ctl limit 144"),
            hk("<Alt>s", "nfua-hud-ctl show"),
            hk("<Alt>f", "nfua-hud-ctl preset full"),
            user_rec.clone(),
            off,
        ];
        let merged = merge_hud_hotkeys(&list, &HudHotkeys::default(), "nfua-hud-ctl");
        for keep in &list[..6] {
            assert!(merged.contains(keep), "user entry {:?} kept", keep.command);
        }
        let preset: Vec<&Hotkey> = merged.iter().filter(|h| h.command == "nfua-hud-ctl preset next").collect();
        assert_eq!(preset.len(), 1);
        assert!(!preset[0].enabled, "a managed key the user disabled stays disabled");
        assert!(merged.iter().filter(|h| h.command == "nfua-hud-ctl toggle").all(|h| h.enabled), "new ones start enabled");
        assert_eq!(merge_hud_hotkeys(&merged, &HudHotkeys::default(), "nfua-hud-ctl"), merged, "idempotent");
    }

    #[test]
    fn bare_and_shifted_typing_keys_are_refused() {
        assert!(validate_accel("l").is_some(), "bare letter");
        assert!(validate_accel("bracketright").is_some(), "bare ]");
        assert!(validate_accel("<Shift>l").is_some(), "Shift+letter");
        assert!(validate_accel("F9").unwrap().contains("F1-F12"), "plain F9 (pauses Dota 2)");
        assert!(validate_accel("Home").is_some());
        assert!(validate_accel("<Alt>l").is_none());
        assert!(validate_accel("<Shift>F9").is_none(), "Shift+F-key is the default style");
        assert!(validate_accel("<Super>1").is_none());
        assert!(validate_accel("<Mod4>k").is_none(), "Mod4 = Super");
        assert!(validate_accel("F13").is_none(), "F13+ never collide with typing or games");
        assert!(validate_accel("XF86AudioPlay").is_none());
        assert!(validate_accel("KP_Add").is_none());
        for a in HudAction::ALL {
            assert!(validate_accel(a.default_accel()).is_none(), "{}", a.default_accel());
        }
    }

    #[test]
    fn altgr_and_modifier_presses_never_bind_a_bare_key() {
        assert_eq!(classify_press(0xffe9, 0), Press::Modifier, "Alt alone keeps waiting");
        assert!(matches!(classify_press(0x5d, 0x0080), Press::Rejected(r) if r.contains("AltGr")));
        assert!(matches!(classify_press(0x6c, 0), Press::Rejected(_)), "bare l");
        assert_eq!(classify_press(0x5d, 0x0008), Press::Accel("<Alt>bracketright".into()));
        assert_eq!(classify_press(0xffc9, 0x0001 | 0x0010), Press::Accel("<Shift>F12".into()), "NumLock ignored");
    }

    #[test]
    fn conflicts_are_refused_on_save() {
        let hk = HudHotkeys::default();
        let mut ov = Hotkey::new("<Alt>z", "nfua-overlay --toggle", "Overlay");
        ov.enabled = true;
        let session = vec![ov, Hotkey::new("<Shift>F12", "nfua-hud-ctl toggle", "nfua-hud: Show / Hide HUD")];
        let why = binding_conflict(&hk, HudAction::Preset, "<Shift>F12", &session).unwrap();
        assert!(why.contains(HudAction::Toggle.label()), "{why}");
        assert!(binding_conflict(&hk, HudAction::Preset, "<Alt>Z", &session).unwrap().contains("Overlay"));
        assert!(binding_conflict(&hk, HudAction::Toggle, "<Shift>F12", &session).is_none(), "own key is not a clash");
        assert!(binding_conflict(&hk, HudAction::Preset, "<Primary><Alt>h", &session).is_none());
    }

    #[test]
    fn capture_keys_take_over_the_overlay_and_hand_it_back() {
        let mut ov = hk("<Alt>z", "nfua-overlay --toggle");
        ov.comment = "Overlay".into();
        let list = vec![ov.clone(), hk("<Super>e", "nfua-explorer")];
        let off = CaptureConfig::default();
        assert_eq!(merge_capture_hotkeys(&list, &off, "nfua-capture-ctl"), list, "opt-in: nothing changes");
        let on = CaptureConfig { hotkeys_enabled: true, ..CaptureConfig::default() };
        let m = merge_capture_hotkeys(&list, &on, "nfua-capture-ctl");
        let o = m.iter().find(|h| h.command == "nfua-overlay --toggle").unwrap();
        assert!(!o.enabled && o.comment.ends_with(TAKEN_OVER), "disabled, never deleted");
        let menu = m.iter().find(|h| h.command == "nfua-capture-ctl menu").unwrap();
        assert!(menu.raw && menu.enabled && menu.accel == "<Alt>z");
        assert_eq!(m.iter().filter(|h| cap_managed(h).is_some()).count(), 5);
        assert_eq!(merge_capture_hotkeys(&m, &on, "nfua-capture-ctl"), m, "idempotent");
        // Off again: the overlay entry is exactly as it was.
        let back = merge_capture_hotkeys(&m, &off, "nfua-capture-ctl");
        assert_eq!(back, list);
    }

    #[test]
    fn foreign_conflicts_are_found_in_any_spelling() {
        let mut ov = hk("<Alt>z", "nfua-overlay --toggle");
        ov.comment = "Overlay".into();
        let mut off = hk("<Shift>F10", "x");
        off.enabled = false;
        let list = vec![ov, off, hk("<Shift>F12", "nfua-hud-ctl toggle")];
        assert_eq!(describe_entry(foreign_conflict(&list, "<Alt>Z").unwrap()), "Overlay");
        assert!(foreign_conflict(&list, "<Shift>F10").is_none(), "disabled entries never conflict");
        assert!(foreign_conflict(&list, "<Shift>F12").is_none(), "HUD's own entries are not foreign");
        assert!(foreign_conflict(&list, "").is_none());
    }

    #[test]
    fn sync_writes_temp_file_and_survives_no_session() {
        let dir = std::env::temp_dir().join(format!("nfua-hud-settings-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hotkeys.json");
        let sock = dir.join("no-such.sock");
        std::fs::write(
            &file,
            r#"[{"accel":"F9","command":"/usr/local/bin/nfua-hud-ctl record-toggle 60","enabled":true,"comment":"nfua-hud 60s benchmark record toggle"},
               {"accel":"<Super>e","command":"nfua-explorer","enabled":true,"comment":"Files"}]"#,
        )
        .unwrap();
        let hk = HudHotkeys::default();
        assert!(needs_sync(&file, &hk, "nfua-hud-ctl", None));
        let msg = sync_hotkeys_at(&file, &sock, &hk, "nfua-hud-ctl", None).unwrap();
        assert!(msg.contains("saved"), "{msg}");
        assert!(!needs_sync(&file, &hk, "nfua-hud-ctl", None));
        let list = hotkeys::load_hotkeys(&file).unwrap().unwrap();
        assert_eq!(list.len(), 7, "the old installer's F9 entry is replaced");
        assert_eq!(list[0].accel, "<Super>e");
        assert!(sync_hotkeys_at(&file, &sock, &hk, "nfua-hud-ctl", None).unwrap().contains("up to date"));
        // Missing file: starts from the session defaults (they keep working) plus the HUD keys.
        let fresh = dir.join("fresh.json");
        sync_hotkeys_at(&fresh, &sock, &hk, "nfua-hud-ctl", None).unwrap();
        let l = hotkeys::load_hotkeys(&fresh).unwrap().unwrap();
        assert_eq!(l.len(), hotkeys::default_hotkeys().len() + 6);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
