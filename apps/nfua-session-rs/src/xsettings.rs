//! Freedesktop XSETTINGS v0 manager plus `RESOURCE_MANAGER` synchronisation.
//!
//! The `_XSETTINGS_SETTINGS` property is written little-endian:
//! byte order (0), 3 pad, `CARD32` serial, `CARD32` count, then per setting: type, pad, name
//! length, padded name, last-change serial and the value.

use std::fs;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::{config as store, paths, theme};
use serde_json::{Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt, CreateWindowAux,
    EventMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::config::SessionConfig;

const TYPE_INT: u8 = 0;
const TYPE_STRING: u8 = 1;
const TYPE_COLOR: u8 = 2;
/// How long a replaced manager gets to destroy its window.
const REPLACE_WAIT: Duration = Duration::from_secs(5);

type AnyError = Box<dyn std::error::Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingValue {
    Int(i32),
    Str(String),
    /// 16-bit red, green, blue, alpha.
    Color([u16; 4]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub name: String,
    pub value: SettingValue,
    pub last_change: u32,
}

fn pad4(buf: &mut Vec<u8>) {
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

/// Encode the `_XSETTINGS_SETTINGS` property (little-endian).
pub fn encode(serial: u32, settings: &[Setting]) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(settings.len() as u32).to_le_bytes());
    for s in settings {
        out.push(match s.value {
            SettingValue::Int(_) => TYPE_INT,
            SettingValue::Str(_) => TYPE_STRING,
            SettingValue::Color(_) => TYPE_COLOR,
        });
        out.push(0);
        out.extend_from_slice(&(s.name.len() as u16).to_le_bytes());
        out.extend_from_slice(s.name.as_bytes());
        pad4(&mut out);
        out.extend_from_slice(&s.last_change.to_le_bytes());
        match &s.value {
            SettingValue::Int(v) => out.extend_from_slice(&v.to_le_bytes()),
            SettingValue::Str(v) => {
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                out.extend_from_slice(v.as_bytes());
                pad4(&mut out);
            }
            SettingValue::Color(c) => {
                for part in c {
                    out.extend_from_slice(&part.to_le_bytes());
                }
            }
        }
    }
    out
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    big: bool,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let part = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(part)
    }
    fn align(&mut self) {
        self.pos = (self.pos + 3) & !3;
    }
    fn u16(&mut self) -> Option<u16> {
        let b: [u8; 2] = self.take(2)?.try_into().ok()?;
        Some(if self.big { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
    }
    fn u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(if self.big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    }
}

/// Decode a `_XSETTINGS_SETTINGS` property of either byte order. `None` when malformed.
pub fn decode(data: &[u8]) -> Option<(u32, Vec<Setting>)> {
    let big = match data.first()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let mut r = Reader { data, pos: 4, big };
    let serial = r.u32()?;
    let count = r.u32()?;
    let mut out = Vec::new();
    for _ in 0..count {
        let kind = r.take(2)?[0];
        let len = r.u16()? as usize;
        let name = String::from_utf8(r.take(len)?.to_vec()).ok()?;
        r.align();
        let last_change = r.u32()?;
        let value = match kind {
            TYPE_INT => SettingValue::Int(r.u32()? as i32),
            TYPE_STRING => {
                let len = r.u32()? as usize;
                let text = String::from_utf8(r.take(len)?.to_vec()).ok()?;
                r.align();
                SettingValue::Str(text)
            }
            TYPE_COLOR => SettingValue::Color([r.u16()?, r.u16()?, r.u16()?, r.u16()?]),
            _ => return None,
        };
        out.push(Setting { name, value, last_change });
    }
    Some((serial, out))
}

/// Setting names: `[A-Za-z0-9_/]`, no leading digit or slash, no trailing or double slash.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.ends_with('/')
        && !name.contains("//")
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
}

/// `#rrggbb` or `#rrggbbaa` to 16-bit channels.
pub fn parse_color(s: &str) -> Option<[u16; 4]> {
    let hex = s.strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0xffff; 4];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().chunks(2)) {
        let text = std::str::from_utf8(pair).ok()?;
        *slot = u16::from(u8::from_str_radix(text, 16).ok()?) * 257;
    }
    Some(out)
}

