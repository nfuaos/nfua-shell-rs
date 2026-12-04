//! Native X11 `CLIPBOARD` / `PRIMARY` selection manager, `EnablePrimaryPaste` setting reader,
//! and multi-group X11 keysym-to-Unicode decoder (US + Ukrainian `є і ї ґ` + Cyrillic).

use std::fs;
use std::path::Path;

use nfua_common_rs::paths::{self, XdgKind};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, EventMask, PropMode, SelectionNotifyEvent,
    SelectionRequestEvent, Window, SELECTION_NOTIFY_EVENT,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub struct X11Clipboard {
    pub atom_clipboard: Atom,
    pub atom_primary: Atom,
    pub atom_targets: Atom,
    pub atom_utf8: Atom,
    pub atom_text: Atom,
    pub atom_paste_prop: Atom,
    pub clipboard_text: String,
    pub primary_text: String,
    pub owns_clipboard: bool,
    pub owns_primary: bool,
    pending_selection: Option<Atom>,
    pending_fallback_string: bool,
}

impl X11Clipboard {
    pub fn new(conn: &RustConnection) -> Self {
        let intern = |name: &[u8]| -> Atom {
            conn.intern_atom(false, name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.atom)
                .unwrap_or(0)
        };
        Self {
            atom_clipboard: intern(b"CLIPBOARD"),
            atom_primary: AtomEnum::PRIMARY.into(),
            atom_targets: intern(b"TARGETS"),
            atom_utf8: intern(b"UTF8_STRING"),
            atom_text: intern(b"TEXT"),
            atom_paste_prop: intern(b"NFUA_TERM_PASTE"),
            clipboard_text: String::new(),
            primary_text: String::new(),
            owns_clipboard: false,
            owns_primary: false,
            pending_selection: None,
            pending_fallback_string: false,
        }
    }

    pub fn set_clipboard(&mut self, conn: &RustConnection, win: Window, text: String) {
        if text.is_empty() {
            return;
        }
        self.clipboard_text = text;
        if self.atom_clipboard != 0 {
            let _ = conn.set_selection_owner(win, self.atom_clipboard, x11rb::CURRENT_TIME);
            let _ = conn.flush();
            self.owns_clipboard = true;
        }
    }

    pub fn set_primary(&mut self, conn: &RustConnection, win: Window, text: String) {
        if text.is_empty() {
            return;
        }
        self.primary_text = text;
        let _ = conn.set_selection_owner(win, self.atom_primary, x11rb::CURRENT_TIME);
        let _ = conn.flush();
        self.owns_primary = true;
    }

    /// Request text from `CLIPBOARD` (or `PRIMARY` if `primary == true`).
    /// Returns `Some(text)` immediately if we currently own the selection; otherwise initiates
    /// async `ConvertSelection` and returns `None` (result arrives in `handle_selection_notify`).
    pub fn request_paste(
        &mut self,
        conn: &RustConnection,
        win: Window,
        primary: bool,
    ) -> Option<String> {
        let sel = if primary {
            self.atom_primary
        } else {
            self.atom_clipboard
        };
        if primary && self.owns_primary && !self.primary_text.is_empty() {
            return Some(self.primary_text.clone());
        }
        if !primary && self.owns_clipboard && !self.clipboard_text.is_empty() {
            return Some(self.clipboard_text.clone());
        }
        if sel == 0 || self.atom_paste_prop == 0 {
            return if primary {
                (!self.primary_text.is_empty()).then(|| self.primary_text.clone())
            } else {
                (!self.clipboard_text.is_empty()).then(|| self.clipboard_text.clone())
            };
        }
        let target = if self.atom_utf8 != 0 {
            self.atom_utf8
        } else {
            AtomEnum::STRING.into()
        };
        self.pending_selection = Some(sel);
        self.pending_fallback_string = target == self.atom_utf8;
        let _ = conn.delete_property(win, self.atom_paste_prop);
        let _ = conn.convert_selection(win, sel, target, self.atom_paste_prop, x11rb::CURRENT_TIME);
        let _ = conn.flush();
        None
    }

    pub fn handle_selection_clear(&mut self, selection: Atom) {
        if selection == self.atom_clipboard {
            self.owns_clipboard = false;
        } else if selection == self.atom_primary {
            self.owns_primary = false;
        }
    }

