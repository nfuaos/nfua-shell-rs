//! Single-line UTF-8 editable text input with glyph-accurate click-to-place-caret,
//! double/triple-click selection, mouse drag selection, keyboard navigation,
//! horizontal scrolling, clipboard ops, and inline autocomplete suffix selection.

use std::time::{Duration, Instant};

use nfua_common_rs::text::{FontRole, TextEngine};

#[derive(Debug, Clone)]
pub struct TextEdit {
    pub text: String,
    /// Caret position in Unicode scalar (`char`) indices.
    pub cursor: usize,
    /// Selection anchor in Unicode scalar (`char`) indices.
    pub anchor: usize,
    /// Horizontal scroll offset in physical pixels.
    pub scroll_x: i32,
    /// Last user-typed text (used to detect growth for inline completion).
    pub typed: String,
    pub dragging: bool,
    last_click: Option<(Instant, i32)>,
    click_streak: u8,
}

/// Strip newlines, control characters, and Unicode Bidi overrides (`RLO`/`LRO`/isolates)
/// so IPC framing (`SHOW\t=`) and UI display remain strictly single-line and unspoofed.
pub fn single_line(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{061C}'
                )
        })
        .collect()
}

impl TextEdit {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: 0,
            scroll_x: 0,
            typed: String::new(),
            dragging: false,
            last_click: None,
            click_streak: 0,
        }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn byte_index(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.cursor == self.anchor {
            None
        } else {
            Some((self.cursor.min(self.anchor), self.cursor.max(self.anchor)))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (s, e) = self.selection_range()?;
        let sb = self.byte_index(s);
        let eb = self.byte_index(e);
        Some(self.text[sb..eb].to_string())
    }

    pub fn set_text_selected(&mut self, value: &str) {
        let clean = single_line(value);
        self.text = clean.clone();
        self.typed = clean;
        self.anchor = 0;
        self.cursor = self.char_len();
        self.scroll_x = 0;
    }

    pub fn set_text_at_end(&mut self, value: &str) {
        let clean = single_line(value);
        self.text = clean.clone();
        self.typed = clean;
        let len = self.char_len();
        self.anchor = len;
        self.cursor = len;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.char_len();
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((s, e)) = self.selection_range() else {
            return false;
        };
        let sb = self.byte_index(s);
        let eb = self.byte_index(e);
        self.text.replace_range(sb..eb, "");
        self.cursor = s;
        self.anchor = s;
        true
    }

    /// Insert single-line text (controls and bidi overrides stripped) at cursor, replacing selection.
    pub fn insert_str(&mut self, s: &str) {
        let clean = single_line(s);
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        let bi = self.byte_index(self.cursor);
        self.text.insert_str(bi, &clean);
        self.cursor += clean.chars().count();
        self.anchor = self.cursor;
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let start = self.byte_index(self.cursor - 1);
        let end = self.byte_index(self.cursor);
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
        self.anchor = self.cursor;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.text.replace_range(start..end, "");
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let target = self.prev_word_boundary(self.cursor);
        let start = self.byte_index(target);
        let end = self.byte_index(self.cursor);
        self.text.replace_range(start..end, "");
        self.cursor = target;
        self.anchor = target;
        true
    }

    pub fn move_left(&mut self, shift: bool, ctrl: bool) {
        if !shift {
            if let Some((s, _)) = self.selection_range() {
                self.cursor = s;
                self.anchor = s;
                return;
            }
        }
        let next = if ctrl {
            self.prev_word_boundary(self.cursor)
        } else {
            self.cursor.saturating_sub(1)
        };
        self.cursor = next;
        if !shift {
            self.anchor = next;
        }
    }

    pub fn move_right(&mut self, shift: bool, ctrl: bool) {
        if !shift {
            if let Some((_, e)) = self.selection_range() {
                self.cursor = e;
                self.anchor = e;
                return;
            }
        }
        let len = self.char_len();
        let next = if ctrl {
            self.next_word_boundary(self.cursor)
        } else {
            (self.cursor + 1).min(len)
        };
        self.cursor = next;
        if !shift {
            self.anchor = next;
        }
    }

    pub fn move_home(&mut self, shift: bool) {
        self.cursor = 0;
        if !shift {
            self.anchor = 0;
        }
    }

    pub fn move_end(&mut self, shift: bool) {
        let len = self.char_len();
        self.cursor = len;
        if !shift {
            self.anchor = len;
        }
    }

    /// Apply inline autocomplete suffix matching Python `edit.setSelection(len(full), -(len(full)-len(typed)))`:
    /// keeps the typed prefix verbatim, appends candidate suffix, and selects the suffix with cursor
    /// at the typed boundary so continuing to type replaces smoothly.
    pub fn apply_inline_completion(&mut self, candidate: &str) {
        let typed_chars = self.typed.chars().count();
        let cand_chars: Vec<char> = candidate.chars().collect();
        if cand_chars.len() <= typed_chars {
            return;
        }
        let suffix: String = cand_chars[typed_chars..].iter().collect();
        self.text = format!("{}{}", self.typed, suffix);
        self.anchor = cand_chars.len();
        self.cursor = typed_chars;
    }

    /// Glyph-accurate X coordinate (relative to text origin) for a given `char_idx`.
    pub fn char_x_phys(
        &self,
        char_idx: usize,
        engine: &mut TextEngine,
        logical_px: f32,
        scale: f32,
    ) -> i32 {
        let layout = engine.layout_line(&self.text, logical_px, scale, FontRole::UiRegular);
        let idx = char_idx.min(layout.glyphs.len());
        if idx == 0 {
            0
        } else if idx < layout.glyphs.len() {
            layout.glyphs[idx].x_phys
        } else {
            layout
                .glyphs
                .last()
                .map(|g| g.x_phys + g.advance_phys)
                .unwrap_or(0)
        }
    }

    /// Glyph-accurate hit test from `x_rel` (pixels relative to field text left edge, before scroll).
    pub fn hit_test(
        &self,
        x_rel: i32,
        engine: &mut TextEngine,
        logical_px: f32,
        scale: f32,
    ) -> usize {
        let x = x_rel + self.scroll_x;
        if x <= 0 {
            return 0;
        }
        let layout = engine.layout_line(&self.text, logical_px, scale, FontRole::UiRegular);
        for (i, g) in layout.glyphs.iter().enumerate() {
            let mid = g.x_phys + g.advance_phys / 2;
            if x < mid {
                return i;
            }
        }
        layout.glyphs.len()
    }

    /// Keep caret visible inside `visible_w` physical pixels.
    pub fn ensure_caret_visible(
        &mut self,
        visible_w: i32,
        engine: &mut TextEngine,
        logical_px: f32,
        scale: f32,
    ) {
        if visible_w <= 4 {
            self.scroll_x = 0;
            return;
        }
        let cx = self.char_x_phys(self.cursor, engine, logical_px, scale);
        let total = self.char_x_phys(self.char_len(), engine, logical_px, scale);
        if total <= visible_w {
            self.scroll_x = 0;
            return;
        }
        if cx - self.scroll_x < 0 {
            self.scroll_x = cx;
        } else if cx - self.scroll_x > visible_w - 2 {
            self.scroll_x = cx - (visible_w - 2);
        }
        let max_scroll = (total - visible_w + 4).max(0);
        self.scroll_x = self.scroll_x.clamp(0, max_scroll);
    }

    /// Handle left mouse button down inside text box (single/double/triple click + Shift-extend).
    pub fn on_mouse_down(
        &mut self,
        x_rel: i32,
        shift: bool,
        engine: &mut TextEngine,
        logical_px: f32,
        scale: f32,
    ) {
        let now = Instant::now();
        let multi = self
            .last_click
            .is_some_and(|(t, lx)| now.duration_since(t) < Duration::from_millis(400) && (lx - x_rel).abs() <= 8);
        self.click_streak = if multi {
            (self.click_streak % 3) + 1
        } else {
            1
        };
        self.last_click = Some((now, x_rel));

        let idx = self.hit_test(x_rel, engine, logical_px, scale);
        match self.click_streak {
            2 => {
                let (s, e) = self.word_bounds_at(idx);
                self.anchor = s;
                self.cursor = e;
                self.dragging = false;
            }
            3 => {
                self.select_all();
                self.dragging = false;
            }
            _ => {
                self.cursor = idx;
                if !shift {
                    self.anchor = idx;
                }
                self.dragging = true;
            }
        }
    }

    pub fn on_mouse_drag(
        &mut self,
        x_rel: i32,
        engine: &mut TextEngine,
        logical_px: f32,
        scale: f32,
    ) {
        if !self.dragging {
            return;
        }
        self.cursor = self.hit_test(x_rel, engine, logical_px, scale);
    }

    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_' || c == '-' || c == '.'
    }

    fn word_bounds_at(&self, idx: usize) -> (usize, usize) {
        let chars: Vec<char> = self.text.chars().collect();
        if chars.is_empty() {
            return (0, 0);
        }
        let i = idx.min(chars.len().saturating_sub(1));
        let want = Self::is_word_char(chars[i]);
        let mut s = i;
        while s > 0 && Self::is_word_char(chars[s - 1]) == want {
            s -= 1;
        }
        let mut e = i + 1;
        while e < chars.len() && Self::is_word_char(chars[e]) == want {
            e += 1;
        }
        (s, e)
    }

    fn prev_word_boundary(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = from.min(chars.len());
        while i > 0 && !Self::is_word_char(chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && Self::is_word_char(chars[i - 1]) {
            i -= 1;
        }
        i
    }

    fn next_word_boundary(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = from.min(chars.len());
        while i < chars.len() && Self::is_word_char(chars[i]) {
            i += 1;
        }
        while i < chars.len() && !Self::is_word_char(chars[i]) {
            i += 1;
        }
        i
    }
}

impl Default for TextEdit {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_edit_selection_and_inline_completion() {
        let mut ed = TextEdit::new();
        ed.set_text_selected("notepad");
        assert_eq!(ed.selected_text().as_deref(), Some("notepad"));

        ed.insert_str("calc");
        assert_eq!(ed.text, "calc");
        assert_eq!(ed.selection_range(), None);

        ed.typed = "not".into();
        ed.apply_inline_completion("notepad");
        assert_eq!(ed.text, "notepad");
        assert_eq!(ed.selected_text().as_deref(), Some("epad"));
        assert_eq!(ed.cursor, 3);
        assert_eq!(ed.anchor, 7);

        // Typing next char replaces suffix cleanly
        ed.insert_str("e");
        assert_eq!(ed.text, "note");
        assert_eq!(ed.cursor, 4);

        // Controls, newlines, and Unicode Bidi RLO are stripped consistently
        assert_eq!(single_line("calc\r\nSHOT /tmp/a\u{202E}exe\x1b"), "calcSHOT /tmp/aexe");
        ed.set_text_selected("ls\nQUIT\u{202E}");
        assert_eq!(ed.text, "lsQUIT");
    }
}
