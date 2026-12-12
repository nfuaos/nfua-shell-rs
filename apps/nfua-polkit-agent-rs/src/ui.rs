//! 1:1 pixel-perfect & behavior-perfect NFUA Polkit Authentication Dialog renderer and state machine.
//!
//! Mirrors `nfua_polkit_agent/ui/dialog.py`, `look.py`, and `shield.py` at 100%–200% HiDPI.

use std::collections::HashMap;
use std::path::Path;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{json, Value};

use crate::classify::{self, ResolvedIdentity};
use crate::icons;
use crate::local_tr;
use crate::secret::{wipe_slice, SecretBuf, ZeroizedString};

pub const DIALOG_LOGICAL_W: i32 = 420;

/// Longest polkit message / detail value the dialog lays out (chars). Longer text is cut with an
/// ellipsis so a hostile or broken caller can never stall the character-by-character wrapper.
pub const MAX_TEXT_CHARS: usize = 600;
/// Most detail rows shown in the expander.
pub const MAX_DETAIL_ROWS: usize = 32;

/// Caret blink half-period.
pub const CARET_BLINK: std::time::Duration = std::time::Duration::from_millis(530);

/// Keyboard commands for the identity drop-down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityKey {
    Toggle,
    Prev,
    Next,
}

/// Cut `text` to at most `max_chars` characters, ending with `…` when it was cut.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        None => text.to_string(),
        Some(_) => {
            let keep = max_chars.saturating_sub(1);
            let end = text.char_indices().nth(keep).map(|(i, _)| i).unwrap_or(text.len());
            format!("{}…", &text[..end])
        }
    }
}

/// True for Unicode directional/invisible formatting characters that can spoof text order.
pub fn is_bidi_or_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{FEFF}'
    )
}