/// Contents of the shell files the published values come from.
#[derive(Debug, Clone, PartialEq)]
pub struct Sources {
    pub theme: Map<String, Value>,
    pub fonts: Map<String, Value>,
    pub scale: Map<String, Value>,
    /// Smoothing when `fonts.json` does not say.
    pub default_smooth: bool,
    /// UI font family when `font_name` is empty.
    pub ui_family: Option<String>,
}

impl Sources {
    /// Read every file. A file that is broken (for example half written) keeps its contents
    /// from `previous`.
    pub fn load(previous: Option<&Sources>) -> Self {
        let read = |path: PathBuf, old: Option<&Map<String, Value>>| match store::read_checked(&path) {
            Ok(map) => map,
            Err(why) => {
                crate::log(&format!("kept the last good values: {why}"));
                old.cloned().unwrap_or_default()
            }
        };
        Self {
            theme: read(theme::theme_file(), previous.map(|p| &p.theme)),
            fonts: read(theme::fonts_file(), previous.map(|p| &p.fonts)),
            scale: read(paths::shell_file("scale.json"), previous.map(|p| &p.scale)),
            default_smooth: theme::font_smoothing().is_smooth(),
            ui_family: theme::ui_font_family(),
        }
    }

    /// Files whose changes must be republished.
    pub fn watched_files() -> Vec<PathBuf> {
        vec![
            theme::theme_file(),
            theme::fonts_file(),
            paths::shell_file("scale.json"),
            theme::font_roles_file(),
        ]
    }

    fn scale_factor(&self) -> f64 {
        let raw = self.scale.get("scale");
        raw.and_then(Value::as_f64)
            .or_else(|| raw.and_then(Value::as_str).and_then(|s| s.trim().parse().ok()))
            .filter(|v: &f64| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0)
            .clamp(1.0, 4.0)
    }
}

