//! Native X11 `CLIPBOARD` and `PRIMARY` selection manager.
//!
//! Supports:
//! - Plain UTF-8 text (`UTF8_STRING`, `text/plain;charset=utf-8`, `text/plain`, `TEXT`, `STRING`)
//! - Rich HTML (`text/html`) paired with plain-text fallback
//! - PNG images (`image/png`) and URI lists (`text/uri-list`)
//! - Full `TARGETS` advertisement
//! - Bounded-timeout `convert_selection` reader with instant self-owner fast path

use std::path::PathBuf;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, EventMask, PropMode, SelectionClearEvent, SelectionNotifyEvent,
    SelectionRequestEvent, Window,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

#[derive(Debug, Default, Clone)]
struct SelectionPayload {
    owned: bool,
    text: Option<String>,
    html: Option<String>,
    png: Option<Vec<u8>>,
    uri_list: Option<String>,
    cut: bool,
    secret: bool,
}

impl SelectionPayload {
    fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.html.is_none()
            && self.png.is_none()
            && self.uri_list.is_none()
    }

    fn clear(&mut self) {
        self.owned = false;
        self.text = None;
        self.html = None;
        self.png = None;
        self.uri_list = None;
        self.cut = false;
        self.secret = false;
    }
}

/// Format a `text/uri-list` payload into the `x-special/gnome-copied-files` format
/// (`"cut\nfile://..."` or `"copy\nfile://..."`).
pub fn format_gnome_copied_files(uri_list: &str, is_cut: bool) -> String {
    let verb = if is_cut { "cut" } else { "copy" };
    let lines: Vec<&str> = uri_list
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        verb.to_string()
    } else {
        format!("{verb}\n{}", lines.join("\n"))
    }
}

/// Parse an `x-special/gnome-copied-files` payload into `(paths, is_cut)`.
pub fn parse_gnome_copied_files(raw: &str) -> Option<(Vec<PathBuf>, bool)> {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let is_cut = match first {
        "cut" => true,
        "copy" => false,
        _ => return None,
    };
    let rest: String = lines.collect::<Vec<_>>().join("\n");
    let paths = crate::xdnd::parse_uri_list(&rest);
    if paths.is_empty() {
        None
    } else {
        Some((paths, is_cut))
    }
}

/// Manages X11 `CLIPBOARD` and `PRIMARY` selection ownership, serving, and reading.
#[derive(Debug, Clone)]
pub struct ClipboardManager {
    pub clipboard: Atom,
    pub primary: Atom,
    pub targets: Atom,
    pub utf8_string: Atom,
    pub text_plain_utf8: Atom,
    pub text_plain: Atom,
    pub text_atom: Atom,
    pub text_html: Atom,
    pub image_png: Atom,
    pub text_uri_list: Atom,
    pub gnome_copied_files: Atom,
    pub password_manager_hint: Atom,
    pub xfer_prop: Atom,
    clip_data: SelectionPayload,
    primary_data: SelectionPayload,
}