    pub fn handle_selection_request(&self, conn: &RustConnection, req: &SelectionRequestEvent) {
        let data = if req.selection == self.atom_clipboard && self.owns_clipboard {
            Some(self.clipboard_text.as_bytes())
        } else if req.selection == self.atom_primary && self.owns_primary {
            Some(self.primary_text.as_bytes())
        } else {
            None
        };

        let prop = if req.property == 0 {
            req.target
        } else {
            req.property
        };

        let mut served_prop: Atom = 0;
        if let Some(bytes) = data {
            if req.target == self.atom_targets {
                let mut targets = vec![self.atom_targets, AtomEnum::STRING.into()];
                if self.atom_utf8 != 0 {
                    targets.push(self.atom_utf8);
                }
                if self.atom_text != 0 {
                    targets.push(self.atom_text);
                }
                if conn
                    .change_property32(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        AtomEnum::ATOM,
                        &targets,
                    )
                    .is_ok()
                {
                    served_prop = prop;
                }
            } else if req.target == self.atom_utf8
                || req.target == Atom::from(AtomEnum::STRING)
                || req.target == self.atom_text
            {
                if conn
                    .change_property8(PropMode::REPLACE, req.requestor, prop, req.target, bytes)
                    .is_ok()
                {
                    served_prop = prop;
                }
            }
        }

        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: served_prop,
        };
        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
        let _ = conn.flush();
    }

    pub fn handle_selection_notify(
        &mut self,
        conn: &RustConnection,
        win: Window,
        ev: &SelectionNotifyEvent,
    ) -> Option<String> {
        if ev.property == 0 {
            if self.pending_fallback_string {
                if let Some(sel) = self.pending_selection {
                    self.pending_fallback_string = false;
                    let _ = conn.convert_selection(
                        win,
                        sel,
                        AtomEnum::STRING.into(),
                        self.atom_paste_prop,
                        x11rb::CURRENT_TIME,
                    );
                    let _ = conn.flush();
                    return None;
                }
            }
            self.pending_selection = None;
            self.pending_fallback_string = false;
            return None;
        }
        self.pending_selection = None;
        self.pending_fallback_string = false;
        let reply = conn
            .get_property(
                true,
                win,
                ev.property,
                AtomEnum::ANY,
                0,
                256 * 1024, // up to 1 MiB paste
            )
            .ok()?
            .reply()
            .ok()?;
        if reply.value.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&reply.value).into_owned())
    }
}

/// Read the user's `EnablePrimaryPaste` preference (middle-click paste).
/// Checks XSETTINGS `Gtk/EnablePrimaryPaste` first, then
/// `~/.config/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml`.
/// Defaults to `true` (standard X11) if neither sets it explicitly.
pub fn read_enable_primary_paste(conn: Option<&RustConnection>, screen_num: usize) -> bool {
    if let Some(c) = conn {
        if let Some(v) = read_xsettings_enable_primary_paste(c, screen_num) {
            return v;
        }
    }
    let xml_path = paths::xdg_base(XdgKind::Config)
        .join("xfce4")
        .join("xfconf")
        .join("xfce-perchannel-xml")
        .join("xsettings.xml");
    read_enable_primary_paste_from_xml(&xml_path).unwrap_or(true)
}

pub fn read_enable_primary_paste_from_xml(path: &Path) -> Option<bool> {
    let text = fs::read_to_string(path).ok()?;
    let marker = "name=\"EnablePrimaryPaste\"";
    let pos = text.find(marker)?;
    let line = &text[pos..];
    let end = line.find('\n').unwrap_or(line.len());
    let snippet = &line[..end];
    if snippet.contains("value=\"false\"") {
        Some(false)
    } else if snippet.contains("value=\"true\"") {
        Some(true)
    } else {
        None
    }
}

fn read_xsettings_enable_primary_paste(conn: &RustConnection, screen_num: usize) -> Option<bool> {
    let sel_name = format!("_XSETTINGS_S{screen_num}");
    let sel_atom = conn.intern_atom(false, sel_name.as_bytes()).ok()?.reply().ok()?.atom;
    let owner = conn.get_selection_owner(sel_atom).ok()?.reply().ok()?.owner;
    if owner == 0 {
        return None;
    }
    let prop_atom = conn
        .intern_atom(false, b"_XSETTINGS_SETTINGS")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = conn
        .get_property(false, owner, prop_atom, prop_atom, 0, 16384)
        .ok()?
        .reply()
        .ok()?;
    let data = &reply.value;
    if data.len() < 12 {
        return None;
    }
    let le = data[0] == 0;
    let read_u16 = |off: usize| -> u16 {
        if le {
            u16::from_le_bytes([data[off], data[off + 1]])
        } else {
            u16::from_be_bytes([data[off], data[off + 1]])
        }
    };
    let read_i32 = |off: usize| -> i32 {
        if le {
            i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        } else {
            i32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        }
    };
    let count = read_i32(8).max(0) as usize;
    let mut pos = 12usize;
    for _ in 0..count {
        if pos + 4 > data.len() {
            break;
        }
        let kind = data[pos];
        let name_len = read_u16(pos + 2) as usize;
        pos += 4;
        if pos + name_len > data.len() {
            break;
        }
        let name = String::from_utf8_lossy(&data[pos..pos + name_len]).into_owned();
        pos += (name_len + 3) & !3;
        pos += 4; // serial
        if pos > data.len() {
            break;
        }
        match kind {
            0 => {
                if pos + 4 > data.len() {
                    break;
                }
                let val = read_i32(pos);
                pos += 4;
                if name == "Gtk/EnablePrimaryPaste" {
                    return Some(val != 0);
                }
            }
            1 => {
                if pos + 4 > data.len() {
                    break;
                }
                let slen = read_i32(pos).max(0) as usize;
                pos += 4 + ((slen + 3) & !3);
            }
            2 => {
                pos += 8;
            }
            _ => break,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_enable_primary_paste_xml_parse() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-rust-lab-xset-{}.xml",
            std::process::id()
        ));
        fs::write(
            &tmp,
            r#"<channel name="xsettings"><property name="EnablePrimaryPaste" type="bool" value="false"/></channel>"#,
        )
        .unwrap();
        assert_eq!(read_enable_primary_paste_from_xml(&tmp), Some(false));
        let _ = fs::remove_file(&tmp);
    }
}