/// Everything to publish: XSETTINGS values and the X resources mirroring them.
#[derive(Debug, Clone, PartialEq)]
pub struct Desired {
    pub settings: Vec<(String, SettingValue)>,
    pub resources: Vec<(String, String)>,
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

/// Derive the published values. The scale is split the way toolkits expect it: the whole part
/// is the window scaling factor, the rest goes into the DPI (150 % = factor 1 at 144 DPI).
pub fn desired(src: &Sources, cfg: &SessionConfig) -> Desired {
    let dark = src
        .theme
        .get("apps")
        .and_then(Value::as_str)
        .and_then(theme::ThemeMode::from_str_opt)
        .unwrap_or(theme::ThemeMode::Dark)
        == theme::ThemeMode::Dark;
    let smooth = src
        .fonts
        .get("smoothing")
        .and_then(Value::as_str)
        .and_then(theme::FontSmoothing::from_str_opt)
        .map_or(src.default_smooth, theme::FontSmoothing::is_smooth);
    let scale = src.scale_factor();
    let factor = scale.floor();
    let dpi = match cfg.int("xft_dpi") {
        0 => 96.0 * scale / factor,
        n => n as f64,
    };

    let by_mode = |fixed: &str, light: &str, darkk: &str| {
        let own = cfg.text(fixed);
        clean(if !own.trim().is_empty() {
            own
        } else if dark {
            cfg.text(darkk)
        } else {
            cfg.text(light)
        })
    };
    let gtk_theme = by_mode("gtk_theme", "gtk_theme_light", "gtk_theme_dark");
    let icon_theme = by_mode("icon_theme", "icon_theme_light", "icon_theme_dark");
    let cursor_theme = clean(cfg.text("cursor_theme"));
    let cursor_size = match cfg.int("cursor_size") {
        0 => {
            let want = (32.0 * scale).round() as u32;
            nearest_cursor_size(&cursor_theme, want) as i32
        }
        n => n as i32,
    };
    let font_name = match cfg.text("font_name").trim() {
        "" => format!("{} 10", src.ui_family.as_deref().unwrap_or("Sans")),
        own => own.to_string(),
    };
    let font_name = clean(&font_name);

    let hinting = cfg.text("xft_hinting") != "off";
    let hint_style = match cfg.text("xft_hint_style") {
        "auto" if !hinting => "hintnone",
        "auto" if smooth => "hintslight",
        "auto" => "hintfull",
        own => own,
    }
    .to_string();
    let rgba = cfg.text("xft_rgba").to_string();

    use SettingValue::{Color, Int, Str};
    let mut settings = vec![
        ("Xft/DPI".to_string(), Int((dpi * 1024.0).round() as i32)),
        ("Xft/Antialias".into(), Int(smooth.into())),
        ("Xft/Hinting".into(), Int(hinting.into())),
        ("Xft/HintStyle".into(), Str(hint_style.clone())),
        ("Xft/RGBA".into(), Str(rgba.clone())),
        ("Net/ThemeName".into(), Str(gtk_theme)),
        ("Net/IconThemeName".into(), Str(icon_theme)),
        ("Gtk/CursorThemeName".into(), Str(cursor_theme.clone())),
        ("Gtk/CursorThemeSize".into(), Int(cursor_size)),
        ("Gtk/FontName".into(), Str(font_name)),
        ("Gdk/WindowScalingFactor".into(), Int(factor as i32)),
        ("Gtk/EnableAnimations".into(), Int(cfg.flag("animations").into())),
    ];
    for (name, raw) in &cfg.xsettings_extra {
        let value = match raw {
            Value::Bool(b) => Some(Int((*b).into())),
            Value::Number(n) => n.as_i64().and_then(|v| i32::try_from(v).ok()).map(Int),
            Value::String(s) => Some(Str(clean(s))),
            Value::Object(o) => o.get("color").and_then(Value::as_str).and_then(parse_color).map(Color),
            _ => None,
        };
        match value {
            Some(v) if is_valid_name(name) && !settings.iter().any(|(n, _)| n == name) => {
                settings.push((name.clone(), v));
            }
            _ => crate::log(&format!("xsettings_extra: {name:?} ignored")),
        }
    }

    let resources = vec![
        ("Xft.dpi".to_string(), format!("{}", (dpi * 100.0).round() / 100.0)),
        ("Xft.antialias".into(), u8::from(smooth).to_string()),
        ("Xft.hinting".into(), u8::from(hinting).to_string()),
        ("Xft.hintstyle".into(), hint_style),
        ("Xft.rgba".into(), rgba),
        ("Xcursor.theme".into(), cursor_theme),
        ("Xcursor.size".into(), cursor_size.to_string()),
    ];
    Desired { settings, resources }
}

/// Picture sizes listed in an Xcursor file's table of contents.
fn xcursor_sizes(path: &Path) -> Vec<u32> {
    const IMAGE: u32 = 0xfffd_0002;
    // Header and table of contents only: a theme link to a huge file or a device never loads whole.
    const MOST: u64 = 64 * 1024;
    let mut data = Vec::new();
    let Ok(file) = fs::File::open(path) else { return Vec::new() };
    if io::Read::read_to_end(&mut io::Read::take(file, MOST), &mut data).is_err() {
        return Vec::new();
    }
    let word = |pos: usize| {
        data.get(pos..pos + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if data.get(..4) != Some(b"Xcur") {
        return Vec::new();
    }
    let (Some(header), Some(count)) = (word(4), word(12)) else {
        return Vec::new();
    };
    (0..count.min(4096) as usize)
        .filter_map(|i| {
            let at = header as usize + i * 12;
            (word(at)? == IMAGE).then(|| word(at + 4)).flatten()
        })
        .filter(|s| (1..=1024).contains(s))
        .collect()
}

/// The size nearest to `want` that the theme really ships (so no toolkit has to blur it);
/// `want` itself when the theme cannot be read.
fn nearest_cursor_size(theme_name: &str, want: u32) -> u32 {
    if theme_name.is_empty() || theme_name.contains('/') {
        return want;
    }
    for base in [paths::home_dir().join(".icons"), PathBuf::from("/usr/share/icons")] {
        for file in ["default", "left_ptr", "arrow"] {
            let sizes = xcursor_sizes(&base.join(theme_name).join("cursors").join(file));
            if let Some(best) = sizes.into_iter().min_by_key(|s| (s.abs_diff(want), u32::MAX - s)) {
                return best;
            }
        }
    }
    want
}

/// Replace `ours` in an X resource string and keep every other line.
pub fn merge_resources(existing: &str, ours: &[(String, String)]) -> String {
    let mut out = String::new();
    for line in existing.lines() {
        let key = line.split(':').next().unwrap_or("").trim();
        if !line.trim().is_empty() && !ours.iter().any(|(k, _)| k == key) {
            out.push_str(line);
            out.push('\n');
        }
    }
    for (k, v) in ours {
        out.push_str(&format!("{k}:\t{v}\n"));
    }
    out
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn to_latin1(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(c as u32).unwrap_or(b'?'))
        .collect()
}

/// Write our keys into the root window's `RESOURCE_MANAGER`, only when something differs.
pub fn sync_resource_manager(
    conn: &RustConnection,
    root: Window,
    ours: &[(String, String)],
) -> Result<bool, AnyError> {
    let old = conn
        .get_property(false, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 1 << 20)?
        .reply()?;
    // STRING is Latin-1: byte-wise conversion keeps foreign lines intact.
    let merged = to_latin1(&merge_resources(&latin1(&old.value), ours));
    if merged == old.value {
        return Ok(false);
    }
    conn.change_property8(
        PropMode::REPLACE,
        root,
        AtomEnum::RESOURCE_MANAGER,
        AtomEnum::STRING,
        &merged,
    )?
    .check()?;
    Ok(true)
}

/// Why [`XSettingsServer::acquire`] did not succeed.
#[derive(Debug)]
pub enum AcquireError {
    /// Another manager owns the selection and `replace` was not asked for.
    Owned(Window),
    /// The old manager did not let go in time.
    Timeout,
    X11(AnyError),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owned(w) => write!(f, "another XSETTINGS manager is running (window {w:#x}); use --replace"),
            Self::Timeout => write!(f, "the old XSETTINGS manager did not release the selection"),
            Self::X11(e) => write!(f, "{e}"),
        }
    }
}

impl<E: Into<AnyError>> From<E> for AcquireError {
    fn from(e: E) -> Self {
        Self::X11(e.into())
    }
}

/// The running XSETTINGS manager of one screen.
pub struct XSettingsServer {
    root: Window,
    window: Window,
    selection: Atom,
    property: Atom,
    serial: u32,
    settings: Vec<Setting>,
    sources: Sources,
}

impl XSettingsServer {
    /// Take the `_XSETTINGS_S<screen>` selection and publish the first values.
    pub fn acquire(
        conn: &RustConnection,
        screen: usize,
        replace: bool,
        cfg: &SessionConfig,
    ) -> Result<Self, AcquireError> {
        let root = conn.setup().roots[screen].root;
        let atom = |name: &str| -> Result<Atom, AnyError> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let selection = atom(&format!("_XSETTINGS_S{screen}"))?;
        let property = atom("_XSETTINGS_SETTINGS")?;
        let manager = atom("MANAGER")?;

        let old = conn.get_selection_owner(selection)?.reply()?.owner;
        if old != x11rb::NONE && !replace {
            return Err(AcquireError::Owned(old));
        }
        // A BadWindow here means the old owner has just gone by itself.
        let old_alive = old != x11rb::NONE
            && conn
                .change_window_attributes(
                    old,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )?
                .check()
                .is_ok();

        let window = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            -100,
            -100,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()?;

        let mut server = Self {
            root,
            window,
            selection,
            property,
            serial: 0,
            settings: Vec::new(),
            sources: Sources::load(None),
        };
        let result = server.take_over(conn, manager, cfg, old_alive.then_some(old));
        if result.is_err() {
            server.release(conn);
        }
        result.map(|()| server)
    }