impl ClipboardManager {
    /// Intern all required X11 clipboard and MIME target atoms.
    pub fn new<C: Connection>(conn: &C) -> Result<Self, String> {
        let intern = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern {:?}: {e}", String::from_utf8_lossy(name)))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern reply {:?}: {e}", String::from_utf8_lossy(name)))
        };

        Ok(Self {
            clipboard: intern(b"CLIPBOARD")?,
            primary: Atom::from(AtomEnum::PRIMARY),
            targets: intern(b"TARGETS")?,
            utf8_string: intern(b"UTF8_STRING")?,
            text_plain_utf8: intern(b"text/plain;charset=utf-8")?,
            text_plain: intern(b"text/plain")?,
            text_atom: intern(b"TEXT")?,
            text_html: intern(b"text/html")?,
            image_png: intern(b"image/png")?,
            text_uri_list: intern(b"text/uri-list")?,
            gnome_copied_files: intern(b"x-special/gnome-copied-files")?,
            password_manager_hint: intern(b"x-kde-passwordManagerHint")?,
            xfer_prop: intern(b"NFUA_CLIP_XFER")?,
            clip_data: SelectionPayload::default(),
            primary_data: SelectionPayload::default(),
        })
    }

    /// True if we currently own `CLIPBOARD`.
    pub fn owns_clipboard(&self) -> bool {
        self.clip_data.owned
    }

    /// True if we currently own `PRIMARY`.
    pub fn owns_primary(&self) -> bool {
        self.primary_data.owned
    }

    /// Claim `CLIPBOARD` with UTF-8 plain text.
    pub fn set_text<C: Connection>(&mut self, conn: &C, win: Window, text: String) {
        self.clip_data = SelectionPayload {
            owned: true,
            text: Some(text),
            html: None,
            png: None,
            uri_list: None,
            cut: false,
            secret: false,
        };
        let _ = conn.set_selection_owner(win, self.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    /// Claim `CLIPBOARD` with sensitive UTF-8 text (such as passwords or keys),
    /// advertising `x-kde-passwordManagerHint=secret` so clipboard history ignores it.
    pub fn set_secret_text<C: Connection>(&mut self, conn: &C, win: Window, text: String) {
        self.clip_data = SelectionPayload {
            owned: true,
            text: Some(text),
            html: None,
            png: None,
            uri_list: None,
            cut: false,
            secret: true,
        };
        let _ = conn.set_selection_owner(win, self.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    /// Claim `CLIPBOARD` with both plain UTF-8 text and `text/html`.
    pub fn set_rich<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        plain: String,
        html: String,
    ) {
        self.clip_data = SelectionPayload {
            owned: true,
            text: Some(plain),
            html: Some(html),
            png: None,
            uri_list: None,
            cut: false,
            secret: false,
        };
        let _ = conn.set_selection_owner(win, self.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    /// Claim `CLIPBOARD` with raw `image/png` bytes.
    pub fn set_png<C: Connection>(&mut self, conn: &C, win: Window, png_bytes: Vec<u8>) {
        self.clip_data = SelectionPayload {
            owned: true,
            text: None,
            html: None,
            png: Some(png_bytes),
            uri_list: None,
            cut: false,
            secret: false,
        };
        let _ = conn.set_selection_owner(win, self.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    /// Claim `CLIPBOARD` with file URIs (`text/uri-list` + `x-special/gnome-copied-files` +
    /// plain-text local file paths joined by `\n`).
    pub fn set_file_uris<C: Connection>(
        &mut self,
        conn: &C,
        win: Window,
        uri_list: String,
        is_cut: bool,
    ) {
        let parsed = crate::xdnd::parse_uri_list(&uri_list);
        let plain = if parsed.is_empty() {
            uri_list.clone()
        } else {
            parsed
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.clip_data = SelectionPayload {
            owned: true,
            text: Some(plain),
            html: None,
            png: None,
            uri_list: Some(uri_list),
            cut: is_cut,
            secret: false,
        };
        let _ = conn.set_selection_owner(win, self.clipboard, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    /// Claim `CLIPBOARD` with a `text/uri-list` copy payload (and plain-text fallback).
    pub fn set_uri_list<C: Connection>(&mut self, conn: &C, win: Window, uri_list: String) {
        self.set_file_uris(conn, win, uri_list, false);
    }

    /// Claim `PRIMARY` selection with UTF-8 text (middle-click paste).
    pub fn set_primary<C: Connection>(&mut self, conn: &C, win: Window, text: String) {
        self.primary_data = SelectionPayload {
            owned: true,
            text: Some(text),
            html: None,
            png: None,
            uri_list: None,
            cut: false,
            secret: false,
        };
        let _ = conn.set_selection_owner(win, self.primary, x11rb::CURRENT_TIME);
        let _ = conn.flush();
    }

    /// Build the list of advertised `TARGETS` atoms for a payload.
    fn supported_targets(&self, data: &SelectionPayload) -> Vec<Atom> {
        let mut out = vec![self.targets];
        if data.text.is_some() {
            out.push(self.utf8_string);
            out.push(self.text_plain_utf8);
            out.push(self.text_plain);
            out.push(self.text_atom);
            out.push(Atom::from(AtomEnum::STRING));
        }
        if data.html.is_some() {
            out.push(self.text_html);
        }
        if data.png.is_some() {
            out.push(self.image_png);
        }
        if data.uri_list.is_some() {
            out.push(self.text_uri_list);
            out.push(self.gnome_copied_files);
        }
        if data.secret {
            out.push(self.password_manager_hint);
        }
        out
    }

    /// Answer an incoming X11 `SelectionRequestEvent` for `CLIPBOARD` or `PRIMARY`.
    ///
    /// Returns `true` if the event belonged to `CLIPBOARD` or `PRIMARY` (and a
    /// `SelectionNotify` reply was sent), or `false` if it belongs to another selection
    /// (such as `XdndSelection`).
    pub fn handle_selection_request<C: Connection>(
        &self,
        conn: &C,
        req: &SelectionRequestEvent,
    ) -> bool {
        let data = if req.selection == self.clipboard {
            &self.clip_data
        } else if req.selection == self.primary {
            &self.primary_data
        } else {
            return false;
        };

        let prop = if req.property == x11rb::NONE {
            req.target
        } else {
            req.property
        };

        let mut reply_prop = x11rb::NONE;

        if data.owned && !data.is_empty() {
            if req.target == self.targets {
                let tlist = self.supported_targets(data);
                if conn
                    .change_property32(PropMode::REPLACE, req.requestor, prop, AtomEnum::ATOM, &tlist)
                    .is_ok()
                {
                    reply_prop = prop;
                }
            } else if req.target == self.utf8_string
                || req.target == self.text_plain_utf8
                || req.target == self.text_plain
                || req.target == self.text_atom
                || req.target == Atom::from(AtomEnum::STRING)
            {
                if let Some(ref txt) = data.text {
                    if conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            req.target,
                            txt.as_bytes(),
                        )
                        .is_ok()
                    {
                        reply_prop = prop;
                    }
                }
            } else if req.target == self.text_html {
                if let Some(ref html) = data.html {
                    if conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            self.text_html,
                            html.as_bytes(),
                        )
                        .is_ok()
                    {
                        reply_prop = prop;
                    }
                }
            } else if req.target == self.image_png {
                if let Some(ref png) = data.png {
                    if conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            self.image_png,
                            png,
                        )
                        .is_ok()
                    {
                        reply_prop = prop;
                    }
                }
            } else if req.target == self.text_uri_list {
                if let Some(ref uris) = data.uri_list {
                    if conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            self.text_uri_list,
                            uris.as_bytes(),
                        )
                        .is_ok()
                    {
                        reply_prop = prop;
                    }
                }
            } else if req.target == self.gnome_copied_files {
                if let Some(ref uris) = data.uri_list {
                    let payload = format_gnome_copied_files(uris, data.cut);
                    if conn
                        .change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            prop,
                            self.gnome_copied_files,
                            payload.as_bytes(),
                        )
                        .is_ok()
                    {
                        reply_prop = prop;
                    }
                }
            } else if req.target == self.password_manager_hint
                && data.secret
                && conn
                    .change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        self.utf8_string,
                        b"secret",
                    )
                    .is_ok()
            {
                reply_prop = prop;
            }
        }

        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: reply_prop,
        };
        let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
        let _ = conn.flush();
        true
    }

    /// Update ownership state when another client takes over `CLIPBOARD` or `PRIMARY`.
    pub fn handle_selection_clear(&mut self, ev: &SelectionClearEvent) {
        if ev.selection == self.clipboard {
            self.clip_data.clear();
        } else if ev.selection == self.primary {
            self.primary_data.clear();
        }
    }

    /// Read raw bytes for a specific target atom from `CLIPBOARD` (`primary = false`) or
    /// `PRIMARY` (`primary = true`), bounded by `timeout`.
    pub fn read_target<C: Connection>(
        &self,
        conn: &C,
        win: Window,
        primary: bool,
        target: Atom,
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        let sel = if primary { self.primary } else { self.clipboard };
        let own = if primary {
            &self.primary_data
        } else {
            &self.clip_data
        };

        if let Ok(Ok(rep)) = conn.get_selection_owner(sel).map(|c| c.reply()) {
            if rep.owner == x11rb::NONE {
                return None;
            }
            if rep.owner == win && own.owned {
                if target == self.targets {
                    let tlist = self.supported_targets(own);
                    let mut out = Vec::with_capacity(tlist.len() * 4);
                    for a in tlist {
                        out.extend_from_slice(&a.to_ne_bytes());
                    }
                    return Some(out);
                } else if target == self.utf8_string
                    || target == self.text_plain_utf8
                    || target == self.text_plain
                    || target == self.text_atom
                    || target == Atom::from(AtomEnum::STRING)
                {
                    return own.text.as_ref().map(|s| s.as_bytes().to_vec());
                } else if target == self.text_html {
                    return own.html.as_ref().map(|s| s.as_bytes().to_vec());
                } else if target == self.image_png {
                    return own.png.clone();
                } else if target == self.text_uri_list {
                    return own.uri_list.as_ref().map(|s| s.as_bytes().to_vec());
                } else if target == self.gnome_copied_files {
                    return own
                        .uri_list
                        .as_ref()
                        .map(|s| format_gnome_copied_files(s, own.cut).into_bytes());
                } else if target == self.password_manager_hint && own.secret {
                    return Some(b"secret".to_vec());
                }
                return None;
            }
        }

        let _ = conn.delete_property(win, self.xfer_prop);
        conn.convert_selection(win, sel, target, self.xfer_prop, x11rb::CURRENT_TIME)
            .ok()?;
        let _ = conn.flush();

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                match ev {
                    Event::SelectionNotify(sn) if sn.selection == sel && sn.target == target => {
                        if sn.property == x11rb::NONE {
                            return None;
                        }
                        let rep = conn
                            .get_property(
                                true,
                                win,
                                sn.property,
                                AtomEnum::ANY,
                                0,
                                8 * 1024 * 1024,
                            )
                            .ok()?
                            .reply()
                            .ok()?;
                        return Some(rep.value);
                    }
                    Event::SelectionRequest(req) => {
                        let _ = self.handle_selection_request(conn, &req);
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    /// Read text from `CLIPBOARD` (`primary = false`) or `PRIMARY` (`primary = true`).
    ///
    /// Fast-paths immediately when `win` is the current owner; otherwise requests
    /// `UTF8_STRING`, falling back to `text/plain;charset=utf-8`, `text/plain`, and `STRING`
    /// within the bounded `timeout`.
    pub fn read_text<C: Connection>(
        &self,
        conn: &C,
        win: Window,
        primary: bool,
        timeout: Duration,
    ) -> Option<String> {
        let sel = if primary { self.primary } else { self.clipboard };
        let own = if primary {
            &self.primary_data
        } else {
            &self.clip_data
        };

        if let Ok(Ok(rep)) = conn.get_selection_owner(sel).map(|c| c.reply()) {
            if rep.owner == x11rb::NONE {
                return None;
            }
            if rep.owner == win && own.owned {
                return own.text.clone();
            }
        }

        let deadline = Instant::now() + timeout;
        let targets = [
            self.utf8_string,
            self.text_plain_utf8,
            self.text_plain,
            Atom::from(AtomEnum::STRING),
        ];
        for &target in &targets {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            if let Some(bytes) = self.read_target(conn, win, primary, target, rem) {
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
        None
    }

    /// Read file paths and cut/copy mode `(paths, is_cut)` from X11 `CLIPBOARD`.
    ///
    /// Fast-paths immediately when we own `CLIPBOARD`; otherwise queries
    /// `x-special/gnome-copied-files` first (preserving `cut` vs `copy`), falling back to
    /// `text/uri-list` (`is_cut = false`).
    pub fn read_file_uris<C: Connection>(
        &self,
        conn: &C,
        win: Window,
        timeout: Duration,
    ) -> Option<(Vec<PathBuf>, bool)> {
        if self.clip_data.owned {
            let still_ours = conn
                .get_selection_owner(self.clipboard)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.owner == win)
                .unwrap_or(true);
            if still_ours {
                let uris = self.clip_data.uri_list.as_deref()?;
                let paths = crate::xdnd::parse_uri_list(uris);
                return if paths.is_empty() {
                    None
                } else {
                    Some((paths, self.clip_data.cut))
                };
            }
        }

        let deadline = Instant::now() + timeout;
        let rem1 = deadline.saturating_duration_since(Instant::now());
        if !rem1.is_zero() {
            if let Some(bytes) = self.read_target(conn, win, false, self.gnome_copied_files, rem1) {
                let raw = String::from_utf8_lossy(&bytes);
                if let Some(parsed) = parse_gnome_copied_files(&raw) {
                    return Some(parsed);
                }
            }
        }
        let rem2 = deadline.saturating_duration_since(Instant::now());
        if !rem2.is_zero() {
            if let Some(bytes) = self.read_target(conn, win, false, self.text_uri_list, rem2) {
                let raw = String::from_utf8_lossy(&bytes);
                let paths = crate::xdnd::parse_uri_list(&raw);
                if !paths.is_empty() {
                    return Some((paths, false));
                }
            }
        }
        None
    }

    /// Read raw `image/png` bytes from X11 `CLIPBOARD`.
    pub fn read_png<C: Connection>(
        &self,
        conn: &C,
        win: Window,
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        let bytes = self.read_target(conn, win, false, self.image_png, timeout)?;
        if bytes.is_empty() {
            None
        } else {
            Some(bytes)
        }
    }

    /// Returns `true` if `CLIPBOARD` currently holds pasteable files, PNG image, or UTF-8 text.
    pub fn has_pasteable_files_or_media<C: Connection>(&self, conn: &C, win: Window) -> bool {
        if self.clip_data.owned {
            let still_ours = conn
                .get_selection_owner(self.clipboard)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.owner == win)
                .unwrap_or(true);
            if still_ours {
                return self.clip_data.uri_list.is_some()
                    || self.clip_data.png.is_some()
                    || self.clip_data.text.is_some();
            }
        }

        let Ok(Ok(rep)) = conn.get_selection_owner(self.clipboard).map(|c| c.reply()) else {
            return false;
        };
        if rep.owner == x11rb::NONE {
            return false;
        }
        let Some(raw) =
            self.read_target(conn, win, false, self.targets, Duration::from_millis(40))
        else {
            return false;
        };
        for chunk in raw.as_chunks::<4>().0 {
            let atom = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if atom == self.gnome_copied_files
                || atom == self.text_uri_list
                || atom == self.image_png
                || atom == self.utf8_string
                || atom == self.text_plain_utf8
                || atom == self.text_plain
            {
                return true;
            }
        }
        false
    }

    /// Returns `true` if X11 `CLIPBOARD` currently has an owner with available data.
    pub fn has_owner<C: Connection>(&self, conn: &C, win: Window) -> bool {
        let Ok(Ok(rep)) = conn.get_selection_owner(self.clipboard).map(|c| c.reply()) else {
            return false;
        };
        if rep.owner == x11rb::NONE {
            return false;
        }
        if rep.owner == win {
            self.clip_data.owned && !self.clip_data.is_empty()
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_payload_empty_and_clear() {
        let mut p = SelectionPayload::default();
        assert!(p.is_empty());
        p.owned = true;
        p.cut = true;
        p.text = Some("hello".into());
        assert!(!p.is_empty());
        p.clear();
        assert!(!p.owned);
        assert!(!p.cut);
        assert!(p.is_empty());
    }

    #[test]
    fn test_gnome_copied_files_cut_and_copy_roundtrip() {
        let uris = "file:///tmp/my%20file.txt\r\nfile:///tmp/dir/sub.png\r\n";

        let cut_payload = format_gnome_copied_files(uris, true);
        assert!(cut_payload.starts_with("cut\n"));
        assert!(!cut_payload.contains('\r'));
        let (cut_paths, is_cut) = parse_gnome_copied_files(&cut_payload).expect("parse cut");
        assert!(is_cut);
        assert_eq!(
            cut_paths,
            vec![
                PathBuf::from("/tmp/my file.txt"),
                PathBuf::from("/tmp/dir/sub.png")
            ]
        );

        let copy_payload = format_gnome_copied_files(uris, false);
        assert!(copy_payload.starts_with("copy\n"));
        let (copy_paths, is_cut2) = parse_gnome_copied_files(&copy_payload).expect("parse copy");
        assert!(!is_cut2);
        assert_eq!(copy_paths, cut_paths);

        assert!(parse_gnome_copied_files("invalid\nfile:///tmp/a").is_none());
        assert!(parse_gnome_copied_files("cut\n").is_none());
    }

    #[test]
    fn test_selection_payload_secret_flag_and_targets_clear() {
        let mut p = SelectionPayload {
            owned: true,
            text: Some("s3cr3t".into()),
            secret: true,
            ..SelectionPayload::default()
        };
        assert!(!p.is_empty());
        p.clear();
        assert!(!p.secret);
        assert!(!p.owned);
    }
}
