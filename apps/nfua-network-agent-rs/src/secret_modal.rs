//! 1:1 NetworkManager Secret Agent Password Dialog matching `nfua-network/nfua_network/ui/agentui.py`
//! and `shots/agent-wifi-retry-{dark,light}.png`, `shots/agent-vpn-dark.png`.
//!
//! All typed secrets live in [`SecretString`] (volatile zeroize on submit/cancel/drop, never logged).

use std::collections::HashMap;

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DELETE, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_SPACE,
    XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::xcursor::CursorKind;
use nfua_common_rs::xkb;
use serde_json::{json, Value};

use crate::flyout::PhysRect;
use crate::icons::{draw_checkbox, draw_eye_icon};
use crate::state::{SecretReply, SecretReq, SecretString};

pub const MODAL_LOGICAL_W: i32 = 420;
const XK_BACKSPACE: u32 = 0xff08;

/// NetworkManager rejects non-ASCII Wi-Fi keys (WPA PSK is 8-63 printable ASCII).
fn field_is_ascii_only(key: &str) -> bool {
    matches!(key, "psk" | "wep-key0" | "leap-password")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalHit {
    Field(usize),
    Eye(usize),
    Remember,
    Connect,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalOutcome {
    None,
    Repaint,
    Submit,
    Cancel,
}

pub struct ModalField {
    pub key: String,
    pub label: String,
    pub secret: SecretString,
    pub cursor: usize,
    pub revealed: bool,
    pub input_rect: PhysRect,
    pub eye_rect: PhysRect,
}

pub struct SecretModalView {
    pub req: SecretReq,
    pub fields: Vec<ModalField>,
    pub focused_field: usize,
    pub remember: bool,
    pub error_msg: String,
    pub hover_xy: Option<(i32, i32)>,
    pub remember_rect: PhysRect,
    pub connect_rect: PhysRect,
    pub cancel_rect: PhysRect,
    pub hits: Vec<(PhysRect, ModalHit)>,
}

impl SecretModalView {
    pub fn new(req: SecretReq) -> Self {
        let can_save = req.can_save();
        let fields = req
            .keys
            .iter()
            .map(|k| ModalField {
                key: k.key.clone(),
                label: k.label.clone(),
                secret: SecretString::new(),
                cursor: 0,
                revealed: false,
                input_rect: PhysRect { x: 0, y: 0, w: 0, h: 0 },
                eye_rect: PhysRect { x: 0, y: 0, w: 0, h: 0 },
            })
            .collect();
        Self {
            req,
            fields,
            focused_field: 0,
            remember: can_save,
            error_msg: String::new(),
            hover_xy: None,
            remember_rect: PhysRect { x: 0, y: 0, w: 0, h: 0 },
            connect_rect: PhysRect { x: 0, y: 0, w: 0, h: 0 },
            cancel_rect: PhysRect { x: 0, y: 0, w: 0, h: 0 },
            hits: Vec::new(),
        }
    }

    pub fn clear_secrets(&mut self) {
        for f in &mut self.fields {
            f.secret.clear();
            f.cursor = 0;
            f.revealed = false;
        }
    }

    pub fn take_submit_reply(&mut self) -> SecretReply {
        let mut values = HashMap::new();
        for f in &mut self.fields {
            let plain = f.secret.take_into_string();
            f.cursor = 0;
            f.revealed = false;
            values.insert(f.key.clone(), SecretString::from_string(plain));
        }
        SecretReply::Values {
            values,
            remember: self.remember && self.req.can_save(),
        }
    }

    pub fn measure(&self, text: &mut TextEngine, scale: f32) -> (u32, u32) {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let (_, _, head_lh) = text.line_metrics(16.0, scale, FontRole::UiBold);
        let (_, _, body_lh) = text.line_metrics(12.5, scale, FontRole::UiRegular);

        let mut h = s(16) + head_lh;
        if self.req.retry {
            h += s(10) + body_lh;
        }
        if !self.req.username.is_empty() {
            h += s(10) + body_lh;
        }
        for _ in &self.fields {
            h += s(10) + s(26);
        }
        h += s(10) + s(20); // Remember checkbox
        if !self.req.can_save() {
            h += s(6) + body_lh;
        }
        if !self.error_msg.is_empty() {
            h += s(8) + body_lh;
        }
        h += s(18) + s(28) + s(14); // gap + buttons + bottom margin

        let w = s(MODAL_LOGICAL_W).max(s(420));
        (w as u32, h.max(s(150)) as u32)
    }

    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        scale: f32,
        override_light: Option<bool>,
    ) {
        let th = theme::current_theme();
        let light = override_light.unwrap_or(th.apps_mode == ThemeMode::Light);
        let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let pw = surf.width() as i32;
        let ph = surf.height() as i32;

        let bg = if light { (0xf0, 0xf0, 0xf0) } else { (0x20, 0x20, 0x20) };
        let outer_border = if light { (0xb4, 0xb4, 0xb4) } else { (0x45, 0x45, 0x45) };
        let fg = if light { (0x00, 0x00, 0x00) } else { (0xff, 0xff, 0xff) };
        let dim = if light { (0x5c, 0x5c, 0x5c) } else { (0xa0, 0xa0, 0xa0) };
        let err_col = if light { (0xc5, 0x0f, 0x1f) } else { (0xff, 0x6b, 0x6b) };
        let inp_bg = if light { (0xff, 0xff, 0xff) } else { (0x25, 0x25, 0x25) };
        let inp_bdr = if light { (0xab, 0xab, 0xab) } else { (0x3e, 0x3e, 0x3e) };
        let inp_focus = if light { accent } else { (0x4a, 0x4a, 0x4a) };
        let btn_bg = if light { (0xe1, 0xe1, 0xe1) } else { (0x33, 0x33, 0x33) };
        let btn_hov = if light { (0xe5, 0xf1, 0xfb) } else { (0x42, 0x42, 0x42) };
        let btn_bdr = if light { (0xad, 0xad, 0xad) } else { (0x80, 0x80, 0x80) };

        let pad_x = s(18);
        let mut y = s(16);
        let (head_asc, _, head_lh) = text.line_metrics(16.0, scale, FontRole::UiBold);
        let (body_asc, _, body_lh) = text.line_metrics(12.5, scale, FontRole::UiRegular);

        self.hits.clear();
        surf.clear(bg);
        surf.stroke_rect(0, 0, pw, ph, s(1).max(1), outer_border);

        // 1. Heading
        let head = self.req.kind.heading(&self.req.display_name);
        let head_el = text.elide_right(&head, pw - pad_x * 2, 16.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            pad_x,
            y + head_asc,
            pw - pad_x,
            &head_el,
            16.0,
            scale,
            FontRole::UiBold,
            fg,
        );
        y += head_lh;

        // 2. Retry notice
        if self.req.retry {
            y += s(10);
            surf.draw_text(
                text,
                pad_x,
                y + body_asc,
                pw - pad_x,
                i18n::tr("The password was not accepted. Enter it again."),
                12.5,
                scale,
                FontRole::UiRegular,
                err_col,
            );
            y += body_lh;
        }

        // Compute form label column width so User name & password labels align cleanly
        let user_lbl = format!("{}:", i18n::tr("User name"));
        let mut lbl_w = 0i32;
        if !self.req.username.is_empty() {
            lbl_w = lbl_w.max(text.measure_width(&user_lbl, 12.5, scale, FontRole::UiRegular));
        }
        for f in &self.fields {
            let l = format!("{}:", i18n::tr_dyn(&f.label));
            lbl_w = lbl_w.max(text.measure_width(&l, 12.5, scale, FontRole::UiRegular));
        }
        let field_x = pad_x + lbl_w + s(8);

        // 3. Optional User name row (VPN / 802.1X)
        if !self.req.username.is_empty() {
            y += s(10);
            surf.draw_text(
                text,
                pad_x,
                y + body_asc,
                field_x - s(4),
                &user_lbl,
                12.5,
                scale,
                FontRole::UiRegular,
                fg,
            );
            let u_el =
                text.elide_right(&self.req.username, pw - pad_x - field_x, 12.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                field_x,
                y + body_asc,
                pw - pad_x,
                &u_el,
                12.5,
                scale,
                FontRole::UiRegular,
                fg,
            );
            y += body_lh;
        }

        // 4. Password fields + eye buttons
        let eye_w = s(28);
        let inp_h = s(26);
        for idx in 0..self.fields.len() {
            y += s(10);
            let ltxt = format!("{}:", i18n::tr_dyn(&self.fields[idx].label));
            surf.draw_text(
                text,
                pad_x,
                y + (inp_h - body_lh) / 2 + body_asc,
                field_x - s(4),
                &ltxt,
                12.5,
                scale,
                FontRole::UiRegular,
                fg,
            );

            let eye_x = pw - pad_x - eye_w;
            let inp_w = (eye_x - s(4) - field_x).max(s(80));
            let inp_rect = PhysRect {
                x: field_x,
                y,
                w: inp_w,
                h: inp_h,
            };
            let eye_rect = PhysRect {
                x: eye_x,
                y,
                w: eye_w,
                h: inp_h,
            };

            let focused = idx == self.focused_field;
            surf.fill_rect(inp_rect.x, inp_rect.y, inp_rect.w, inp_rect.h, inp_bg);
            surf.stroke_rect(
                inp_rect.x,
                inp_rect.y,
                inp_rect.w,
                inp_rect.h,
                s(1).max(1),
                if focused { inp_focus } else { inp_bdr },
            );

            let tx = inp_rect.x + s(6);
            let ty = inp_rect.y + (inp_rect.h - body_lh) / 2 + body_asc;
            let tmax = inp_rect.x + inp_rect.w - s(6);
            let shown = if self.fields[idx].revealed {
                self.fields[idx].secret.as_str().to_string()
            } else {
                "●".repeat(self.fields[idx].secret.char_len().min(48))
            };
            if !shown.is_empty() {
                surf.draw_text(
                    text,
                    tx,
                    ty,
                    tmax,
                    &shown,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );
            }
            if focused {
                let before: String = shown.chars().take(self.fields[idx].cursor).collect();
                let cw = text.measure_width(&before, 12.5, scale, FontRole::UiRegular);
                let cx = (tx + cw).min(tmax - s(1));
                surf.fill_rect(cx, inp_rect.y + s(4), s(1).max(1), inp_rect.h - s(8), fg);
            }

            // Eye toggle button
            let eye_hov = self.hover_xy.is_some_and(|(hx, hy)| eye_rect.contains(hx, hy));
            if eye_hov || self.fields[idx].revealed {
                surf.fill_rect(
                    eye_rect.x,
                    eye_rect.y,
                    eye_rect.w,
                    eye_rect.h,
                    if light { (0xdd, 0xdd, 0xdd) } else { (0x36, 0x36, 0x36) },
                );
            }
            let esz = s(15);
            draw_eye_icon(
                surf,
                eye_rect.x + (eye_rect.w - esz) / 2,
                eye_rect.y + (eye_rect.h - esz) / 2,
                esz,
                fg,
                self.fields[idx].revealed,
            );

            self.fields[idx].input_rect = inp_rect;
            self.fields[idx].eye_rect = eye_rect;
            self.hits.push((inp_rect, ModalHit::Field(idx)));
            self.hits.push((eye_rect, ModalHit::Eye(idx)));
            y += inp_h;
        }

        // 5. Remember checkbox
        y += s(10);
        let can_save = self.req.can_save();
        let cb_sz = s(15);
        let cb_y = y + (s(20) - cb_sz) / 2;
        draw_checkbox(
            surf,
            (pad_x, cb_y),
            cb_sz,
            self.remember && can_save,
            can_save,
            accent,
            light,
        );
        let cb_lbl = i18n::tr("Remember it (kept in your keyring)");
        surf.draw_text(
            text,
            pad_x + cb_sz + s(8),
            y + (s(20) - body_lh) / 2 + body_asc,
            pw - pad_x,
            cb_lbl,
            12.5,
            scale,
            FontRole::UiRegular,
            if can_save { fg } else { dim },
        );
        let rem_rect = PhysRect {
            x: pad_x,
            y,
            w: (cb_sz + s(8) + text.measure_width(cb_lbl, 12.5, scale, FontRole::UiRegular))
                .min(pw - pad_x * 2),
            h: s(20),
        };
        self.remember_rect = rem_rect;
        if can_save {
            self.hits.push((rem_rect, ModalHit::Remember));
        }
        y += s(20);

        if !can_save {
            y += s(6);
            surf.draw_text(
                text,
                pad_x,
                y + body_asc,
                pw - pad_x,
                i18n::tr("This connection is set to ask every time."),
                12.5,
                scale,
                FontRole::UiRegular,
                dim,
            );
            y += body_lh;
        }

        if !self.error_msg.is_empty() {
            y += s(8);
            surf.draw_text(
                text,
                pad_x,
                y + body_asc,
                pw - pad_x,
                &self.error_msg,
                12.5,
                scale,
                FontRole::UiRegular,
                err_col,
            );
        }

        // 6. Bottom-right Connect (default with 2px accent border) + Cancel buttons
        let connect_lbl = i18n::tr("Connect");
        let cancel_lbl = i18n::tr("Cancel");
        let cw = text.measure_width(connect_lbl, 12.5, scale, FontRole::UiRegular);
        let xw = text.measure_width(cancel_lbl, 12.5, scale, FontRole::UiRegular);
        let con_w = (cw + s(24)).max(s(88));
        let can_w = (xw + s(24)).max(s(88));
        let btn_h = s(28);
        let btn_y = ph - s(14) - btn_h;
        let can_rect = PhysRect {
            x: pw - pad_x - can_w,
            y: btn_y,
            w: can_w,
            h: btn_h,
        };
        let con_rect = PhysRect {
            x: can_rect.x - s(8) - con_w,
            y: btn_y,
            w: con_w,
            h: btn_h,
        };

        let con_hov = self.hover_xy.is_some_and(|(hx, hy)| con_rect.contains(hx, hy));
        surf.fill_rect(
            con_rect.x,
            con_rect.y,
            con_rect.w,
            con_rect.h,
            if con_hov { btn_hov } else { btn_bg },
        );
        surf.stroke_rect(con_rect.x, con_rect.y, con_rect.w, con_rect.h, s(2).max(1), accent);
        surf.draw_text(
            text,
            con_rect.x + (con_rect.w - cw) / 2,
            con_rect.y + (con_rect.h - body_lh) / 2 + body_asc,
            con_rect.x + con_rect.w - s(4),
            connect_lbl,
            12.5,
            scale,
            FontRole::UiRegular,
            fg,
        );

        let can_hov = self.hover_xy.is_some_and(|(hx, hy)| can_rect.contains(hx, hy));
        surf.fill_rect(
            can_rect.x,
            can_rect.y,
            can_rect.w,
            can_rect.h,
            if can_hov { btn_hov } else { btn_bg },
        );
        surf.stroke_rect(
            can_rect.x,
            can_rect.y,
            can_rect.w,
            can_rect.h,
            s(1).max(1),
            if can_hov { accent } else { btn_bdr },
        );
        surf.draw_text(
            text,
            can_rect.x + (can_rect.w - xw) / 2,
            can_rect.y + (can_rect.h - body_lh) / 2 + body_asc,
            can_rect.x + can_rect.w - s(4),
            cancel_lbl,
            12.5,
            scale,
            FontRole::UiRegular,
            fg,
        );

        self.connect_rect = con_rect;
        self.cancel_rect = can_rect;
        self.hits.push((con_rect, ModalHit::Connect));
        self.hits.push((can_rect, ModalHit::Cancel));
    }

    pub fn cursor_at(&self, px: i32, py: i32) -> CursorKind {
        for &(r, hit) in &self.hits {
            if r.contains(px, py) {
                return match hit {
                    ModalHit::Field(_) => CursorKind::Text,
                    _ => CursorKind::Pointer,
                };
            }
        }
        CursorKind::Arrow
    }

    fn try_submit(&mut self) -> ModalOutcome {
        if self.fields.iter().any(|f| f.secret.is_empty()) {
            self.error_msg = "Enter the password to connect, or Cancel.".into();
            return ModalOutcome::Repaint;
        }
        self.error_msg.clear();
        ModalOutcome::Submit
    }

    pub fn handle_click(&mut self, px: i32, py: i32) -> ModalOutcome {
        let hit = self
            .hits
            .iter()
            .find(|(r, _)| r.contains(px, py))
            .map(|(_, h)| *h);
        match hit {
            Some(ModalHit::Field(idx)) => {
                self.focused_field = idx;
                ModalOutcome::Repaint
            }
            Some(ModalHit::Eye(idx)) => {
                if let Some(f) = self.fields.get_mut(idx) {
                    f.revealed = !f.revealed;
                }
                ModalOutcome::Repaint
            }
            Some(ModalHit::Remember) => {
                if self.req.can_save() {
                    self.remember = !self.remember;
                }
                ModalOutcome::Repaint
            }
            Some(ModalHit::Connect) => self.try_submit(),
            Some(ModalHit::Cancel) => ModalOutcome::Cancel,
            None => ModalOutcome::None,
        }
    }

    #[cfg(test)]
    pub fn handle_key(&mut self, keysym: u32, ctrl: bool) -> ModalOutcome {
        self.handle_key_text(keysym, keysym, ctrl)
    }

    /// Key handler with the layout-aware keysym (`keysym`, active XKB group) and its
    /// first-layout twin (`latin_keysym`). Wi-Fi keys (PSK / WEP / LEAP) are ASCII-only, so
    /// they always take the Latin twin; VPN / 802.1X / mobile passwords accept any printable
    /// character of the active layout (Ukrainian included). Ctrl shortcuts use the Latin twin.
    pub fn handle_key_text(&mut self, keysym: u32, latin_keysym: u32, ctrl: bool) -> ModalOutcome {
        let ascii_only = self
            .fields
            .get(self.focused_field)
            .is_some_and(|f| field_is_ascii_only(&f.key));
        let keysym = if ctrl || ascii_only || keysym == 0 {
            latin_keysym
        } else {
            keysym
        };
        if keysym == XK_ESCAPE {
            return ModalOutcome::Cancel;
        }
        if keysym == XK_RETURN {
            return self.try_submit();
        }
        if keysym == XK_TAB && !self.fields.is_empty() {
            self.focused_field = (self.focused_field + 1) % self.fields.len();
            return ModalOutcome::Repaint;
        }
        let Some(f) = self.fields.get_mut(self.focused_field) else {
            return ModalOutcome::None;
        };
        if ctrl && (keysym == b'u' as u32 || keysym == b'U' as u32) {
            f.secret.clear();
            f.cursor = 0;
            return ModalOutcome::Repaint;
        }
        if keysym == XK_BACKSPACE {
            if f.cursor > 0 {
                f.cursor -= 1;
                f.secret.remove_char_at(f.cursor);
                return ModalOutcome::Repaint;
            }
            return ModalOutcome::None;
        }
        if keysym == XK_DELETE {
            if f.cursor < f.secret.char_len() {
                f.secret.remove_char_at(f.cursor);
                return ModalOutcome::Repaint;
            }
            return ModalOutcome::None;
        }
        if keysym == XK_LEFT {
            f.cursor = f.cursor.saturating_sub(1);
            return ModalOutcome::Repaint;
        }
        if keysym == XK_RIGHT {
            f.cursor = (f.cursor + 1).min(f.secret.char_len());
            return ModalOutcome::Repaint;
        }
        if keysym == XK_HOME {
            f.cursor = 0;
            return ModalOutcome::Repaint;
        }
        if keysym == XK_END {
            f.cursor = f.secret.char_len();
            return ModalOutcome::Repaint;
        }
        if !ctrl && f.secret.char_len() < 128 {
            let ch = if keysym == XK_SPACE || (0x21..=0x7e).contains(&keysym) {
                char::from_u32(keysym)
            } else if field_is_ascii_only(&f.key) {
                None
            } else {
                xkb::keysym_to_char(keysym).filter(|c| !c.is_control())
            };
            if let Some(ch) = ch {
                f.secret.insert_char_at(f.cursor, ch);
                f.cursor += 1;
                self.error_msg.clear();
                return ModalOutcome::Repaint;
            }
        }
        ModalOutcome::None
    }

    pub fn state_json(&self, win_x: i32, win_y: i32) -> Value {
        // NEVER include secret plaintext! Only lengths and rects.
        json!({
            "connection": self.req.id,
            "setting": self.req.setting_name,
            "retry": self.req.retry,
            "remember": self.remember,
            "can_save": self.req.can_save(),
            "field_lens": self.fields.iter().map(|f| f.secret.char_len()).collect::<Vec<_>>(),
            "revealed": self.fields.iter().map(|f| f.revealed).collect::<Vec<_>>(),
            "first_input_rect": self.fields.first().map(|f| f.input_rect.to_json(win_x, win_y)),
            "first_eye_rect": self.fields.first().map(|f| f.eye_rect.to_json(win_x, win_y)),
            "remember_rect": self.remember_rect.to_json(win_x, win_y),
            "connect_rect": self.connect_rect.to_json(win_x, win_y),
            "cancel_rect": self.cancel_rect.to_json(win_x, win_y),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Legacy X11 Cyrillic keysyms: "п" = 0x6d0, "і" = 0x6a6, Ukrainian "г" (Latin twin `u`) = 0x6c7
    const KS_PE: u32 = 0x6d0;
    const KS_UKR_I: u32 = 0x6a6;
    const KS_GHE: u32 = 0x6c7;

    #[test]
    fn test_vpn_password_accepts_ukrainian_layout() {
        let mut mv = SecretModalView::new(SecretReq::mock_vpn("Office VPN", "user", false));
        assert_eq!(mv.handle_key_text(KS_PE, b'g' as u32, false), ModalOutcome::Repaint);
        assert_eq!(mv.handle_key_text(KS_UKR_I, b's' as u32, false), ModalOutcome::Repaint);
        assert_eq!(mv.fields[0].secret.as_str(), "пі");
        assert_eq!(mv.fields[0].cursor, 2);
    }

    #[test]
    fn test_wifi_key_always_types_latin_twin() {
        let mut mv = SecretModalView::new(SecretReq::mock_wifi("HomeNet", false));
        assert_eq!(mv.handle_key_text(KS_PE, b'g' as u32, false), ModalOutcome::Repaint);
        assert_eq!(mv.handle_key_text(KS_UKR_I, b's' as u32, false), ModalOutcome::Repaint);
        assert_eq!(mv.fields[0].secret.as_str(), "gs");
    }

    #[test]
    fn test_ctrl_shortcut_works_on_ukrainian_layout() {
        let mut mv = SecretModalView::new(SecretReq::mock_vpn("Office VPN", "user", false));
        mv.handle_key_text(KS_PE, b'g' as u32, false);
        // Ctrl+U on the Ukrainian layout produces "г"; the Latin twin `u` must still clear.
        assert_eq!(mv.handle_key_text(KS_GHE, b'u' as u32, true), ModalOutcome::Repaint);
        assert!(mv.fields[0].secret.is_empty());
    }

    #[test]
    fn test_unknown_and_control_keysyms_are_ignored() {
        let mut mv = SecretModalView::new(SecretReq::mock_vpn("Office VPN", "user", false));
        // Unmapped key (0), function key F1, a stray control code: nothing typed, no panic.
        for ks in [0u32, 0xffbe, 0x0000_001b, 0x1000_0007] {
            assert_eq!(mv.handle_key_text(ks, 0, false), ModalOutcome::None);
        }
        assert!(mv.fields[0].secret.is_empty());
        // Length cap: 128 characters
        for _ in 0..200 {
            mv.handle_key_text(b'a' as u32, b'a' as u32, false);
        }
        assert_eq!(mv.fields[0].secret.char_len(), 128);
    }
}