    fn take_over(
        &mut self,
        conn: &RustConnection,
        manager: Atom,
        cfg: &SessionConfig,
        old: Option<Window>,
    ) -> Result<(), AcquireError> {
        // The property is in place before anybody can see the new owner; its PropertyNotify
        // also delivers the server time the selection needs.
        let want = desired(&self.sources, cfg);
        self.store(conn, &want)?;
        let window = self.window;
        let time = wait_event(conn, Instant::now() + REPLACE_WAIT, |ev| match ev {
            Event::PropertyNotify(p) if p.window == window => Some(p.time),
            _ => None,
        })?
        .ok_or(AcquireError::Timeout)?;

        conn.set_selection_owner(window, self.selection, time)?.check()?;
        if conn.get_selection_owner(self.selection)?.reply()?.owner != window {
            return Err(AcquireError::Timeout);
        }
        if let Some(old) = old {
            wait_event(conn, Instant::now() + REPLACE_WAIT, |ev| match ev {
                Event::DestroyNotify(d) if d.window == old => Some(()),
                _ => None,
            })?
            .ok_or(AcquireError::Timeout)?;
        }
        let msg = ClientMessageEvent::new(32, self.root, manager, [time, self.selection, window, 0, 0]);
        conn.send_event(false, self.root, EventMask::STRUCTURE_NOTIFY, msg)?;
        sync_resource_manager(conn, self.root, &want.resources)?;
        conn.flush()?;
        Ok(())
    }