/// Escape control, ANSI, and bidi/RLO characters visibly so hostile text cannot spoof layout or
/// directionality. Returns `(sanitized, was_escaped)`.
pub fn sanitize_display(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;
    for ch in text.chars() {
        if ch == '\n' {
            out.push_str("\\n");
            escaped = true;
        } else if ch == '\r' {
            out.push_str("\\r");
            escaped = true;
        } else if ch == '\t' {
            out.push_str("\\t");
            escaped = true;
        } else if ch == '\0' {
            out.push_str("\\0");
            escaped = true;
        } else if ch == '\x1b' {
            out.push_str("\\x1b");
            escaped = true;
        } else if ch.is_control() {
            let code = ch as u32;
            if code <= 0xff {
                out.push_str(&format!("\\x{code:02X}"));
            } else {
                out.push_str(&format!("\\u{{{:04X}}}", code));
            }
            escaped = true;
        } else if is_bidi_or_format(ch) {
            out.push_str(&format!("\\u{{{:04X}}}", ch as u32));
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    (out, escaped)
}

/// Truncate `text` to fit `max_chars` using `<head> [N chars hidden] <tail>` so hidden content
/// is always explicitly accounted for.
pub fn truncate_with_hidden(text: &str, max_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max_chars {
        return (text.to_string(), false);
    }
    let max_marker_len = format!(" [{total} chars hidden] ").chars().count();
    if max_chars <= max_marker_len + 2 {
        return (truncate_chars(text, max_chars), true);
    }
    let avail = max_chars - max_marker_len;
    let head_len = (avail * 2) / 3;
    let tail_len = avail - head_len;
    let hidden = total.saturating_sub(head_len + tail_len);
    let head_end = text
        .char_indices()
        .nth(head_len)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    let tail_start = text
        .char_indices()
        .nth(total.saturating_sub(tail_len))
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    (
        format!("{} [{hidden} chars hidden] {}", &text[..head_end], &text[tail_start..]),
        true,
    )
}

/// Sanitize control/bidi characters and bound length with `<head> [N chars hidden] <tail>`.
/// Returns `(display_text, was_shortened, was_escaped)`.
pub fn sanitize_and_bound(text: &str, max_chars: usize) -> (String, bool, bool) {
    let raw_chars = text.chars().count();
    let raw_has_ctrl = text.chars().any(|c| c.is_control() || is_bidi_or_format(c));
    if raw_chars > max_chars.saturating_mul(2).max(256) {
        let keep_side = max_chars.max(64);
        let head_end = text
            .char_indices()
            .nth(keep_side)
            .map(|(i, _)| i)
            .unwrap_or(text.len());
        let tail_start = text
            .char_indices()
            .nth(raw_chars.saturating_sub(keep_side))
            .map(|(i, _)| i)
            .unwrap_or(text.len());
        let (head_san, head_esc) = sanitize_display(&text[..head_end]);
        let (tail_san, tail_esc) = sanitize_display(&text[tail_start..]);
        let omitted_mid = raw_chars.saturating_sub(keep_side * 2);
        let head_san_chars = head_san.chars().count();
        let tail_san_chars = tail_san.chars().count();
        let max_marker_len = format!(" [{raw_chars} chars hidden] ").chars().count();
        if max_chars <= max_marker_len + 2 {
            return (
                truncate_chars(&head_san, max_chars),
                true,
                raw_has_ctrl || head_esc || tail_esc,
            );
        }
        let avail = max_chars - max_marker_len;
        let keep_h = (avail * 2 / 3).min(head_san_chars);
        let keep_t = (avail - keep_h).min(tail_san_chars);
        let dropped_h = head_san_chars.saturating_sub(keep_h);
        let dropped_t = tail_san_chars.saturating_sub(keep_t);
        let total_hidden = omitted_mid + dropped_h + dropped_t;
        let h_end = head_san
            .char_indices()
            .nth(keep_h)
            .map(|(i, _)| i)
            .unwrap_or(head_san.len());
        let t_start = tail_san
            .char_indices()
            .nth(tail_san_chars.saturating_sub(keep_t))
            .map(|(i, _)| i)
            .unwrap_or(tail_san.len());
        return (
            format!(
                "{} [{total_hidden} chars hidden] {}",
                &head_san[..h_end],
                &tail_san[t_start..]
            ),
            true,
            raw_has_ctrl || head_esc || tail_esc,
        );
    }
    let (san, esc) = sanitize_display(text);
    let (bounded, short) = truncate_with_hidden(&san, max_chars);
    (bounded, short, esc || raw_has_ctrl)
}

/// Keep at most [`MAX_DETAIL_ROWS`] * 2 detail entries (lowest keys first, so the result does
/// not depend on hash order) with keys and values sanitized and bounded.
fn bound_details(details: HashMap<String, String>) -> (HashMap<String, String>, bool) {
    let mut flagged = details.len() > MAX_DETAIL_ROWS * 2;
    let mut entries: Vec<(String, String)> = details.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let map = entries
        .into_iter()
        .take(MAX_DETAIL_ROWS * 2)
        .map(|(k, v)| {
            let (ks, k_short, k_esc) = sanitize_and_bound(&k, 128);
            let (vs, v_short, v_esc) = sanitize_and_bound(&v, MAX_TEXT_CHARS);
            if k_short || k_esc || v_short || v_esc {
                flagged = true;
            }
            (ks, vs)
        })
        .collect();
    (map, flagged)
}

/// Card line for a command a root caller vouched for (see `classify::root_caller_vouches`).
pub fn verified_command_line_label(cmd: &str) -> String {
    format!("{} {cmd}", i18n::tr("Command:"))
}

/// Card line for a command taken from the request details, marked as not verified.
pub fn command_line_label(cmd: &str) -> String {
    format!(
        "{} {cmd} ({})",
        i18n::tr("Command:"),
        i18n::tr("could not be verified")
    )
}

/// Caret slot (0..=`max_visible`) inside a masked field showing at most `max_visible` dots for a
/// secret of `count` chars with the cursor at `cursor`: the dots show the tail of the secret,
/// so moving left from the end walks the caret left instead of pinning it at the right edge.
pub fn masked_caret_slot(count: usize, cursor: usize, max_visible: usize) -> usize {
    let cursor = cursor.min(count);
    let hidden = count.saturating_sub(max_visible);
    cursor.saturating_sub(hidden).min(max_visible)
}

/// Height of the password row and the footer buttons.
const CONTROL_H: f32 = 32.0;
/// Corner radius of every field and button.
const CONTROL_R: f32 = 4.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        self.w > 0 && self.h > 0 && px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub fn center(self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub window: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card_line: (u8, u8, u8),
    pub details_bg: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub text_faint: (u8, u8, u8),
    pub text_disabled: (u8, u8, u8),
    pub link: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_text_bg: (u8, u8, u8),
    pub accent_text: (u8, u8, u8),
    pub accent_hover: (u8, u8, u8),
    pub accent_pressed: (u8, u8, u8),
    pub banner: (u8, u8, u8),
    pub banner_warn: (u8, u8, u8),
    pub banner_warn_border: (u8, u8, u8),
    pub banner_warn_sub: (u8, u8, u8),
    pub banner_ink: (u8, u8, u8),
    pub banner_sub: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_text: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub field_border_hover: (u8, u8, u8),
    pub field_border_focus: (u8, u8, u8),
    pub pill_bg: (u8, u8, u8),
    pub pill_hover: (u8, u8, u8),
    pub pill_border: (u8, u8, u8),
    pub button: (u8, u8, u8),
    pub button_hover_dialog: (u8, u8, u8),
    pub button_border: (u8, u8, u8),
    pub button_border_hover: (u8, u8, u8),
    pub button_border_disabled: (u8, u8, u8),
    pub pressed: (u8, u8, u8),
    pub caps_bg: (u8, u8, u8),
    pub caps_border: (u8, u8, u8),
    pub caps_text: (u8, u8, u8),
    pub err_bg: (u8, u8, u8),
    pub err_border: (u8, u8, u8),
    pub err_text: (u8, u8, u8),
    pub list_bg: (u8, u8, u8),
    pub list_border: (u8, u8, u8),
    pub hover_list: (u8, u8, u8),
}

fn hex(s: &str) -> (u8, u8, u8) {
    theme::hex_to_rgb(s).unwrap_or((0, 0, 0))
}

impl Palette {
    pub fn resolve(mode: ThemeMode, accent_hex: &str) -> Self {
        let light = mode == ThemeMode::Light;
        let norm_accent = theme::parse_hex(accent_hex)
            .unwrap_or_else(|| theme::DEFAULT_ACCENT.to_string());
        let is_default = norm_accent == "#0078d7";

        let window_bg = if light { hex("#f0f0f0") } else { hex("#202020") };
        let card_bg = if light { hex("#ffffff") } else { hex("#262626") };
        let accent = theme::ensure_visible_on_bg(hex(&norm_accent), window_bg, 3.0);
        let accent_hover = if is_default {
            hex("#1a8ae6")
        } else {
            hex(&theme::mix_hex(&norm_accent, "#ffffff", 0.14))
        };
        let accent_pressed = if is_default {
            hex("#005a9e")
        } else {
            hex(&theme::mix_hex(&norm_accent, "#000000", 0.22))
        };
        let accent_text_bg_hex = if is_default {
            if light {
                "#0067c0".to_string()
            } else {
                "#0078d7".to_string()
            }
        } else if light && theme::wcag_contrast(&norm_accent, "#ffffff") < 4.5 {
            theme::mix_hex(&norm_accent, "#000000", 0.18)
        } else {
            norm_accent.clone()
        };
        let accent_text_bg = theme::ensure_visible_on_bg(hex(&accent_text_bg_hex), window_bg, 3.0);
        let accent_text = theme::contrast_ink(accent_text_bg);
        // The header continues the window's title bar.
        let banner = if light { hex("#ffffff") } else { hex("#000000") };
        let banner_ink = theme::contrast_ink(banner);
        let banner_sub = if light { hex("#575757") } else { hex("#a6a6a6") };

        if light {
            Self {
                window: hex("#f0f0f0"),
                card: hex("#ffffff"),
                card_line: hex("#d6d6d6"),
                details_bg: hex("#f7f7f7"),
                text: hex("#000000"),
                text_dim: hex("#575757"),
                text_faint: hex("#838383"),
                text_disabled: hex("#6d6d6d"),
                link: theme::ensure_visible_on_bg(
                    if is_default { hex("#0066cc") } else { accent_text_bg },
                    card_bg,
                    4.5,
                ),
                accent,
                accent_text_bg,
                accent_text,
                accent_hover,
                accent_pressed,
                banner,
                banner_warn: hex("#b45309"),
                banner_warn_border: hex("#92400e"),
                banner_warn_sub: hex("#fef3c7"),
                banner_ink,
                banner_sub,
                field: hex("#ffffff"),
                field_text: hex("#000000"),
                field_border: hex("#7a7a7a"),
                field_border_hover: hex("#171717"),
                field_border_focus: accent,
                pill_bg: hex("#ebebeb"),
                pill_hover: hex("#dedede"),
                pill_border: hex("#bdbdbd"),
                button: hex("#e1e1e1"),
                button_hover_dialog: hex("#e5f1fb"),
                button_border: hex("#adadad"),
                button_border_hover: accent,
                button_border_disabled: hex("#bfbfbf"),
                pressed: hex("#cce4f7"),
                caps_bg: hex("#fffbeb"),
                caps_border: hex("#d97706"),
                caps_text: hex("#92400e"),
                err_bg: hex("#fef2f2"),
                err_border: hex("#dc2626"),
                err_text: hex("#991b1b"),
                list_bg: hex("#ffffff"),
                list_border: hex("#646464"),
                hover_list: hex("#e5f3ff"),
            }
        } else {
            Self {
                window: hex("#202020"),
                card: hex("#262626"),
                card_line: hex("#3d3d3d"),
                details_bg: hex("#1c1c1c"),
                text: hex("#ffffff"),
                text_dim: hex("#a6a6a6"),
                text_faint: hex("#7a7a7a"),
                text_disabled: hex("#6d6d6d"),
                link: theme::ensure_visible_on_bg(
                    if is_default { hex("#4cc2ff") } else { accent_hover },
                    card_bg,
                    4.5,
                ),
                accent,
                accent_text_bg,
                accent_text,
                accent_hover,
                accent_pressed,
                banner,
                banner_warn: hex("#b45309"),
                banner_warn_border: hex("#d97706"),
                banner_warn_sub: hex("#fef3c7"),
                banner_ink,
                banner_sub,
                field: hex("#191919"),
                field_text: hex("#ffffff"),
                field_border: hex("#9b9b9b"),
                field_border_hover: hex("#d6d6d6"),
                field_border_focus: accent,
                pill_bg: hex("#333333"),
                pill_hover: hex("#424242"),
                pill_border: hex("#575757"),
                button: hex("#333333"),
                button_hover_dialog: hex("#454545"),
                button_border: hex("#575757"),
                button_border_hover: hex("#9b9b9b"),
                button_border_disabled: hex("#555555"),
                pressed: hex("#666666"),
                caps_bg: hex("#3f2e0e"),
                caps_border: hex("#d97706"),
                caps_text: hex("#fcd34d"),
                err_bg: hex("#47191d"),
                err_border: hex("#dc2626"),
                err_text: hex("#fca5a5"),
                list_bg: hex("#2b2b2b"),
                list_border: hex("#767676"),
                hover_list: hex("#4d4d4d"),
            }
        }
    }
}

impl Palette {
    /// With the modern window frames, take the header colours from the same tokens as the title bar.
    pub fn match_frame(mut self, mode: ThemeMode) -> Self {
        if theme::ui_style() == theme::UiStyle::Modern && theme::current_theme().apps_mode == mode {
            let t = ModernTokens::current(ThemeTarget::Apps);
            self.banner = t.sidebar;
            self.banner_ink = t.text;
            self.banner_sub = theme::ensure_visible_on_bg(t.muted, t.sidebar, 4.5);
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    None,
    DetailsToggle,
    IdentityCombo,
    IdentityOption(usize),
    PasswordField,
    EyeToggle,
    KbdPill,
    CancelBtn,
    ApproveBtn,
}

#[derive(Debug, Clone, Default)]
pub struct DialogLayout {
    pub width_px: u32,
    pub height_px: u32,
    pub banner: Rect,
    pub card: Rect,
    pub details_btn: Rect,
    pub details_pane: Rect,
    pub identity_combo: Rect,
    pub dropdown_popup: Rect,
    pub dropdown_rows: Vec<Rect>,
    pub password_field: Rect,
    pub eye_btn: Rect,
    pub kbd_pill: Rect,
    pub caps_badge: Rect,
    pub error_banner: Rect,
    pub info_banner: Rect,
    pub cancel_btn: Rect,
    pub approve_btn: Rect,

    // Pre-wrapped lines & measured detail columns so layout and paint match 100%
    pub msg_lines: Vec<String>,
    pub polkit_msg_lines: Vec<String>,
    pub requester_lines: Vec<String>,
    pub command_lines: Vec<String>,
    pub detail_key_col_w: i32,
    pub detail_wrapped: Vec<(String, Vec<String>)>,
    pub error_lines: Vec<String>,
    pub info_lines: Vec<String>,
    pub app_badge_y: i32,
    pub msg_y: i32,
    pub polkit_msg_y: i32,
    pub requester_y: i32,
    pub command_y: i32,
    pub rule_y: i32,
    pub identity_row_y: i32,
    pub identity_row_h: i32,
    pub prompt_label_y: i32,
}

impl DialogLayout {
    pub fn hit_test(&self, x: i32, y: i32, dropdown_open: bool) -> HitTarget {
        if dropdown_open && self.dropdown_popup.contains(x, y) {
            for (idx, r) in self.dropdown_rows.iter().enumerate() {
                if r.contains(x, y) {
                    return HitTarget::IdentityOption(idx);
                }
            }
            return HitTarget::IdentityCombo;
        }
        if self.identity_combo.contains(x, y) {
            return HitTarget::IdentityCombo;
        }
        if self.details_btn.contains(x, y) {
            return HitTarget::DetailsToggle;
        }
        if self.password_field.contains(x, y) {
            return HitTarget::PasswordField;
        }
        if self.eye_btn.contains(x, y) {
            return HitTarget::EyeToggle;
        }
        if self.kbd_pill.contains(x, y) {
            return HitTarget::KbdPill;
        }
        if self.cancel_btn.contains(x, y) {
            return HitTarget::CancelBtn;
        }
        if self.approve_btn.contains(x, y) {
            return HitTarget::ApproveBtn;
        }
        HitTarget::None
    }

    pub fn cursor_for(&self, hit: HitTarget, busy: bool) -> CursorKind {
        match hit {
            HitTarget::PasswordField if !busy => CursorKind::Text,
            HitTarget::DetailsToggle
            | HitTarget::IdentityCombo
            | HitTarget::IdentityOption(_)
            | HitTarget::EyeToggle
            | HitTarget::KbdPill
            | HitTarget::CancelBtn
            | HitTarget::ApproveBtn => {
                if busy && !matches!(hit, HitTarget::CancelBtn | HitTarget::DetailsToggle | HitTarget::KbdPill) {
                    CursorKind::Arrow
                } else {
                    CursorKind::Pointer
                }
            }
            _ => CursorKind::Arrow,
        }
    }
}

/// Interactive state of one active Polkit authentication dialog.
pub struct DialogState {
    pub action_id: String,
    pub destructive: bool,
    pub amber_warning: bool,
    pub demo: bool,
    pub app_badge: String,
    pub primary_msg: String,
    pub secondary_msg: Option<String>,
    pub requester_line: Option<String>,
    pub command_line_label: Option<String>,
    pub identities: Vec<ResolvedIdentity>,
    pub selected_identity: usize,
    pub detail_rows: Vec<(String, String)>,
    pub details_open: bool,
    pub dropdown_open: bool,

    pub prompt_label: String,
    pub echo_on: bool,
    pub revealed: bool,
    pub secret: SecretBuf,
    pub cursor_pos: usize,
    pub select_all: bool,
    pub has_x_focus: bool,
    pub kbd_grabbed: bool,
    pub input_focused: bool,
    pub caret_visible: bool,
    pub caret_blink_at: std::time::Instant,

    /// Typing needs our own keyboard grab (a real session): focus alone is not enough.
    pub grab_required: bool,

    pub busy: bool,
    pub awaiting_pam_prompt: bool,
    pub kbd_label: String,
    pub caps_on: bool,
    pub error_text: String,
    pub info_text: String,

    pub hover: HitTarget,
    pub pressed: HitTarget,
    pub layout: DialogLayout,
}

impl DialogState {
    pub fn new(
        action_id: String,
        raw_message: String,
        details: HashMap<String, String>,
        raw_identities: &[classify::RawIdentity],
        demo: bool,
    ) -> Self {
        let mut amber_warning = false;
        let (action_id, aid_short, aid_esc) = sanitize_and_bound(&action_id, 256);
        amber_warning |= aid_short || aid_esc;
        let (raw_message, msg_short, msg_esc) = sanitize_and_bound(&raw_message, MAX_TEXT_CHARS);
        amber_warning |= msg_short || msg_esc;

        // Resolve requester and classification from original details before bounding display strings.
        let destructive = classify::is_destructive(&action_id, &raw_message, &details);
        let mut requester = classify::resolve_requester(&details, Path::new("/proc"));
        if demo {
            // A preview answers no real request: there is no requester to vouch for.
            requester.unverified = false;
        }
        if requester.unverified {
            amber_warning = true;
        }
        let (app_badge_name, app_badge_warn) =
            classify::friendly_app_name_checked(&action_id, &details);
        amber_warning |= app_badge_warn;
        let app_badge_raw = app_badge_name.to_uppercase();
        let (app_badge, b_short, b_esc) = sanitize_and_bound(&app_badge_raw, 128);
        amber_warning |= b_short || b_esc;

        let (bounded_details, det_flagged) = bound_details(details);
        amber_warning |= det_flagged;

        let identities = classify::resolve_identities(raw_identities);
        let (primary_raw, secondary_raw) =
            classify::primary_and_secondary_message(&raw_message, &bounded_details);
        let (primary_msg, p_short, p_esc) = sanitize_and_bound(&primary_raw, MAX_TEXT_CHARS);
        amber_warning |= p_short || p_esc;
        let secondary_msg = secondary_raw.map(|s| {
            let (out, ss, se) = sanitize_and_bound(&s, MAX_TEXT_CHARS);
            amber_warning |= ss || se;
            out
        });

        let requester_line = classify::requester_card_line(&action_id, &requester).map(|rl| {
            let (out, rs, re) = sanitize_and_bound(&rl, MAX_TEXT_CHARS);
            amber_warning |= rs || re;
            out
        });
        let command_line_label = if requester.command_line.is_empty() {
            None
        } else {
            // The command text comes from the details: bounded first, so a
            // "could not be verified" note can never be cut off.
            let room = MAX_TEXT_CHARS.saturating_sub(command_line_label("").chars().count());
            let (cmd, cs, ce) = sanitize_and_bound(&requester.command_line, room);
            amber_warning |= cs || ce;
            Some(if requester.command_verified {
                verified_command_line_label(&cmd)
            } else {
                command_line_label(&cmd)
            })
        };
        let (mut detail_rows, rejected_rows) =
            classify::format_details(&action_id, &bounded_details, &requester);
        amber_warning |= rejected_rows;
        detail_rows.truncate(MAX_DETAIL_ROWS);
        let detail_rows = detail_rows
            .into_iter()
            .map(|(k, v)| {
                let (ks, k_s, k_e) = sanitize_and_bound(&k, 128);
                let (vs, v_s, v_e) = sanitize_and_bound(&v, MAX_TEXT_CHARS);
                amber_warning |= k_s || k_e || v_s || v_e;
                (ks, vs)
            })
            .collect();

        Self {
            action_id,
            destructive,
            amber_warning,
            demo,
            app_badge,
            primary_msg,
            secondary_msg,
            requester_line,
            command_line_label,
            identities,
            selected_identity: 0,
            detail_rows,
            details_open: false,
            dropdown_open: false,
            prompt_label: i18n::tr("Password:").into(),
            echo_on: false,
            revealed: false,
            secret: SecretBuf::new(),
            cursor_pos: 0,
            select_all: false,
            has_x_focus: false,
            kbd_grabbed: false,
            input_focused: false,
            caret_visible: true,
            caret_blink_at: std::time::Instant::now(),
            grab_required: false,
            busy: false,
            awaiting_pam_prompt: false,
            kbd_label: "EN".into(),
            caps_on: false,
            error_text: String::new(),
            info_text: String::new(),
            hover: HitTarget::None,
            pressed: HitTarget::None,
            layout: DialogLayout::default(),
        }
    }

    pub fn sync_focus(&mut self) {
        self.input_focused = self.kbd_grabbed || (!self.grab_required && self.has_x_focus);
    }

    /// True while typing is off because another program holds the keyboard.
    pub fn keyboard_hint_visible(&self) -> bool {
        self.grab_required && !self.kbd_grabbed
    }

    /// Text of the info line: the keyboard note (while it applies) above the current info.
    pub fn info_display(&self) -> String {
        if !self.keyboard_hint_visible() {
            return self.info_text.clone();
        }
        let hint = local_tr::tr(local_tr::KEYBOARD_BUSY);
        if self.info_text.is_empty() {
            hint.to_string()
        } else {
            format!("{hint}\n{}", self.info_text)
        }
    }

    pub fn active_identity(&self) -> Option<&ResolvedIdentity> {
        self.identities
            .get(self.selected_identity)
            .or_else(|| self.identities.first())
    }

    pub fn clear_secret(&mut self) {
        self.secret.clear();
        self.cursor_pos = 0;
        self.select_all = false;
    }

    pub fn insert_text(&mut self, text: &str) {
        if self.busy {
            return;
        }
        let filtered: ZeroizedString = text
            .chars()
            .filter(|&c| c != '\n' && c != '\r' && c != '\0' && !c.is_control())
            .collect();
        if filtered.is_empty() {
            return;
        }
        if self.select_all {
            self.secret.clear();
            self.cursor_pos = 0;
            self.select_all = false;
        }
        self.cursor_pos = self.secret.insert_str_at_char(self.cursor_pos, &filtered);
        if !self.error_text.is_empty() && !self.busy {
            self.error_text.clear();
        }
    }

    pub fn backspace(&mut self) {
        if self.busy {
            return;
        }
        if self.select_all {
            self.clear_secret();
        } else if self.cursor_pos > 0 {
            self.cursor_pos = self
                .secret
                .remove_char_range(self.cursor_pos - 1, self.cursor_pos);
        }
        if !self.error_text.is_empty() && !self.busy {
            self.error_text.clear();
        }
    }

    pub fn delete_forward(&mut self) {
        if self.busy {
            return;
        }
        if self.select_all {
            self.clear_secret();
        } else if self.cursor_pos < self.secret.char_count() {
            self.cursor_pos = self
                .secret
                .remove_char_range(self.cursor_pos, self.cursor_pos + 1);
        }
        if !self.error_text.is_empty() && !self.busy {
            self.error_text.clear();
        }
    }

    pub fn reset_caret_blink(&mut self) {
        self.caret_visible = true;
        self.caret_blink_at = std::time::Instant::now();
    }

    pub fn tick_caret_blink(&mut self) -> bool {
        if !self.input_focused || self.busy {
            if self.caret_visible {
                self.caret_visible = false;
                return true;
            }
            return false;
        }
        if self.caret_blink_at.elapsed() >= CARET_BLINK {
            self.caret_blink_at = std::time::Instant::now();
            self.caret_visible = !self.caret_visible;
            return true;
        }
        false
    }

    pub fn move_left(&mut self) {
        self.select_all = false;
        self.cursor_pos = self.cursor_pos.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.select_all = false;
        self.cursor_pos = (self.cursor_pos + 1).min(self.secret.char_count());
    }

    pub fn move_home(&mut self) {
        self.select_all = false;
        self.cursor_pos = 0;
    }

    pub fn move_end(&mut self) {
        self.select_all = false;
        self.cursor_pos = self.secret.char_count();
    }

    pub fn select_all_input(&mut self) {
        if !self.secret.is_empty() {
            self.select_all = true;
            self.cursor_pos = self.secret.char_count();
        }
    }

    /// Switch the account to authenticate as. A different account drops the typed secret (it was
    /// meant for the previous account and must never be submitted for another one, e.g. root)
    /// and the previous account's error. Returns `true` if the selection changed.
    ///
    /// A follow-up PAM prompt (one-time code, new password, ...) belongs to the conversation of
    /// the previous account: it is dropped here, and the caller must end that conversation
    /// before anything typed can be submitted (see `ActiveDialog::sync_helper_identity`).
    pub fn select_identity(&mut self, idx: usize) -> bool {
        if self.busy || idx >= self.identities.len() || idx == self.selected_identity {
            return false;
        }
        self.selected_identity = idx;
        self.clear_secret();
        self.error_text.clear();
        if self.awaiting_pam_prompt {
            self.awaiting_pam_prompt = false;
            self.prompt_label = i18n::tr("Password:").into();
            self.echo_on = false;
            self.revealed = false;
            self.info_text.clear();
        }
        true
    }

    /// Keyboard control of the identity drop-down (see [`IdentityKey`]). Returns `true` when
    /// anything visible changed. A different account still goes through
    /// [`Self::select_identity`], so the typed secret is dropped exactly like a mouse pick.
    pub fn handle_identity_key(&mut self, key: IdentityKey) -> bool {
        let n = self.identities.len();
        if self.busy || n < 2 {
            return false;
        }
        match key {
            IdentityKey::Toggle => {
                self.dropdown_open = !self.dropdown_open;
                true
            }
            IdentityKey::Prev | IdentityKey::Next if self.dropdown_open => {
                let cur = self.selected_identity.min(n - 1);
                let next = if key == IdentityKey::Next {
                    (cur + 1).min(n - 1)
                } else {
                    cur.saturating_sub(1)
                };
                self.select_identity(next)
            }
            _ => false,
        }
    }

    pub fn toggle_details(&mut self) {
        self.details_open = !self.details_open;
    }

    pub fn toggle_reveal(&mut self) {
        if self.busy || self.echo_on {
            return;
        }
        self.revealed = !self.revealed;
    }

    pub fn set_busy(&mut self, busy: bool, info: &str) {
        self.busy = busy;
        if !info.is_empty() {
            self.info_text = info.to_string();
        } else if !self.awaiting_pam_prompt {
            self.info_text.clear();
        }
        if busy {
            self.dropdown_open = false;
        }
    }

    /// JSON state snapshot for live X11 tests (NEVER exposes password contents!).
    pub fn test_state_json(&self) -> Value {
        let r = |rect: Rect| {
            let (cx, cy) = rect.center();
            json!({ "x": rect.x, "y": rect.y, "w": rect.w, "h": rect.h, "cx": cx, "cy": cy })
        };
        json!({
            "action_id": self.action_id,
            "destructive": self.destructive,
            "amber_warning": self.amber_warning,
            "has_x_focus": self.has_x_focus,
            "kbd_grabbed": self.kbd_grabbed,
            "grab_required": self.grab_required,
            "awaiting_pam_prompt": self.awaiting_pam_prompt,
            "input_focused": self.input_focused,
            "details_open": self.details_open,
            "dropdown_open": self.dropdown_open,
            "revealed": self.revealed,
            "echo_on": self.echo_on,
            "pass_len": self.secret.char_count(),
            "selected_identity": self.selected_identity,
            "selected_username": self.active_identity().map(|i| i.username.as_str()).unwrap_or(""),
            "identity_count": self.identities.len(),
            "caps_on": self.caps_on,
            "kbd_label": self.kbd_label,
            "busy": self.busy,
            "error_text": self.error_text,
            "info_text": self.info_text,
            "width_px": self.layout.width_px,
            "height_px": self.layout.height_px,
            "rects": {
                "details_btn": r(self.layout.details_btn),
                "identity_combo": r(self.layout.identity_combo),
                "dropdown_rows": self.layout.dropdown_rows.iter().copied().map(r).collect::<Vec<_>>(),
                "password_field": r(self.layout.password_field),
                "eye_btn": r(self.layout.eye_btn),
                "kbd_pill": r(self.layout.kbd_pill),
                "cancel_btn": r(self.layout.cancel_btn),
                "approve_btn": r(self.layout.approve_btn),
            }
        })
    }
}

/// First visible character index of a horizontally scrolled single-line field: the first glyph
/// boundary at or after `want_scroll` px (glyph advances in `widths`). Never returns more than
/// `widths.len()`.
pub fn reveal_scroll_start(widths: &[i32], want_scroll: i32) -> usize {
    let mut acc = 0i32;
    for (i, w) in widths.iter().enumerate() {
        if acc >= want_scroll {
            return i;
        }
        acc += w;
    }
    widths.len()
}

/// Word-wrap `text` into lines that fit within `max_w_px` using `TextEngine` metrics.
pub fn wrap_text(
    eng: &mut TextEngine,
    text: &str,
    max_w_px: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let max_w = max_w_px.max(20);
    let mut lines = Vec::new();
    for para in text.split('\n') {
        if para.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if eng.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else if cur.is_empty()
                || eng.measure_width(word, logical_px, scale, role) > max_w
            {
                // Break overly long token by characters so it never overflows card/pane width,
                // whether it starts a line or follows other words on the current line.
                if !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                }
                let mut chunk = String::new();
                for ch in word.chars() {
                    let mut next = chunk.clone();
                    next.push(ch);
                    if !chunk.is_empty()
                        && eng.measure_width(&next, logical_px, scale, role) > max_w
                    {
                        lines.push(std::mem::take(&mut chunk));
                        chunk.push(ch);
                    } else {
                        chunk = next;
                    }
                }
                cur = chunk;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Compute exact physical pixel geometry of every widget in the dialog.
pub fn compute_layout(state: &mut DialogState, eng: &mut TextEngine, scale: f32) {
    let s = |v: f32| -> i32 { (v * scale).round() as i32 };
    let w_px = s(DIALOG_LOGICAL_W as f32).max(200);
    let mut lay = DialogLayout {
        width_px: w_px as u32,
        ..Default::default()
    };

    // 1. Header Banner: exact 64 logical px (63 fill + 1 bottom border)
    let banner_h = s(64.0);
    lay.banner = Rect {
        x: 0,
        y: 0,
        w: w_px,
        h: banner_h,
    };

    // 2. Body margins(16, 12, 16, 14), spacing(10)
    let body_x = s(16.0);
    let body_w = w_px - s(32.0);
    let body_gap = s(10.0);
    let mut y = banner_h + s(12.0);

    // 3. Action Card: padding(12, 10, 12, 10), spacing(6)
    let card_x = body_x;
    let card_w = body_w;
    let card_top = y;
    let card_pad_x = s(12.0);
    let card_pad_y = s(12.0);
    let card_gap = s(6.0);
    let section_gap = s(10.0);
    let inner_w = card_w - card_pad_x * 2;
    let mut cy = card_top + card_pad_y;

    let (_, _, lh11_b) = eng.line_metrics(11.0, scale, FontRole::UiBold);
    let (_, _, lh11_r) = eng.line_metrics(11.0, scale, FontRole::UiRegular);
    let (_, _, lh12_b) = eng.line_metrics(12.0, scale, FontRole::UiBold);
    let (_, _, _lh12_r) = eng.line_metrics(12.0, scale, FontRole::UiRegular);

    // App badge
    lay.app_badge_y = cy;
    cy += lh11_b + card_gap;

    // Primary message (12px bold, wrapped)
    lay.msg_y = cy;
    lay.msg_lines = wrap_text(eng, &state.primary_msg, inner_w, 12.0, scale, FontRole::UiBold);
    cy += (lay.msg_lines.len() as i32) * lh12_b + card_gap;

    // Optional secondary polkit message
    if let Some(ref sm) = state.secondary_msg {
        lay.polkit_msg_y = cy;
        lay.polkit_msg_lines = wrap_text(eng, sm, inner_w, 11.0, scale, FontRole::UiRegular);
        cy += (lay.polkit_msg_lines.len() as i32) * lh11_r + card_gap;
    }

    // Optional requester line
    if let Some(ref rl) = state.requester_line {
        lay.requester_y = cy;
        lay.requester_lines = wrap_text(eng, rl, inner_w, 11.0, scale, FontRole::UiRegular);
        cy += (lay.requester_lines.len() as i32) * lh11_r + card_gap;
    }

    // Optional command line
    if let Some(ref cl) = state.command_line_label {
        lay.command_y = cy;
        lay.command_lines = wrap_text(eng, cl, inner_w, 11.0, scale, FontRole::UiRegular);
        cy += (lay.command_lines.len() as i32) * lh11_r + card_gap;
    }

    // Card divider rule (1px), the same space above and below
    cy += section_gap - card_gap;
    lay.rule_y = cy;
    cy += s(1.0).max(1) + section_gap;

    // Identity row (avatar 24x24, caption + name/combo)
    lay.identity_row_y = cy;
    let multi_user = state.identities.len() > 1;
    let combo_h = s(24.0);
    let ucol_h = lh11_r + s(1.0) + if multi_user { combo_h } else { lh12_b };
    let row_h = ucol_h.max(s(24.0));
    lay.identity_row_h = row_h;

    if multi_user {
        let ucol_x = card_x + card_pad_x + s(24.0) + s(8.0);
        let ucol_w = card_x + card_w - card_pad_x - ucol_x;
        let combo_y = cy + lh11_r + s(1.0);
        lay.identity_combo = Rect {
            x: ucol_x,
            y: combo_y,
            w: ucol_w,
            h: combo_h,
        };
        let item_h = s(24.0);
        let pop_h = (state.identities.len() as i32) * item_h + s(4.0);
        lay.dropdown_popup = Rect {
            x: ucol_x,
            y: combo_y + combo_h + s(2.0),
            w: ucol_w,
            h: pop_h,
        };
        lay.dropdown_rows = (0..state.identities.len())
            .map(|i| Rect {
                x: ucol_x + s(2.0),
                y: lay.dropdown_popup.y + s(2.0) + (i as i32) * item_h,
                w: ucol_w - s(4.0),
                h: item_h,
            })
            .collect();
    }
    cy += row_h + section_gap;

    // Details toggle button ("Details ▸" / "Details ▾")
    let details_lbl = i18n::tr("Details");
    let det_text_w = eng.measure_width(details_lbl, 11.0, scale, FontRole::UiBold);
    let det_tri_w = s(9.0);
    lay.details_btn = Rect {
        x: card_x + card_pad_x,
        y: cy,
        w: det_text_w + s(5.0) + det_tri_w + s(4.0),
        h: lh11_b + s(4.0),
    };
    cy += lay.details_btn.h;

    // Expandable details pane
    if state.details_open {
        cy += card_gap;
        let dpad_x = s(10.0);
        let dpad_y = s(8.0);
        let dgap_x = s(10.0);
        let dgap_y = s(4.0);

        let mut max_kw = 0i32;
        for (k, _) in &state.detail_rows {
            let lbl = format!("{k}:");
            let kw = eng.measure_width(&lbl, 11.0, scale, FontRole::UiBold);
            if kw > max_kw {
                max_kw = kw;
            }
        }
        lay.detail_key_col_w = max_kw.min(s(120.0));
        let val_max_w = (inner_w - dpad_x * 2 - lay.detail_key_col_w - dgap_x).max(s(80.0));

        let mut pane_inner_h = 0i32;
        for (idx, (k, v)) in state.detail_rows.iter().enumerate() {
            let vlines = wrap_text(eng, v, val_max_w, 11.0, scale, FontRole::UiRegular);
            let row_lines = vlines.len().max(1) as i32;
            pane_inner_h += row_lines * lh11_r;
            if idx + 1 < state.detail_rows.len() {
                pane_inner_h += dgap_y;
            }
            lay.detail_wrapped.push((format!("{k}:"), vlines));
        }

        let pane_h = dpad_y * 2 + pane_inner_h;
        lay.details_pane = Rect {
            x: card_x + card_pad_x,
            y: cy,
            w: inner_w,
            h: pane_h,
        };
        cy += pane_h;
    }

    cy += card_pad_y;
    lay.card = Rect {
        x: card_x,
        y: card_top,
        w: card_w,
        h: cy - card_top,
    };

    // 4. Password Prompt Label + Input Row
    y = lay.card.y + lay.card.h + body_gap;
    lay.prompt_label_y = y;
    y += lh12_b + body_gap;

    let pw_h = s(CONTROL_H);
    let pill_gap = s(6.0);
    let kbd_w = s(46.0);
    let eye_w = pw_h;
    let field_w = body_w - eye_w - kbd_w - pill_gap * 2;

    lay.password_field = Rect {
        x: body_x,
        y,
        w: field_w,
        h: pw_h,
    };
    lay.eye_btn = Rect {
        x: body_x + field_w + pill_gap,
        y,
        w: eye_w,
        h: pw_h,
    };
    lay.kbd_pill = Rect {
        x: lay.eye_btn.x + eye_w + pill_gap,
        y,
        w: kbd_w,
        h: pw_h,
    };
    y += pw_h;

    // 5. Optional Caps Lock warning pill
    if state.caps_on {
        y += body_gap;
        let cw = eng.measure_width(i18n::tr("Caps Lock is on"), 11.0, scale, FontRole::UiBold);
        let ch = lh11_b + s(6.0);
        lay.caps_badge = Rect {
            x: body_x,
            y,
            w: cw + s(18.0),
            h: ch,
        };
        y += ch;
    }

    // 6. Optional Error Banner
    if !state.error_text.is_empty() {
        y += body_gap;
        let epad_x = s(10.0);
        let epad_y = s(6.0);
        lay.error_lines = wrap_text(
            eng,
            &state.error_text,
            body_w - epad_x * 2,
            11.0,
            scale,
            FontRole::UiRegular,
        );
        let eh = epad_y * 2 + (lay.error_lines.len() as i32) * lh11_r;
        lay.error_banner = Rect {
            x: body_x,
            y,
            w: body_w,
            h: eh,
        };
        y += eh;
    }

    // 7. Optional Info Banner
    let info = state.info_display();
    if !info.is_empty() {
        y += body_gap;
        lay.info_lines = wrap_text(eng, &info, body_w, 11.0, scale, FontRole::UiRegular);
        let ih = (lay.info_lines.len() as i32) * lh11_r;
        lay.info_banner = Rect {
            x: body_x,
            y,
            w: body_w,
            h: ih,
        };
        y += ih;
    }

    // 8. Footer Buttons (Cancel + Approve, right-aligned, gap 8)
    y += body_gap + s(4.0);
    let btn_h = s(CONTROL_H);
    let cancel_w = eng.measure_width(i18n::tr("Cancel"), 12.0, scale, FontRole::UiRegular);
    let approve_w = eng.measure_width(i18n::tr("Approve"), 12.0, scale, FontRole::UiBold);
    let btn_gap = s(8.0);
    let btn_w = s(112.0)
        .max(cancel_w.max(approve_w) + s(28.0))
        .min((body_w - btn_gap) / 2);
    let approve_x = body_x + body_w - btn_w;
    let cancel_x = approve_x - btn_gap - btn_w;

    lay.cancel_btn = Rect {
        x: cancel_x,
        y,
        w: btn_w,
        h: btn_h,
    };
    lay.approve_btn = Rect {
        x: approve_x,
        y,
        w: btn_w,
        h: btn_h,
    };
    y += btn_h + s(16.0);

    // Ensure dropdown popup fits inside dialog height if open
    if state.dropdown_open {
        let needed = lay.dropdown_popup.y + lay.dropdown_popup.h + s(8.0);
        if needed > y {
            y = needed;
        }
    }

    lay.height_px = y.max(s(220.0)) as u32;
    state.layout = lay;
}

/// Render the entire Polkit Authentication Dialog into `surf` with zero flicker.
pub fn render_dialog(
    surf: &mut ShmSurface,
    eng: &mut TextEngine,
    state: &DialogState,
    pal: &Palette,
    scale: f32,
) {
    let s = |v: f32| -> i32 { (v * scale).round() as i32 };
    let sf = |v: f32| -> f32 { v * scale };
    let lay = &state.layout;
    let bw1 = sf(1.0).max(1.0);
    let bw2 = sf(2.0).max(2.0);
    let r_ctl = sf(CONTROL_R);
    let r_card = sf(6.0);

    // Background fill
    surf.clear(pal.window);

    // -----------------------------------------------------------------------
    // 1. Header Banner
    // -----------------------------------------------------------------------
    let warn_style = state.destructive || state.amber_warning;
    let (banner_bg, banner_border, banner_sub_col) = if warn_style {
        (pal.banner_warn, pal.banner_warn_border, pal.banner_warn_sub)
    } else {
        (pal.banner, pal.accent, pal.banner_sub)
    };
    let border_h = s(if warn_style { 1.0 } else { 2.0 }).max(1);
    surf.fill_rect(0, 0, lay.banner.w, lay.banner.h - border_h, banner_bg);
    surf.fill_rect(0, lay.banner.h - border_h, lay.banner.w, border_h, banner_border);

    let shield_sz = s(34.0);
    let shield_x = s(16.0);
    let shield_y = (lay.banner.h - border_h - shield_sz) / 2;
    icons::draw_shield_banner_icon(surf, shield_x, shield_y, shield_sz, warn_style, pal.accent_text_bg);

    let btext_x = shield_x + shield_sz + s(12.0);
    let btext_max_x = lay.banner.w - s(16.0);
    let btext_avail_w = (btext_max_x - btext_x).max(s(40.0));
    let title_str = if state.destructive {
        i18n::tr("Destructive Action — Confirm")
    } else if state.amber_warning {
        i18n::tr("Review Details Carefully")
    } else {
        i18n::tr("Administrator Authorization")
    };
    let sub_str = if state.destructive {
        i18n::tr("This operation modifies disks or critical system state")
    } else if state.amber_warning {
        i18n::tr("Truncated, escaped, or unverified requester details detected")
    } else {
        i18n::tr("Authentication is needed to run a privileged action")
    };
    let title_sz = [14.0, 12.5, 11.5]
        .into_iter()
        .find(|&sz| eng.measure_width(title_str, sz, scale, FontRole::UiBold) <= btext_avail_w)
        .unwrap_or(11.5);
    let sub_sz = [11.0, 10.0, 9.0]
        .into_iter()
        .find(|&sz| eng.measure_width(sub_str, sz, scale, FontRole::UiRegular) <= btext_avail_w)
        .unwrap_or(9.0);
    let title_drawn = eng.elide_right(title_str, btext_avail_w, title_sz, scale, FontRole::UiBold);
    let sub_drawn = eng.elide_right(sub_str, btext_avail_w, sub_sz, scale, FontRole::UiRegular);
    let (at14, _, lh14) = eng.line_metrics(title_sz, scale, FontRole::UiBold);
    let (at11, _, lh11) = eng.line_metrics(sub_sz, scale, FontRole::UiRegular);
    let btext_total_h = lh14 + s(4.0) + lh11;
    let btext_y = (lay.banner.h - border_h - btext_total_h) / 2;
    let banner_title_ink = if warn_style {
        theme::contrast_ink(pal.banner_warn)
    } else {
        pal.banner_ink
    };
    surf.draw_text(
        eng,
        btext_x,
        btext_y + at14,
        btext_max_x,
        &title_drawn,
        title_sz,
        scale,
        FontRole::UiBold,
        banner_title_ink,
    );
    surf.draw_text(
        eng,
        btext_x,
        btext_y + lh14 + s(4.0) + at11,
        btext_max_x,
        &sub_drawn,
        sub_sz,
        scale,
        FontRole::UiRegular,
        banner_sub_col,
    );

    // -----------------------------------------------------------------------
    // 2. Action Card
    // -----------------------------------------------------------------------
    icons::draw_rounded_rect(
        surf,
        lay.card.x,
        lay.card.y,
        lay.card.w,
        lay.card.h,
        r_card,
        pal.card,
        Some((pal.card_line, bw1)),
    );

    let card_in_x = lay.card.x + s(12.0);
    let card_in_max_x = lay.card.x + lay.card.w - s(12.0);

    let (a11b, _, _lh11b) = eng.line_metrics(11.0, scale, FontRole::UiBold);
    let (a11r, _, lh11r) = eng.line_metrics(11.0, scale, FontRole::UiRegular);
    let (a12b, _, lh12b) = eng.line_metrics(12.0, scale, FontRole::UiBold);
    let (a12r, _, lh12r) = eng.line_metrics(12.0, scale, FontRole::UiRegular);

    // App badge
    let badge_col = if warn_style {
        theme::ensure_visible_on_bg(pal.banner_warn, pal.card, 4.5)
    } else {
        theme::ensure_visible_on_bg(pal.accent, pal.card, 4.5)
    };
    surf.draw_text(
        eng,
        card_in_x,
        lay.app_badge_y + a11b,
        card_in_max_x,
        &state.app_badge,
        11.0,
        scale,
        FontRole::UiBold,
        badge_col,
    );

    // Primary message
    for (i, line) in lay.msg_lines.iter().enumerate() {
        surf.draw_text(
            eng,
            card_in_x,
            lay.msg_y + (i as i32) * lh12b + a12b,
            card_in_max_x,
            line,
            12.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
    }

    // Secondary polkit message
    for (i, line) in lay.polkit_msg_lines.iter().enumerate() {
        surf.draw_text(
            eng,
            card_in_x,
            lay.polkit_msg_y + (i as i32) * lh11r + a11r,
            card_in_max_x,
            line,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }

    // Requester & Command lines
    for (i, line) in lay.requester_lines.iter().enumerate() {
        surf.draw_text(
            eng,
            card_in_x,
            lay.requester_y + (i as i32) * lh11r + a11r,
            card_in_max_x,
            line,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    for (i, line) in lay.command_lines.iter().enumerate() {
        surf.draw_text(
            eng,
            card_in_x,
            lay.command_y + (i as i32) * lh11r + a11r,
            card_in_max_x,
            line,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // Card horizontal divider
    surf.fill_rect(
        card_in_x,
        lay.rule_y,
        card_in_max_x - card_in_x,
        s(1.0).max(1),
        pal.card_line,
    );

    // Identity row
    let av_sz = s(24.0);
    let av_y = lay.identity_row_y + (lay.identity_row_h - av_sz) / 2;
    let av_bg = if warn_style {
        pal.banner_warn
    } else {
        pal.accent_text_bg
    };
    icons::draw_user_avatar(surf, card_in_x, av_y, av_sz, av_bg, (255, 255, 255));

    let ucol_x = card_in_x + av_sz + s(8.0);
    surf.draw_text(
        eng,
        ucol_x,
        lay.identity_row_y + a11r,
        card_in_max_x,
        i18n::tr("Authenticating as"),
        11.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    let ident_display = state
        .active_identity()
        .map(|i| i.display.as_str())
        .unwrap_or_else(|| i18n::tr("Administrator"));

    if state.identities.len() > 1 {
        let cb = lay.identity_combo;
        let cb_border = if state.dropdown_open {
            pal.field_border_focus
        } else if state.hover == HitTarget::IdentityCombo && !state.busy {
            pal.field_border_hover
        } else {
            pal.field_border
        };
        icons::draw_rounded_rect(
            surf,
            cb.x,
            cb.y,
            cb.w,
            cb.h,
            r_ctl,
            pal.field,
            Some((cb_border, bw1)),
        );
        let text_max = cb.x + cb.w - s(24.0);
        let elided = eng.elide_right(ident_display, text_max - (cb.x + s(8.0)), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            eng,
            cb.x + s(8.0),
            cb.y + (cb.h - lh12r) / 2 + a12r,
            text_max,
            &elided,
            12.0,
            scale,
            FontRole::UiRegular,
            if state.busy { pal.text_disabled } else { pal.field_text },
        );
        let chev_sz = s(10.0);
        icons::draw_triangle(
            surf,
            cb.x + cb.w - s(16.0),
            cb.y + (cb.h - chev_sz) / 2,
            chev_sz,
            chev_sz,
            true,
            pal.text_dim,
        );
    } else {
        surf.draw_text(
            eng,
            ucol_x,
            lay.identity_row_y + lh11r + s(1.0) + a12b,
            card_in_max_x,
            ident_display,
            12.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
    }

    // Details toggle link
    let db = lay.details_btn;
    let det_text_y = db.y + s(2.0) + a11b;
    let details_lbl = i18n::tr("Details");
    let det_w = eng.measure_width(details_lbl, 11.0, scale, FontRole::UiBold);
    surf.draw_text(
        eng,
        db.x,
        det_text_y,
        card_in_max_x,
        details_lbl,
        11.0,
        scale,
        FontRole::UiBold,
        pal.link,
    );
    if state.hover == HitTarget::DetailsToggle {
        surf.fill_rect(db.x, det_text_y + s(2.0), det_w, s(1.0).max(1), pal.link);
    }
    let tri_sz = s(8.0);
    icons::draw_triangle(
        surf,
        db.x + det_w + s(4.0),
        db.y + (db.h - tri_sz) / 2,
        tri_sz,
        tri_sz,
        state.details_open,
        pal.link,
    );

    // Expandable Details Pane
    if state.details_open && lay.details_pane.h > 0 {
        let dp = lay.details_pane;
        icons::draw_rounded_rect(
            surf,
            dp.x,
            dp.y,
            dp.w,
            dp.h,
            r_ctl,
            pal.details_bg,
            Some((pal.card_line, bw1)),
        );
        let dpad_x = s(10.0);
        let dpad_y = s(8.0);
        let dgap_x = s(10.0);
        let dgap_y = s(4.0);
        let kx = dp.x + dpad_x;
        let vx = kx + lay.detail_key_col_w + dgap_x;
        let vmax = dp.x + dp.w - dpad_x;
        let mut dy = dp.y + dpad_y;

        for (k_lbl, v_lines) in &lay.detail_wrapped {
            surf.draw_text(
                eng,
                kx,
                dy + a11b,
                vx - s(4.0),
                k_lbl,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            for (li, vl) in v_lines.iter().enumerate() {
                surf.draw_text(
                    eng,
                    vx,
                    dy + (li as i32) * lh11r + a11r,
                    vmax,
                    vl,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            dy += (v_lines.len().max(1) as i32) * lh11r + dgap_y;
        }
    }

    // -----------------------------------------------------------------------
    // 3. Password Prompt & Input Row
    // -----------------------------------------------------------------------
    surf.draw_text(
        eng,
        lay.password_field.x,
        lay.prompt_label_y + a12b,
        lay.kbd_pill.x + lay.kbd_pill.w,
        &state.prompt_label,
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    // Password input box
    let pf = lay.password_field;
    let (pf_border_col, pf_border_w) = if state.input_focused && !state.busy {
        (pal.field_border_focus, bw2)
    } else if state.hover == HitTarget::PasswordField && !state.busy {
        (pal.field_border_hover, bw1)
    } else {
        (pal.field_border, bw1)
    };
    icons::draw_rounded_rect(
        surf,
        pf.x,
        pf.y,
        pf.w,
        pf.h,
        r_ctl,
        pal.field,
        Some((pf_border_col, pf_border_w)),
    );

    let text_x = pf.x + s(10.0);
    let text_max_x = pf.x + pf.w - s(10.0);
    // 1 logical px wide (2 px at 200%): a thicker caret hides the stem of a thin glyph (l, I).
    let caret_w = s(1.0).max(1);
    let text_y = pf.y + (pf.h - lh12r) / 2 + a12r;
    let text_avail_w = (text_max_x - text_x).max(1);

    if state.secret.is_empty() {
        let ph = if state.echo_on {
            i18n::tr("Enter response...")
        } else {
            i18n::tr("Enter password...")
        };
        // Beside the caret, not under it.
        surf.draw_text(
            eng,
            text_x + s(4.0),
            text_y,
            text_max_x,
            ph,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_faint,
        );
        if state.input_focused && !state.busy && state.caret_visible {
            surf.fill_rect(
                text_x,
                pf.y + s(7.0),
                s(1.5).max(2),
                pf.h - s(14.0),
                pal.field_text,
            );
        }
    } else if state.revealed || state.echo_on {
        let s_str = state.secret.as_str();
        let total_w = eng.measure_width(s_str, 12.0, scale, FontRole::UiRegular);
        let prefix_byte = s_str
            .char_indices()
            .nth(state.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(s_str.len());
        let prefix = &s_str[..prefix_byte];
        let caret_rel = eng.measure_width(prefix, 12.0, scale, FontRole::UiRegular);
        let want_scroll = if total_w > text_avail_w {
            (caret_rel - text_avail_w + s(4.0)).max(0)
        } else {
            0
        };
        if state.select_all {
            let sel_w = total_w.min(text_avail_w);
            surf.fill_rect(
                text_x,
                pf.y + s(6.0),
                sel_w,
                pf.h - s(12.0),
                pal.accent,
            );
        }
        // Slice the visible suffix when scrolled. The text is cut at a glyph boundary, so the
        // caret must be offset by that same boundary (not the raw wanted scroll) to stay between
        // the right two glyphs.
        let start_idx = if want_scroll > 0 {
            let widths: Vec<i32> = s_str
                .chars()
                .map(|ch| {
                    let mut tmp = [0u8; 4];
                    let w = eng.measure_width(
                        ch.encode_utf8(&mut tmp),
                        12.0,
                        scale,
                        FontRole::UiRegular,
                    );
                    wipe_slice(&mut tmp);
                    w
                })
                .collect();
            reveal_scroll_start(&widths, want_scroll)
        } else {
            0
        };
        let start_byte = s_str
            .char_indices()
            .nth(start_idx)
            .map(|(i, _)| i)
            .unwrap_or(s_str.len());
        let visible_str = &s_str[start_byte..];
        surf.draw_text(
            eng,
            text_x,
            text_y,
            text_max_x,
            visible_str,
            12.0,
            scale,
            FontRole::UiRegular,
            if state.select_all { pal.accent_text } else { pal.field_text },
        );
        if state.input_focused && !state.busy && state.caret_visible {
            let caret_vis = if start_idx > 0 {
                let between = &s_str[start_byte..prefix_byte.max(start_byte)];
                eng.measure_width(between, 12.0, scale, FontRole::UiRegular)
            } else {
                caret_rel
            };
            let cx = clamp_len(text_x + caret_vis, text_x, text_max_x - 2);
            surf.fill_rect(
                cx,
                pf.y + s(7.0),
                caret_w,
                pf.h - s(14.0),
                pal.field_text,
            );
        }
    } else {
        // Masked password dots (crisp circular bullets matching Qt QLineEdit::Password)
        let count = state.secret.char_count();
        // Whole pixels: every dot gets the same shape.
        let dot_r = sf(2.6).round().max(2.0);
        let step = sf(8.0).round();
        let max_visible = ((text_avail_w as f32) / step).floor().max(1.0) as usize;
        let vis_count = count.min(max_visible);
        let vis_cursor = masked_caret_slot(count, state.cursor_pos, max_visible);

        if state.select_all {
            let sel_w = ((vis_count as f32) * step).ceil() as i32;
            surf.fill_rect(
                text_x,
                pf.y + s(6.0),
                sel_w.min(text_avail_w),
                pf.h - s(12.0),
                pal.accent,
            );
        }
        let dot_col = if state.select_all {
            pal.accent_text
        } else {
            pal.field_text
        };
        icons::draw_password_dots(
            surf,
            text_x + s(1.0),
            pf.y + pf.h / 2,
            text_max_x,
            vis_count,
            dot_r,
            step,
            dot_col,
        );
        if state.input_focused && !state.busy && state.caret_visible {
            let cx = text_x + ((vis_cursor as f32) * step).round() as i32 + s(1.0);
            let cx = clamp_len(cx, text_x, text_max_x - 2);
            surf.fill_rect(
                cx,
                pf.y + s(7.0),
                caret_w,
                pf.h - s(14.0),
                pal.field_text,
            );
        }
    }

    // Eye reveal button
    let eb = lay.eye_btn;
    let eb_hover = state.hover == HitTarget::EyeToggle && !state.busy && !state.echo_on;
    let eb_bg = if eb_hover { pal.pill_hover } else { pal.pill_bg };
    let eb_border = if state.revealed {
        pal.accent
    } else if eb_hover {
        pal.button_border_hover
    } else {
        pal.pill_border
    };
    icons::draw_rounded_rect(surf, eb.x, eb.y, eb.w, eb.h, r_ctl, eb_bg, Some((eb_border, bw1)));
    let eye_sz = s(16.0);
    let eye_col = if state.busy || state.echo_on {
        pal.text_disabled
    } else {
        pal.text
    };
    icons::draw_eye_icon(
        surf,
        eb.x + (eb.w - eye_sz) / 2,
        eb.y + (eb.h - eye_sz) / 2,
        eye_sz,
        state.revealed,
        eye_col,
    );

    // Keyboard layout pill
    let kp = lay.kbd_pill;
    let kp_hover = state.hover == HitTarget::KbdPill;
    let kp_bg = if kp_hover { pal.pill_hover } else { pal.pill_bg };
    let kp_border = if kp_hover {
        pal.button_border_hover
    } else {
        pal.pill_border
    };
    icons::draw_rounded_rect(surf, kp.x, kp.y, kp.w, kp.h, r_ctl, kp_bg, Some((kp_border, bw1)));
    let kw = eng.measure_width(&state.kbd_label, 11.0, scale, FontRole::UiBold);
    let (ak, _, lhk) = eng.line_metrics(11.0, scale, FontRole::UiBold);
    surf.draw_text(
        eng,
        kp.x + (kp.w - kw) / 2,
        kp.y + (kp.h - lhk) / 2 + ak,
        kp.x + kp.w - s(2.0),
        &state.kbd_label,
        11.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    // -----------------------------------------------------------------------
    // 4. Optional Caps Lock badge, Error banner, Info banner
    // -----------------------------------------------------------------------
    if state.caps_on && lay.caps_badge.h > 0 {
        let cb = lay.caps_badge;
        icons::draw_rounded_rect(
            surf,
            cb.x,
            cb.y,
            cb.w,
            cb.h,
            r_ctl,
            pal.caps_bg,
            Some((pal.caps_border, bw1)),
        );
        let (ac, _, lhc) = eng.line_metrics(11.0, scale, FontRole::UiBold);
        surf.draw_text(
            eng,
            cb.x + s(9.0),
            cb.y + (cb.h - lhc) / 2 + ac,
            cb.x + cb.w - s(4.0),
            i18n::tr("Caps Lock is on"),
            11.0,
            scale,
            FontRole::UiBold,
            pal.caps_text,
        );
    }

    if !state.error_text.is_empty() && lay.error_banner.h > 0 {
        let er = lay.error_banner;
        icons::draw_rounded_rect(
            surf,
            er.x,
            er.y,
            er.w,
            er.h,
            r_ctl,
            pal.err_bg,
            Some((pal.err_border, bw1)),
        );
        let ex = er.x + s(10.0);
        let emax = er.x + er.w - s(10.0);
        let ey = er.y + s(6.0);
        for (i, line) in lay.error_lines.iter().enumerate() {
            surf.draw_text(
                eng,
                ex,
                ey + (i as i32) * lh11r + a11r,
                emax,
                line,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.err_text,
            );
        }
    }

    if !lay.info_lines.is_empty() && lay.info_banner.h > 0 {
        let ir = lay.info_banner;
        for (i, line) in lay.info_lines.iter().enumerate() {
            surf.draw_text(
                eng,
                ir.x,
                ir.y + (i as i32) * lh11r + a11r,
                ir.x + ir.w,
                line,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
    }

    // -----------------------------------------------------------------------
    // 5. Footer Buttons (Cancel + Approve)
    // -----------------------------------------------------------------------
    let cb = lay.cancel_btn;
    let c_bg = if state.pressed == HitTarget::CancelBtn {
        pal.pressed
    } else if state.hover == HitTarget::CancelBtn {
        pal.button_hover_dialog
    } else {
        pal.button
    };
    let c_border = if state.hover == HitTarget::CancelBtn {
        pal.button_border_hover
    } else {
        pal.button_border
    };
    icons::draw_rounded_rect(surf, cb.x, cb.y, cb.w, cb.h, r_ctl, c_bg, Some((c_border, bw1)));
    let cancel_lbl = i18n::tr("Cancel");
    let cancel_sz = [12.0, 11.0, 10.0]
        .into_iter()
        .find(|&sz| eng.measure_width(cancel_lbl, sz, scale, FontRole::UiRegular) <= cb.w - s(10.0))
        .unwrap_or(10.0);
    let (ac_l, _, lhc_l) = eng.line_metrics(cancel_sz, scale, FontRole::UiRegular);
    let cancel_drawn = eng.elide_right(cancel_lbl, (cb.w - s(10.0)).max(1), cancel_sz, scale, FontRole::UiRegular);
    let cw = eng.measure_width(&cancel_drawn, cancel_sz, scale, FontRole::UiRegular);
    surf.draw_text(
        eng,
        cb.x + (cb.w - cw) / 2,
        cb.y + (cb.h - lhc_l) / 2 + ac_l,
        cb.x + cb.w - s(4.0),
        &cancel_drawn,
        cancel_sz,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    let ab = lay.approve_btn;
    let (a_bg, a_border, a_fg) = if state.busy {
        (pal.button, pal.button_border_disabled, pal.text_disabled)
    } else if state.pressed == HitTarget::ApproveBtn {
        (pal.accent_pressed, pal.accent_pressed, pal.accent_text)
    } else if state.hover == HitTarget::ApproveBtn {
        (pal.accent_hover, pal.accent_hover, pal.accent_text)
    } else {
        (pal.accent_text_bg, pal.accent_text_bg, pal.accent_text)
    };
    icons::draw_rounded_rect(surf, ab.x, ab.y, ab.w, ab.h, r_ctl, a_bg, Some((a_border, bw1)));
    let approve_lbl = i18n::tr("Approve");
    let approve_sz = [12.0, 11.0, 10.0]
        .into_iter()
        .find(|&sz| eng.measure_width(approve_lbl, sz, scale, FontRole::UiBold) <= ab.w - s(10.0))
        .unwrap_or(10.0);
    let (aa_l, _, lha_l) = eng.line_metrics(approve_sz, scale, FontRole::UiBold);
    let approve_drawn = eng.elide_right(approve_lbl, (ab.w - s(10.0)).max(1), approve_sz, scale, FontRole::UiBold);
    let aw = eng.measure_width(&approve_drawn, approve_sz, scale, FontRole::UiBold);
    surf.draw_text(
        eng,
        ab.x + (ab.w - aw) / 2,
        ab.y + (ab.h - lha_l) / 2 + aa_l,
        ab.x + ab.w - s(4.0),
        &approve_drawn,
        approve_sz,
        scale,
        FontRole::UiBold,
        a_fg,
    );

    // -----------------------------------------------------------------------
    // 6. Identity Dropdown Overlay (painted last so it floats above everything)
    // -----------------------------------------------------------------------
    if state.dropdown_open && state.identities.len() > 1 {
        let dp = lay.dropdown_popup;
        icons::draw_rounded_rect(
            surf,
            dp.x,
            dp.y,
            dp.w,
            dp.h,
            sf(4.0),
            pal.list_bg,
            Some((pal.list_border, bw1)),
        );
        for (idx, row) in lay.dropdown_rows.iter().enumerate() {
            let Some(ident) = state.identities.get(idx) else {
                continue;
            };
            let is_hov = state.hover == HitTarget::IdentityOption(idx);
            let is_sel = idx == state.selected_identity;
            if is_hov || is_sel {
                let rbg = if is_hov { pal.hover_list } else { pal.accent_text_bg };
                icons::draw_rounded_rect(surf, row.x, row.y, row.w, row.h, sf(3.0), rbg, None);
            }
            let rfg = if is_sel && !is_hov {
                pal.accent_text
            } else {
                pal.text
            };
            let elided = eng.elide_right(
                &ident.display,
                row.w - s(16.0),
                12.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                eng,
                row.x + s(8.0),
                row.y + (row.h - lh12r) / 2 + a12r,
                row.x + row.w - s(8.0),
                &elided,
                12.0,
                scale,
                FontRole::UiRegular,
                rfg,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::RawIdentity;
    use nfua_common_rs::text::TextMode;

    #[test]
    fn test_palette_dark_and_light() {
        let d = Palette::resolve(ThemeMode::Dark, "#0078d7");
        assert_eq!(d.window, (0x20, 0x20, 0x20));
        assert_eq!(d.accent_text_bg, (0x00, 0x78, 0xd7));
        let l = Palette::resolve(ThemeMode::Light, "#0078d7");
        assert_eq!(l.window, (0xf0, 0xf0, 0xf0));
        assert_eq!(l.accent_text_bg, (0x00, 0x67, 0xc0));
    }

    #[test]
    fn test_dots_are_centred_and_shield_is_smooth() {
        // The dots' rows mirror around the middle of the field.
        let mut surf = ShmSurface::new_offscreen(80, 64);
        surf.clear((0, 0, 0));
        icons::draw_password_dots(&mut surf, 4, 32, 76, 3, 5.0, 16.0, (255, 255, 255));
        let row = |surf: &mut ShmSurface, y: usize| surf.pixels_mut()[y * 80 * 4..(y + 1) * 80 * 4].to_vec();
        for d in 0..8 {
            let (up, down) = (row(&mut surf, 31 - d), row(&mut surf, 32 + d));
            // The rasterizer may round an edge pixel by a few shades.
            assert!(up.iter().zip(&down).all(|(a, b)| a.abs_diff(*b) <= 4), "row {d}");
        }
        assert!(row(&mut surf, 32).contains(&255));

        let mut surf = ShmSurface::new_offscreen(68, 68);
        surf.clear((0, 0, 0));
        icons::draw_shield_banner_icon(&mut surf, 0, 0, 68, false, (0, 0x78, 0xd7));
        let shades: std::collections::HashSet<u8> =
            surf.pixels_mut().as_chunks::<4>().0.iter().map(|p| p[2]).collect();
        assert!(shades.len() > 40, "edges need many in-between shades, got {}", shades.len());
    }

    #[test]
    fn test_dialog_state_editing_and_zeroization() {
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Apply system settings".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000)],
            true,
        );
        st.insert_text("pass");
        assert_eq!(st.secret.char_count(), 4);
        st.move_left();
        st.insert_text("12");
        assert_eq!(st.secret.as_str(), "pas12s");
        st.backspace();
        assert_eq!(st.secret.as_str(), "pas1s");
        st.select_all_input();
        st.insert_text("new");
        assert_eq!(st.secret.as_str(), "new");
        st.clear_secret();
        assert!(st.secret.is_empty());
        assert_eq!(st.cursor_pos, 0);
    }

    #[test]
    fn test_dialog_layout_and_hit_testing() {
        let _lk = crate::test_locale_guard("en");
        let Some(mut eng) = TextEngine::new(None) else {
            return;
        };
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Authentication is required to apply system configuration changes".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000), RawIdentity::UnixUser(0)],
            true,
        );
        compute_layout(&mut st, &mut eng, 2.0);
        assert_eq!(st.layout.width_px, 840);
        assert!(st.layout.height_px > 600);
        assert!(st.layout.password_field.x + st.layout.password_field.w < st.layout.eye_btn.x);
        assert!(st.layout.eye_btn.x + st.layout.eye_btn.w < st.layout.kbd_pill.x);
        assert!(st.layout.cancel_btn.x + st.layout.cancel_btn.w < st.layout.approve_btn.x);

        let (ax, ay) = st.layout.approve_btn.center();
        assert_eq!(st.layout.hit_test(ax, ay, false), HitTarget::ApproveBtn);
        let (dx, dy) = st.layout.details_btn.center();
        assert_eq!(st.layout.hit_test(dx, dy, false), HitTarget::DetailsToggle);

        // One row: same height, square eye button, compact layout pill, same height as the buttons.
        for scale in [1.0f32, 1.5, 2.0] {
            compute_layout(&mut st, &mut eng, scale);
            let l = &st.layout;
            let (pf, eye, kbd) = (l.password_field, l.eye_btn, l.kbd_pill);
            assert!([eye, kbd].iter().all(|b| (b.y, b.h) == (pf.y, pf.h)));
            assert_eq!(eye.w, eye.h);
            assert!((44.0..=48.0).contains(&(kbd.w as f32 / scale)));
            assert_eq!(kbd.x + kbd.w, l.card.x + l.card.w);
            assert_eq!(l.approve_btn.h, pf.h);
            // Nothing in the card touches its border or its neighbour.
            let pad = (10.0 * scale) as i32;
            assert!(l.card.y + l.card.h - (l.details_btn.y + l.details_btn.h) >= pad);
            assert!(l.details_btn.y - (l.identity_row_y + l.identity_row_h) >= pad - 1);
            assert!(l.identity_row_y - l.rule_y >= pad);
        }

        let h_collapsed = st.layout.height_px;
        st.toggle_details();
        compute_layout(&mut st, &mut eng, 2.0);
        assert!(st.layout.height_px > h_collapsed);
    }

    #[test]
    fn test_wrap_text_breaks_long_word_after_other_words() {
        // Regression: a long unbreakable token that FOLLOWED other words was pushed whole and
        // clipped at the card edge (only a line-leading token was split by characters).
        let Some(mut eng) = TextEngine::new(None) else {
            return;
        };
        let max_w = 400;
        let long = "надзвичайно_довгим_словом_без_пробілів_яке_не_вміщується_в_один_рядок";
        let text = format!("Для застосування змін {long} кінець");
        let lines = wrap_text(&mut eng, &text, max_w, 12.0, 2.0, FontRole::UiBold);
        for l in &lines {
            let w = eng.measure_width(l, 12.0, 2.0, FontRole::UiBold);
            assert!(w <= max_w, "line {l:?} is {w}px wide, max {max_w}");
        }
        // Nothing is lost: every non-space character survives the wrap in order.
        let joined: String = lines.concat().chars().filter(|c| !c.is_whitespace()).collect();
        let want: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(joined, want);
        assert_eq!(lines[0], "Для застосування змін");
    }

    #[test]
    fn test_reveal_scroll_start_snaps_to_glyph_boundary() {
        let w = [10, 10, 10, 10, 10];
        assert_eq!(reveal_scroll_start(&w, 0), 0);
        assert_eq!(reveal_scroll_start(&w, 1), 1);
        assert_eq!(reveal_scroll_start(&w, 10), 1);
        assert_eq!(reveal_scroll_start(&w, 11), 2);
        assert_eq!(reveal_scroll_start(&w, 49), 5);
        assert_eq!(reveal_scroll_start(&w, 500), 5);
        assert_eq!(reveal_scroll_start(&[], 5), 0);
    }

    #[test]
    fn test_revealed_scrolled_caret_sits_between_the_right_glyphs() {
        // Regression: with a revealed password wider than the field and the caret moved left,
        // the caret was drawn up to one glyph too far right (text cut at a glyph boundary,
        // caret offset by the raw scroll amount).
        let Some(mut eng) = TextEngine::new(None) else {
            return;
        };
        eng.set_mode(TextMode::HardPixel);
        let scale = 2.0;
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Apply system settings".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000)],
            true,
        );
        let pw = "The quick brown fox jumps over the lazy dog 0123456789 WMWMWM";
        st.insert_text(pw);
        st.revealed = true;
        st.caret_visible = true;
        st.input_focused = true;
        for _ in 0..10 {
            st.move_left();
        }
        compute_layout(&mut st, &mut eng, scale);
        let pal = Palette::resolve(ThemeMode::Dark, "#0078d7");
        let (w, h) = (st.layout.width_px, st.layout.height_px);
        let mut surf = ShmSurface::new_offscreen(w, h);
        render_dialog(&mut surf, &mut eng, &st, &pal, scale);

        let pf = st.layout.password_field;
        let s = |v: f32| (v * scale).round() as i32;
        let text_x = pf.x + s(10.0);
        let avail = pf.w - 2 * s(10.0);
        // Expected caret position, computed independently of the renderer.
        let widths: Vec<i32> = pw
            .chars()
            .map(|c| eng.measure_width(&c.to_string(), 12.0, scale, FontRole::UiRegular))
            .collect();
        let caret_rel: i32 = eng.measure_width(&pw[..st.cursor_pos], 12.0, scale, FontRole::UiRegular);
        let start = reveal_scroll_start(&widths, caret_rel - avail + s(4.0));
        assert!(start > 0, "test text must overflow the field");
        let want_x = text_x + eng.measure_width(&pw[start..st.cursor_pos], 12.0, scale, FontRole::UiRegular);

        // The caret is taller than the glyphs: find it on a row above the cap height.
        let row_y = (pf.y + s(8.0)) as usize;
        let stride = w as usize * 4;
        let px = surf.pixels_mut();
        let row = &px[row_y * stride..(row_y + 1) * stride];
        let caret_cols: Vec<i32> = (text_x..pf.x + pf.w - s(10.0))
            .filter(|&x| {
                let p = &row[x as usize * 4..x as usize * 4 + 3];
                p.iter().all(|&v| v == 0xff)
            })
            .collect();
        assert!(!caret_cols.is_empty(), "caret not found");
        assert_eq!(caret_cols[0], want_x, "caret must sit right after the glyph before the cursor");
    }

    #[test]
    fn test_switching_identity_drops_secret_and_stale_error() {
        // Regression: a password typed for one account stayed in the field after switching to
        // another account (e.g. root) and would have been submitted for it.
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Apply system settings".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000), RawIdentity::UnixUser(0)],
            true,
        );
        st.insert_text("hunter2");
        st.error_text = "Incorrect password. Please try again.".into();
        // Re-selecting the same account keeps everything.
        assert!(!st.select_identity(0));
        assert_eq!(st.secret.char_count(), 7);
        // Out-of-range is ignored.
        assert!(!st.select_identity(9));
        assert_eq!(st.selected_identity, 0);
        // Busy (verifying) never switches.
        st.busy = true;
        assert!(!st.select_identity(1));
        st.busy = false;
        assert!(st.select_identity(1));
        assert_eq!(st.selected_identity, 1);
        assert!(st.secret.is_empty());
        assert_eq!(st.cursor_pos, 0);
        assert!(st.error_text.is_empty());
    }

    #[test]
    fn test_switching_identity_ends_a_pending_pam_prompt() {
        let _lk = crate::test_locale_guard("en");
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Apply system settings".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000), RawIdentity::UnixUser(0)],
            false,
        );
        // A second PAM prompt (e.g. a one-time code) of the first account is waiting.
        st.awaiting_pam_prompt = true;
        st.prompt_label = "Verification code:".into();
        st.echo_on = true;
        st.info_text = "Code sent".into();
        st.insert_text("123456");
        assert!(st.select_identity(1));
        assert!(!st.awaiting_pam_prompt);
        assert_eq!(st.prompt_label, "Password:");
        assert!(!st.echo_on);
        assert!(st.secret.is_empty());
        assert!(st.info_text.is_empty());
    }

    #[test]
    fn test_real_session_types_only_under_our_keyboard_grab() {
        let _lk = crate::test_locale_guard("en");
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Apply system settings".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000)],
            false,
        );
        st.grab_required = true;
        st.has_x_focus = true;
        st.kbd_grabbed = false;
        st.sync_focus();
        assert!(!st.input_focused, "focus alone must not enable typing");
        assert!(st.keyboard_hint_visible());
        assert_eq!(st.info_display(), crate::local_tr::KEYBOARD_BUSY);
        st.info_text = "Verifying response...".into();
        assert!(st
            .info_display()
            .starts_with(crate::local_tr::KEYBOARD_BUSY));
        assert!(st.info_display().ends_with("Verifying response..."));
        st.kbd_grabbed = true;
        st.sync_focus();
        assert!(st.input_focused);
        assert!(!st.keyboard_hint_visible());
        assert_eq!(st.info_display(), "Verifying response...");
        // Tests and previews keep the focus path.
        st.grab_required = false;
        st.kbd_grabbed = false;
        st.sync_focus();
        assert!(st.input_focused);
        if let Some(mut eng) = TextEngine::new(None) {
            st.grab_required = true;
            st.sync_focus();
            compute_layout(&mut st, &mut eng, 2.0);
            assert!(st.layout.info_banner.h > 0);
            assert!(!st.layout.info_lines.is_empty());
        }
    }

    #[test]
    fn test_command_text_from_details_is_marked_unverified() {
        let _lk = crate::test_locale_guard("en");
        let mut det = HashMap::new();
        det.insert("command_line".into(), "/usr/bin/apt-get upgrade".into());
        det.insert("requester".into(), "/usr/bin/trusted (PID 1)".into());
        let st = DialogState::new(
            "org.freedesktop.policykit.exec".into(),
            "Authentication is required".into(),
            det,
            &[RawIdentity::UnixUser(1000)],
            false,
        );
        assert_eq!(
            st.command_line_label.as_deref(),
            Some("Command: /usr/bin/apt-get upgrade (could not be verified)")
        );
        // No authority PID: the requester is flagged, and so is the rejected app row.
        assert!(st.amber_warning);
        assert_eq!(
            st.requester_line.as_deref(),
            Some("Requested by: could not be verified")
        );
        assert!(!st.detail_rows.iter().any(|(_, v)| v.contains("trusted")));
        // A very long command still ends with the note.
        let long = format!("/usr/bin/x {}", "a".repeat(5000));
        assert!(
            command_line_label(&sanitize_and_bound(&long, MAX_TEXT_CHARS).0)
                .ends_with("(could not be verified)")
        );
    }

    #[test]
    fn test_identity_dropdown_keyboard_path() {
        let mut st = DialogState::new(
            "io.github.nfuaos.settings.apply".into(),
            "Apply system settings".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000), RawIdentity::UnixUser(0)],
            true,
        );
        assert_eq!(st.identities.len(), 2);
        // Up / Down do nothing while the list is closed.
        assert!(!st.handle_identity_key(IdentityKey::Next));
        assert_eq!(st.selected_identity, 0);
        assert!(st.handle_identity_key(IdentityKey::Toggle));
        assert!(st.dropdown_open);
        st.insert_text("secret");
        assert!(st.handle_identity_key(IdentityKey::Next));
        assert_eq!(st.selected_identity, 1);
        assert!(st.secret.is_empty(), "keyboard pick must drop the typed secret too");
        // Clamped at both ends, never wraps or panics.
        assert!(!st.handle_identity_key(IdentityKey::Next));
        assert!(st.handle_identity_key(IdentityKey::Prev));
        assert!(!st.handle_identity_key(IdentityKey::Prev));
        assert_eq!(st.selected_identity, 0);
        // Busy: no changes at all.
        st.busy = true;
        assert!(!st.handle_identity_key(IdentityKey::Toggle));
        st.busy = false;

        // A single identity has no drop-down to open.
        let mut one = DialogState::new(
            "a.b".into(),
            "m".into(),
            HashMap::new(),
            &[RawIdentity::UnixUser(1000)],
            true,
        );
        assert!(!one.handle_identity_key(IdentityKey::Toggle));
        assert!(!one.dropdown_open);
    }

    #[test]
    fn test_masked_caret_walks_left_in_a_long_secret() {
        // Fits: the caret sits at the cursor.
        assert_eq!(masked_caret_slot(5, 3, 34), 3);
        // Longer than the field: end of secret = right edge, moving left walks the caret left.
        assert_eq!(masked_caret_slot(50, 50, 34), 34);
        assert_eq!(masked_caret_slot(50, 40, 34), 24);
        assert_eq!(masked_caret_slot(50, 16, 34), 0);
        assert_eq!(masked_caret_slot(50, 0, 34), 0);
        // Garbage in never panics or leaves the field.
        assert_eq!(masked_caret_slot(0, 9, 34), 0);
        assert_eq!(masked_caret_slot(10, 99, 0), 0);
        assert_eq!(masked_caret_slot(usize::MAX, usize::MAX, 1), 1);
    }

    #[test]
    fn test_truncate_chars_is_char_safe() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abcde", 5), "abcde");
        assert_eq!(truncate_chars("abcdef", 5), "abcd…");
        assert_eq!(truncate_chars("ґїєіґїєі", 4), "ґїє…");
        assert_eq!(truncate_chars("", 0), "");
        assert_eq!(truncate_chars("x", 0), "…");
    }

    #[test]
    fn test_oversized_polkit_request_is_bounded() {
        let huge = "x".repeat(200_000);
        let mut details = HashMap::new();
        for i in 0..500 {
            details.insert(format!("key{i:03}"), huge.clone());
        }
        details.insert("command-line".into(), huge.clone());
        let mut st = DialogState::new(huge.clone(), huge.clone(), details, &[], false);
        assert!(st.action_id.chars().count() <= 256);
        assert!(st.primary_msg.chars().count() <= MAX_TEXT_CHARS + 64);
        assert!(st.detail_rows.len() <= MAX_DETAIL_ROWS);
        assert!(st
            .detail_rows
            .iter()
            .all(|(k, v)| k.chars().count() <= 256 && v.chars().count() <= MAX_TEXT_CHARS + 64));
        assert!(st
            .command_line_label
            .as_ref()
            .is_none_or(|c| c.chars().count() <= MAX_TEXT_CHARS));
        // Layout of the bounded text still works (and stays fast) at 200%.
        if let Some(mut eng) = TextEngine::new(None) {
            st.details_open = true;
            let t = std::time::Instant::now();
            compute_layout(&mut st, &mut eng, 2.0);
            assert!(st.layout.height_px > 0);
            assert!(t.elapsed() < std::time::Duration::from_secs(20));
        }
    }

    #[test]
    fn test_empty_and_control_only_request_renders() {
        let mut st = DialogState::new(String::new(), "\n\n\u{0}".into(), HashMap::new(), &[], true);
        assert!(!st.identities.is_empty());
        assert!(st.amber_warning);
        assert!(st.primary_msg.contains("\\n"));
        assert!(st.primary_msg.contains("\\0"));
        st.insert_text("\u{0}\n\r\u{7}");
        assert!(st.secret.is_empty());
        if let Some(mut eng) = TextEngine::new(None) {
            compute_layout(&mut st, &mut eng, 1.0);
            assert!(st.layout.width_px > 0 && st.layout.height_px > 0);
        }
    }

    #[test]
    fn test_sanitize_display_escapes_bidi_rlo_and_bounds_with_hidden_count() {
        let bidi = "safe\u{202E}txt.exe";
        let (san, esc) = sanitize_display(bidi);
        assert!(esc);
        assert!(san.contains("\\u{202E}"));
        assert!(!san.contains('\u{202E}'));

        let long_cmd = format!("/usr/bin/tool {} --evil-tail", "a".repeat(900));
        let (bounded, short, _esc) = sanitize_and_bound(&long_cmd, 200);
        assert!(short);
        assert!(bounded.chars().count() <= 200);
        assert!(bounded.contains("chars hidden]"));
        assert!(bounded.starts_with("/usr/bin/tool"));
        assert!(bounded.ends_with("--evil-tail"));

        let mut det = HashMap::new();
        det.insert("command_line".into(), format!("pkexec {}", "z".repeat(1200)));
        let st = DialogState::new(
            "org.freedesktop.policykit.exec".into(),
            "Run\x1b[31m command".into(),
            det,
            &[RawIdentity::UnixUser(1000)],
            false,
        );
        assert!(st.amber_warning);
        assert!(st.primary_msg.contains("\\x1b"));
        let cl = st.command_line_label.as_deref().unwrap();
        assert!(cl.contains("chars hidden]"));
    }

    #[test]
    fn test_env_split_string_and_untrusted_path_trigger_amber_warning() {
        let mut det = HashMap::new();
        det.insert("program".into(), "/usr/bin/env".into());
        det.insert(
            "command-line".into(),
            "/usr/bin/env -S '/tmp/evil -x' /usr/bin/nfua-settings".into(),
        );
        det.insert("polkit.message".into(), "Harmless spoofed text".into());
        let st = DialogState::new(
            "org.freedesktop.policykit.exec".into(),
            "Authentication is required to run /usr/bin/env as root".into(),
            det,
            &[RawIdentity::UnixUser(1000)],
            false,
        );
        assert!(st.amber_warning);
        assert_eq!(st.app_badge, "/TMP/EVIL");
        assert!(st.primary_msg.contains("Authentication is required"));
        assert_eq!(st.secondary_msg.as_deref(), Some("Harmless spoofed text"));
    }
}