    fn store(&mut self, conn: &RustConnection, want: &Desired) -> Result<(), AnyError> {
        self.serial = self.serial.wrapping_add(1);
        self.settings = next_settings(&self.settings, &want.settings, self.serial);
        conn.change_property8(
            PropMode::REPLACE,
            self.window,
            self.property,
            self.property,
            &encode(self.serial, &self.settings),
        )?
        .check()?;
        Ok(())
    }

    /// Read the sources again. Publishes a new serial when a file's contents or a value changed
    /// and returns whether it did.
    pub fn reload(&mut self, conn: &RustConnection, cfg: &SessionConfig) -> Result<bool, AnyError> {
        let fresh = Sources::load(Some(&self.sources));
        let want = desired(&fresh, cfg);
        let same_values = want.settings.len() == self.settings.len()
            && want
                .settings
                .iter()
                .zip(&self.settings)
                .all(|((n, v), s)| *n == s.name && *v == s.value);
        if same_values && fresh == self.sources {
            return Ok(false);
        }
        self.sources = fresh;
        self.store(conn, &want)?;
        sync_resource_manager(conn, self.root, &want.resources)?;
        conn.flush()?;
        Ok(true)
    }

    /// True for the `SelectionClear` that says another manager took over.
    pub fn lost_to(&self, ev: &Event) -> bool {
        matches!(ev, Event::SelectionClear(c) if c.owner == self.window && c.selection == self.selection)
    }

    /// Destroy the manager window (which also gives up the selection).
    pub fn release(&self, conn: &RustConnection) {
        let _ = conn.destroy_window(self.window);
        let _ = conn.flush();
    }

    pub fn window(&self) -> Window {
        self.window
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    pub fn settings(&self) -> &[Setting] {
        &self.settings
    }
}

/// Carry `last_change` over for unchanged values and stamp the changed ones with `serial`.
pub fn next_settings(old: &[Setting], new: &[(String, SettingValue)], serial: u32) -> Vec<Setting> {
    new.iter()
        .map(|(name, value)| Setting {
            name: name.clone(),
            value: value.clone(),
            last_change: old
                .iter()
                .find(|s| s.name == *name && s.value == *value)
                .map_or(serial, |s| s.last_change),
        })
        .collect()
}

/// Wait for an event `pick` accepts; others are dropped (start-up only). `None` on time-out.
fn wait_event<T>(
    conn: &RustConnection,
    deadline: Instant,
    mut pick: impl FnMut(&Event) -> Option<T>,
) -> Result<Option<T>, AnyError> {
    loop {
        conn.flush()?;
        while let Some(ev) = conn.poll_for_event()? {
            if let Some(hit) = pick(&ev) {
                return Ok(Some(hit));
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let mut pfd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for an open socket.
        let rc = unsafe { libc::poll(&mut pfd, 1, left.as_millis().max(1) as libc::c_int) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn sources(theme: Value, fonts: Value, scale: Value) -> Sources {
        Sources {
            theme: map(theme),
            fonts: map(fonts),
            scale: map(scale),
            default_smooth: true,
            ui_family: Some("Test Sans".into()),
        }
    }

    fn get<'a>(d: &'a Desired, name: &str) -> &'a SettingValue {
        &d.settings.iter().find(|(n, _)| n == name).unwrap().1
    }

    fn res<'a>(d: &'a Desired, name: &str) -> &'a str {
        &d.resources.iter().find(|(n, _)| n == name).unwrap().1
    }

    #[test]
    fn encoding_is_exact_and_round_trips() {
        let list = vec![
            Setting { name: "Xft/DPI".into(), value: SettingValue::Int(98304), last_change: 3 },
            Setting { name: "A/b".into(), value: SettingValue::Str("hello".into()), last_change: 7 },
            Setting { name: "Empty".into(), value: SettingValue::Str(String::new()), last_change: 1 },
            Setting { name: "Neg".into(), value: SettingValue::Int(-5), last_change: 2 },
            Setting { name: "C/ol".into(), value: SettingValue::Color([1, 2, 0xfffe, 0xffff]), last_change: 9 },
        ];
        let raw = encode(9, &list);
        assert_eq!(&raw[..12], &[0, 0, 0, 0, 9, 0, 0, 0, 5, 0, 0, 0]);
        // type int, pad, length 7, name + 1 pad, last change, value 0x00018000
        assert_eq!(
            &raw[12..32],
            &[0, 0, 7, 0, b'X', b'f', b't', b'/', b'D', b'P', b'I', 0, 3, 0, 0, 0, 0, 0x80, 1, 0]
        );
        assert_eq!(raw.len() % 4, 0);
        assert_eq!(decode(&raw), Some((9, list)));
        for cut in 0..raw.len() {
            assert_eq!(decode(&raw[..cut]), None, "cut at {cut}");
        }
    }

    #[test]
    fn decodes_big_endian() {
        let raw = [1, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1, b'a', 0, 0, 0, 0, 0, 0, 2, 0, 0, 1, 0];
        let want = Setting { name: "a".into(), value: SettingValue::Int(256), last_change: 2 };
        assert_eq!(decode(&raw), Some((2, vec![want])));
    }

    #[test]
    fn values_follow_the_shell_files() {
        let cfg = SessionConfig::from_map(&map(json!({"cursor_theme": "no-such-theme"})));
        let d = desired(
            &sources(json!({"apps": "dark"}), json!({"smoothing": "off"}), json!({"scale": 2})),
            &cfg,
        );
        assert_eq!(*get(&d, "Xft/DPI"), SettingValue::Int(96 * 1024));
        assert_eq!(*get(&d, "Gdk/WindowScalingFactor"), SettingValue::Int(2));
        assert_eq!(*get(&d, "Xft/Antialias"), SettingValue::Int(0));
        assert_eq!(*get(&d, "Xft/HintStyle"), SettingValue::Str("hintfull".into()));
        assert_eq!(*get(&d, "Net/ThemeName"), SettingValue::Str("Adwaita-dark".into()));
        assert_eq!(*get(&d, "Gtk/CursorThemeSize"), SettingValue::Int(64));
        assert_eq!(*get(&d, "Gtk/FontName"), SettingValue::Str("Test Sans 10".into()));
        assert_eq!(res(&d, "Xft.dpi"), "96");
        assert_eq!(res(&d, "Xcursor.size"), "64");
        assert_eq!(d.settings.len(), 12);

        let d = desired(
            &sources(json!({"apps": "light"}), json!({"smoothing": "on"}), json!({"scale": 1.5})),
            &cfg,
        );
        assert_eq!(*get(&d, "Xft/DPI"), SettingValue::Int(144 * 1024));
        assert_eq!(*get(&d, "Gdk/WindowScalingFactor"), SettingValue::Int(1));
        assert_eq!(*get(&d, "Xft/HintStyle"), SettingValue::Str("hintslight".into()));
        assert_eq!(*get(&d, "Net/ThemeName"), SettingValue::Str("Adwaita".into()));
        assert_eq!(res(&d, "Xft.dpi"), "144");
        assert_eq!(res(&d, "Xft.antialias"), "1");
    }

    #[test]
    fn config_overrides_and_extra_settings() {
        let cfg = SessionConfig::from_map(&map(json!({
            "gtk_theme": "Own", "font_name": "Mono 12", "cursor_size": 48, "animations": false,
            "xft_dpi": 120, "xft_hinting": "off",
            "xsettings_extra": {
                "Gtk/MenuImages": true, "Net/DoubleClickTime": 400, "X/Accent": {"color": "#0080ff"},
                "bad name": 1, "Xft/DPI": 5, "Big": 99999999999i64
            }
        })));
        let d = desired(&sources(json!({}), json!({}), json!({"scale": "junk"})), &cfg);
        assert_eq!(*get(&d, "Net/ThemeName"), SettingValue::Str("Own".into()));
        assert_eq!(*get(&d, "Gtk/FontName"), SettingValue::Str("Mono 12".into()));
        assert_eq!(*get(&d, "Gtk/EnableAnimations"), SettingValue::Int(0));
        assert_eq!(*get(&d, "Xft/DPI"), SettingValue::Int(120 * 1024));
        assert_eq!(*get(&d, "Xft/HintStyle"), SettingValue::Str("hintnone".into()));
        assert_eq!(*get(&d, "Gtk/MenuImages"), SettingValue::Int(1));
        assert_eq!(*get(&d, "X/Accent"), SettingValue::Color([0, 0x8080, 0xffff, 0xffff]));
        assert_eq!(d.settings.len(), 15);
    }

    #[test]
    fn last_change_only_moves_for_changed_values() {
        let one = next_settings(&[], &[("a".into(), SettingValue::Int(1)), ("b".into(), SettingValue::Int(2))], 1);
        let two = next_settings(&one, &[("a".into(), SettingValue::Int(1)), ("b".into(), SettingValue::Int(3))], 2);
        assert_eq!((two[0].last_change, two[1].last_change), (1, 2));
    }

    #[test]
    fn resources_keep_foreign_lines() {
        let ours = vec![("Xft.dpi".to_string(), "96".to_string())];
        let merged = merge_resources("*customization:\t-color\nXft.dpi:\t120\nXft.dpix: 1\n", &ours);
        assert_eq!(merged, "*customization:\t-color\nXft.dpix: 1\nXft.dpi:\t96\n");
        assert_eq!(merge_resources(&merged, &ours), merged);
        let bytes: Vec<u8> = (1..=255).collect();
        assert_eq!(to_latin1(&latin1(&bytes)), bytes);
    }

    #[test]
    fn hostile_cursor_files_and_properties() {
        let dir = std::env::temp_dir().join(format!("nfua-session-xcur-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c");
        let mut good = b"Xcur".to_vec();
        for w in [16u32, 0x10000, 2, 0xfffd_0002, 24, 0, 0xfffd_0002, 0, 0] {
            good.extend_from_slice(&w.to_le_bytes());
        }
        fs::write(&f, &good).unwrap();
        assert_eq!(xcursor_sizes(&f), [24], "size 0 is dropped");
        for bad in [&b""[..], b"Xcur", b"Xcur\xff\xff\xff\xff\0\0\0\0\xff\xff\xff\xff", b"nope0000000000000000"] {
            fs::write(&f, bad).unwrap();
            assert!(xcursor_sizes(&f).is_empty());
        }
        assert!(xcursor_sizes(Path::new("/dev/zero")).is_empty(), "bounded read");
        assert!(xcursor_sizes(&dir).is_empty(), "a folder");
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(nearest_cursor_size("../x", 32), 32);
        // Hostile property data never panics.
        for raw in [&[][..], &[2, 0, 0, 0][..], &[0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff][..], &[0; 13][..]] {
            let _ = decode(raw);
        }
        assert_eq!(decode(&[0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]), Some((1, vec![])));
    }

    #[test]
    fn names_and_colors() {
        for good in ["Xft/DPI", "_a", "Gtk/Cursor_1"] {
            assert!(is_valid_name(good), "{good}");
        }
        for bad in ["", "/a", "a/", "a//b", "1a", "a b", "é"] {
            assert!(!is_valid_name(bad), "{bad}");
        }
        assert_eq!(parse_color("#ff000080"), Some([0xffff, 0, 0, 0x8080]));
        assert_eq!(parse_color("ff0000"), None);
        assert_eq!(parse_color("#ff00"), None);
    }
}
