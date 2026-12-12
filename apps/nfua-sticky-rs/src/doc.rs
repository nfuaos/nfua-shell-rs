//! Rich-text document model for Sticky Notes (`Bold`, `Italic`, `Underline`, `Strike`, `Bullets`),
//! real glyph-width word-wrapping, click/drag/double/triple-click selection, Undo/Redo, and
//! sanitized HTML import/export compatible with Python `nfua-sticky`.

use nfua_common_rs::text::{FontRole, TextEngine};

use crate::store::{escape_html, truncate_chars, truncate_utf8_bytes, MAX_NOTE_CHARS, MAX_PASTE_BYTES};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CharFmt {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledChar {
    pub ch: char,
    pub fmt: CharFmt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paragraph {
    pub bullet: bool,
    pub chars: Vec<StyledChar>,
}

impl Paragraph {
    pub fn empty() -> Self {
        Self {
            bullet: false,
            chars: Vec::new(),
        }
    }

    pub fn from_plain(s: &str, fmt: CharFmt) -> Self {
        Self {
            bullet: false,
            chars: s.chars().map(|ch| StyledChar { ch, fmt }).collect(),
        }
    }
}

#[derive(Debug, Clone)]
struct DocSnapshot {
    paras: Vec<Paragraph>,
    caret: usize,
    anchor: usize,
    typing_fmt: CharFmt,
}

#[derive(Debug, Clone)]
pub struct VisualLine {
    pub para_idx: usize,
    pub start_col: usize,
    pub end_col: usize,
    pub flat_start: usize,
    pub flat_end: usize,
    pub bullet_first: bool,
    pub indent_px: i32,
    pub y_px: i32,
    pub height_px: i32,
    /// Cumulative x offset (relative to line start `indent_px`) for each char boundary `0..=(end_col - start_col)`.
    pub x_offsets: Vec<i32>,
}

const MAX_UNDO: usize = 200;
pub const MAX_UNDO_CHARS: usize = 4_000_000;

impl DocSnapshot {
    fn char_len(&self) -> usize {
        self.paras
            .iter()
            .map(|p| p.chars.len() + 1)
            .sum()
    }
}

fn trim_history_stack(stack: &mut Vec<DocSnapshot>) {
    let mut total: usize = stack.iter().map(DocSnapshot::char_len).sum();
    while stack.len() > MAX_UNDO || (total > MAX_UNDO_CHARS && stack.len() > 1) {
        let removed = stack.remove(0);
        total = total.saturating_sub(removed.char_len());
    }
}

#[derive(Debug, Clone)]
pub struct NoteDoc {
    pub paras: Vec<Paragraph>,
    pub caret: usize,
    pub anchor: usize,
    pub typing_fmt: CharFmt,
    undo_stack: Vec<DocSnapshot>,
    redo_stack: Vec<DocSnapshot>,
    last_edit_was_typing: bool,
}

impl NoteDoc {
    pub fn new() -> Self {
        Self {
            paras: vec![Paragraph::empty()],
            caret: 0,
            anchor: 0,
            typing_fmt: CharFmt::default(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_edit_was_typing: false,
        }
    }

    pub fn from_plain(text: &str) -> Self {
        let mut doc = Self::new();
        let capped = truncate_chars(text, MAX_NOTE_CHARS);
        if !capped.is_empty() {
            let norm = capped.replace("\r\n", "\n").replace('\r', "\n");
            let mut rem = MAX_NOTE_CHARS;
            let mut paras = Vec::new();
            for line in norm.split('\n') {
                if !paras.is_empty() {
                    if rem == 0 {
                        break;
                    }
                    rem -= 1; // newline separator
                }
                let take: String = line.chars().take(rem).collect();
                let took = take.chars().count();
                rem -= took;
                paras.push(Paragraph::from_plain(&take, CharFmt::default()));
            }
            doc.paras = paras;
            if doc.paras.is_empty() {
                doc.paras.push(Paragraph::empty());
            }
        }
        doc.caret = 0;
        doc.anchor = 0;
        doc
    }

    /// Parse sanitized HTML (including Qt `QTextEdit::toHtml()` output or our own HTML).
    pub fn from_html_or_text(html: &str, plain_fallback: &str) -> Self {
        if html.trim().is_empty() {
            return Self::from_plain(plain_fallback);
        }
        let parsed = parse_sanitized_html(html);
        if parsed.is_empty() {
            return Self::from_plain(plain_fallback);
        }
        let mut doc = Self::new();
        doc.paras = parsed;
        doc.caret = 0;
        doc.anchor = 0;
        doc
    }

    pub fn clear_undo(&mut self) {
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_edit_was_typing = false;
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    fn snapshot(&self) -> DocSnapshot {
        DocSnapshot {
            paras: self.paras.clone(),
            caret: self.caret,
            anchor: self.anchor,
            typing_fmt: self.typing_fmt,
        }
    }

    fn push_undo(&mut self, is_typing: bool) {
        if is_typing && self.last_edit_was_typing && !self.undo_stack.is_empty() {
            self.redo_stack.clear();
            return;
        }
        self.undo_stack.push(self.snapshot());
        trim_history_stack(&mut self.undo_stack);
        self.redo_stack.clear();
        self.last_edit_was_typing = is_typing;
    }

    pub fn undo(&mut self) -> bool {
        if let Some(prev) = self.undo_stack.pop() {
            self.redo_stack.push(self.snapshot());
            trim_history_stack(&mut self.redo_stack);
            self.paras = prev.paras;
            self.caret = prev.caret;
            self.anchor = prev.anchor;
            self.typing_fmt = prev.typing_fmt;
            self.last_edit_was_typing = false;
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        if let Some(next) = self.redo_stack.pop() {
            self.undo_stack.push(self.snapshot());
            trim_history_stack(&mut self.undo_stack);
            self.paras = next.paras;
            self.caret = next.caret;
            self.anchor = next.anchor;
            self.typing_fmt = next.typing_fmt;
            self.last_edit_was_typing = false;
            true
        } else {
            false
        }
    }

    pub fn total_len(&self) -> usize {
        let mut n = 0usize;
        for (i, p) in self.paras.iter().enumerate() {
            n += p.chars.len();
            if i + 1 < self.paras.len() {
                n += 1; // '\n'
            }
        }
        n
    }

    pub fn is_empty(&self) -> bool {
        self.paras.len() == 1 && self.paras[0].chars.is_empty()
    }

    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        for (i, p) in self.paras.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            for sc in &p.chars {
                out.push(sc.ch);
            }
        }
        out
    }

    /// Export clean rich HTML compatible with Python `QTextEdit::setHtml()` (no font-size/family saved).
    pub fn to_html(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut out = String::from("<!DOCTYPE HTML><html><body>");
        let mut in_list = false;
        for p in &self.paras {
            if p.bullet && !in_list {
                out.push_str("<ul>");
                in_list = true;
            } else if !p.bullet && in_list {
                out.push_str("</ul>");
                in_list = false;
            }
            out.push_str(if p.bullet { "<li>" } else { "<p>" });
            if p.chars.is_empty() {
                out.push_str("<br>");
            } else {
                let mut i = 0;
                while i < p.chars.len() {
                    let fmt = p.chars[i].fmt;
                    let start = i;
                    while i < p.chars.len() && p.chars[i].fmt == fmt {
                        i += 1;
                    }
                    let chunk: String = p.chars[start..i].iter().map(|c| c.ch).collect();
                    let escaped = escape_html(&chunk);
                    let mut styles = Vec::new();
                    if fmt.bold {
                        styles.push("font-weight:700");
                    }
                    if fmt.italic {
                        styles.push("font-style:italic");
                    }
                    match (fmt.underline, fmt.strike) {
                        (true, true) => styles.push("text-decoration: underline line-through"),
                        (true, false) => styles.push("text-decoration: underline"),
                        (false, true) => styles.push("text-decoration: line-through"),
                        (false, false) => {}
                    }
                    if styles.is_empty() {
                        out.push_str(&escaped);
                    } else {
                        out.push_str("<span style=\"");
                        out.push_str(&styles.join("; "));
                        out.push_str(";\">");
                        out.push_str(&escaped);
                        out.push_str("</span>");
                    }
                }
            }
            out.push_str(if p.bullet { "</li>" } else { "</p>" });
        }
        if in_list {
            out.push_str("</ul>");
        }
        out.push_str("</body></html>");
        out
    }

    pub fn flat_to_pos(&self, flat: usize) -> (usize, usize) {
        let mut rem = flat;
        for (pi, p) in self.paras.iter().enumerate() {
            if rem <= p.chars.len() {
                return (pi, rem);
            }
            rem -= p.chars.len() + 1;
        }
        let last = self.paras.len().saturating_sub(1);
        (last, self.paras[last].chars.len())
    }

    pub fn pos_to_flat(&self, para_idx: usize, col: usize) -> usize {
        let mut flat = 0usize;
        for (pi, p) in self.paras.iter().enumerate() {
            if pi == para_idx {
                return flat + col.min(p.chars.len());
            }
            flat += p.chars.len() + 1;
        }
        flat
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.caret == self.anchor {
            None
        } else if self.caret < self.anchor {
            Some((self.caret, self.anchor))
        } else {
            Some((self.anchor, self.caret))
        }
    }

    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    pub fn selected_text(&self) -> String {
        let Some((a, b)) = self.selection_range() else {
            return String::new();
        };
        let (pa, ca) = self.flat_to_pos(a);
        let (pb, cb) = self.flat_to_pos(b);
        let mut out = String::new();
        for (offset, para) in self.paras[pa..=pb].iter().enumerate() {
            if offset > 0 {
                out.push('\n');
            }
            let s = if offset == 0 { ca } else { 0 };
            let e = if pa + offset == pb { cb } else { para.chars.len() };
            for sc in &para.chars[s..e] {
                out.push(sc.ch);
            }
        }
        out
    }

    /// The selection as sanitized HTML (bold / italic / underline / strike / bullets kept), so a
    /// Ctrl+C / Ctrl+X inside a note pastes back with its formatting. `None` without a selection.
    pub fn selected_html(&self) -> Option<String> {
        let (a, b) = self.selection_range()?;
        let (pa, ca) = self.flat_to_pos(a);
        let (pb, cb) = self.flat_to_pos(b);
        let mut part = NoteDoc::new();
        part.paras = (pa..=pb)
            .map(|pi| {
                let s = if pi == pa { ca } else { 0 };
                let e = if pi == pb { cb } else { self.paras[pi].chars.len() };
                Paragraph {
                    bullet: self.paras[pi].bullet,
                    chars: self.paras[pi].chars[s..e].to_vec(),
                }
            })
            .collect();
        Some(part.to_html()).filter(|h| !h.is_empty())
    }

    pub fn sync_typing_fmt_from_caret(&mut self) {
        let (pi, col) = self.flat_to_pos(self.caret);
        let p = &self.paras[pi];
        if col > 0 {
            self.typing_fmt = p.chars[col - 1].fmt;
        } else if !p.chars.is_empty() {
            self.typing_fmt = p.chars[0].fmt;
        }
    }

    pub fn current_bullet(&self) -> bool {
        let (pi, _) = self.flat_to_pos(self.caret);
        self.paras.get(pi).is_some_and(|p| p.bullet)
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.total_len();
        self.last_edit_was_typing = false;
    }

    pub fn move_caret(&mut self, new_flat: usize, extend: bool) {
        let clamped = new_flat.min(self.total_len());
        self.caret = clamped;
        if !extend {
            self.anchor = clamped;
        }
        self.last_edit_was_typing = false;
        self.sync_typing_fmt_from_caret();
    }

    pub fn select_word_at(&mut self, flat: usize) {
        let (pi, col) = self.flat_to_pos(flat);
        let chars = &self.paras[pi].chars;
        if chars.is_empty() {
            self.move_caret(flat, false);
            return;
        }
        let idx = col.min(chars.len().saturating_sub(1));
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let want = is_word(chars[idx].ch);
        let mut s = idx;
        while s > 0 && is_word(chars[s - 1].ch) == want {
            s -= 1;
        }
        let mut e = idx + 1;
        while e < chars.len() && is_word(chars[e].ch) == want {
            e += 1;
        }
        self.anchor = self.pos_to_flat(pi, s);
        self.caret = self.pos_to_flat(pi, e);
        self.last_edit_was_typing = false;
    }

    pub fn select_paragraph_at(&mut self, flat: usize) {
        let (pi, _) = self.flat_to_pos(flat);
        self.anchor = self.pos_to_flat(pi, 0);
        self.caret = self.pos_to_flat(pi, self.paras[pi].chars.len());
        self.last_edit_was_typing = false;
    }

    fn delete_range_raw(&mut self, a: usize, b: usize) {
        if a >= b {
            return;
        }
        let (pa, ca) = self.flat_to_pos(a);
        let (pb, cb) = self.flat_to_pos(b);
        if pa == pb {
            self.paras[pa].chars.drain(ca..cb);
        } else {
            let tail: Vec<StyledChar> = self.paras[pb].chars[cb..].to_vec();
            self.paras[pa].chars.truncate(ca);
            self.paras[pa].chars.extend(tail);
            self.paras.drain((pa + 1)..=pb);
        }
        self.caret = a;
        self.anchor = a;
    }

    pub fn delete_selection(&mut self) -> bool {
        if let Some((a, b)) = self.selection_range() {
            self.push_undo(false);
            self.delete_range_raw(a, b);
            self.sync_typing_fmt_from_caret();
            true
        } else {
            false
        }
    }

    fn remaining_budget_after_selection(&self) -> usize {
        let sel_len = self
            .selection_range()
            .map(|(a, b)| b.saturating_sub(a))
            .unwrap_or(0);
        let after_del = self.total_len().saturating_sub(sel_len);
        MAX_NOTE_CHARS.saturating_sub(after_del)
    }

    pub fn insert_char(&mut self, ch: char) {
        if self.remaining_budget_after_selection() == 0 {
            return;
        }
        let break_word = ch.is_whitespace();
        self.push_undo(!break_word);
        if let Some((a, b)) = self.selection_range() {
            self.delete_range_raw(a, b);
        }
        let (pi, col) = self.flat_to_pos(self.caret);
        self.paras[pi].chars.insert(
            col,
            StyledChar {
                ch,
                fmt: self.typing_fmt,
            },
        );
        self.caret += 1;
        self.anchor = self.caret;
    }

    pub fn insert_newline(&mut self) {
        if self.remaining_budget_after_selection() == 0 {
            if let Some((a, b)) = self.selection_range() {
                if a == b {
                    return;
                }
            } else {
                let (pi, _) = self.flat_to_pos(self.caret);
                if !(self.paras[pi].bullet && self.paras[pi].chars.is_empty()) {
                    return;
                }
            }
        }
        self.push_undo(false);
        if let Some((a, b)) = self.selection_range() {
            self.delete_range_raw(a, b);
        }
        let (pi, col) = self.flat_to_pos(self.caret);
        // If pressing Enter on an empty bullet line, exit bullet mode instead of adding another empty bullet
        if self.paras[pi].bullet && self.paras[pi].chars.is_empty() {
            self.paras[pi].bullet = false;
            return;
        }
        let bullet = self.paras[pi].bullet;
        let tail = self.paras[pi].chars.split_off(col);
        self.paras.insert(
            pi + 1,
            Paragraph {
                bullet,
                chars: tail,
            },
        );
        self.caret += 1;
        self.anchor = self.caret;
    }

    pub fn backspace(&mut self, word: bool) -> bool {
        if let Some((a, b)) = self.selection_range() {
            self.push_undo(false);
            self.delete_range_raw(a, b);
            self.sync_typing_fmt_from_caret();
            return true;
        }
        if self.caret == 0 {
            if self.paras[0].bullet {
                self.push_undo(false);
                self.paras[0].bullet = false;
                return true;
            }
            return false;
        }
        let (pi, col) = self.flat_to_pos(self.caret);
        if col == 0 && self.paras[pi].bullet {
            self.push_undo(false);
            self.paras[pi].bullet = false;
            return true;
        }
        let target = if word {
            self.prev_word_boundary(self.caret)
        } else {
            self.caret - 1
        };
        self.push_undo(false);
        self.delete_range_raw(target, self.caret);
        self.sync_typing_fmt_from_caret();
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if let Some((a, b)) = self.selection_range() {
            self.push_undo(false);
            self.delete_range_raw(a, b);
            self.sync_typing_fmt_from_caret();
            return true;
        }
        let total = self.total_len();
        if self.caret >= total {
            return false;
        }
        self.push_undo(false);
        self.delete_range_raw(self.caret, self.caret + 1);
        self.sync_typing_fmt_from_caret();
        true
    }

    pub fn insert_plain_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let rem = self.remaining_budget_after_selection();
        if rem == 0 {
            return;
        }
        let bounded = truncate_utf8_bytes(text, MAX_PASTE_BYTES);
        let norm_raw = bounded.replace("\r\n", "\n").replace('\r', "\n");
        let norm = truncate_chars(&norm_raw, rem);
        if norm.is_empty() {
            return;
        }
        self.push_undo(false);
        if let Some((a, b)) = self.selection_range() {
            self.delete_range_raw(a, b);
        }
        let lines: Vec<&str> = norm.split('\n').collect();
        let (pi, col) = self.flat_to_pos(self.caret);
        let fmt = self.typing_fmt;
        if lines.len() == 1 {
            let add: Vec<StyledChar> = lines[0].chars().map(|ch| StyledChar { ch, fmt }).collect();
            let count = add.len();
            self.paras[pi].chars.splice(col..col, add);
            self.caret += count;
            self.anchor = self.caret;
        } else {
            let tail = self.paras[pi].chars.split_off(col);
            let first: Vec<StyledChar> = lines[0].chars().map(|ch| StyledChar { ch, fmt }).collect();
            self.paras[pi].chars.extend(first);
            let mut insert_at = pi + 1;
            for line in &lines[1..lines.len() - 1] {
                self.paras.insert(insert_at, Paragraph::from_plain(line, fmt));
                insert_at += 1;
            }
            let mut last_chars: Vec<StyledChar> = lines
                .last()
                .unwrap_or(&"")
                .chars()
                .map(|ch| StyledChar { ch, fmt })
                .collect();
            let end_col = last_chars.len();
            last_chars.extend(tail);
            self.paras.insert(
                insert_at,
                Paragraph {
                    bullet: false,
                    chars: last_chars,
                },
            );
            self.caret = self.pos_to_flat(insert_at, end_col);
            self.anchor = self.caret;
        }
    }

    /// Insert sanitized HTML (keeping only bold/italic/underline/strike/bullets).
    pub fn insert_sanitized_html(&mut self, html: &str) {
        let rem = self.remaining_budget_after_selection();
        if rem == 0 {
            return;
        }
        let bounded = truncate_utf8_bytes(html, MAX_PASTE_BYTES);
        let mut parsed = parse_sanitized_html(&bounded);
        if parsed.is_empty() {
            return;
        }
        // Trim parsed paragraphs cleanly to remaining MAX_NOTE_CHARS budget
        let mut left = rem;
        let mut trimmed_paras = Vec::new();
        for (idx, mut p) in parsed.drain(..).enumerate() {
            if idx > 0 {
                if left == 0 {
                    break;
                }
                left -= 1;
            }
            if p.chars.len() > left {
                p.chars.truncate(left);
            }
            left -= p.chars.len();
            trimmed_paras.push(p);
            if left == 0 {
                break;
            }
        }
        let parsed = trimmed_paras;
        if parsed.is_empty() {
            return;
        }
        self.push_undo(false);
        if let Some((a, b)) = self.selection_range() {
            self.delete_range_raw(a, b);
        }
        let (pi, col) = self.flat_to_pos(self.caret);
        if parsed.len() == 1 {
            let add = parsed[0].chars.clone();
            let count = add.len();
            self.paras[pi].chars.splice(col..col, add);
            self.caret += count;
            self.anchor = self.caret;
        } else {
            let tail = self.paras[pi].chars.split_off(col);
            self.paras[pi].chars.extend(parsed[0].chars.clone());
            let mut insert_at = pi + 1;
            for p in &parsed[1..parsed.len() - 1] {
                self.paras.insert(insert_at, p.clone());
                insert_at += 1;
            }
            let mut last = parsed.last().cloned().unwrap_or_else(Paragraph::empty);
            let end_col = last.chars.len();
            last.chars.extend(tail);
            self.paras.insert(insert_at, last);
            self.caret = self.pos_to_flat(insert_at, end_col);
            self.anchor = self.caret;
        }
        self.sync_typing_fmt_from_caret();
    }

    pub fn toggle_format(&mut self, key: &str) -> bool {
        if key == "bullets" {
            self.push_undo(false);
            let (a, b) = self.selection_range().unwrap_or((self.caret, self.caret));
            let (pa, _) = self.flat_to_pos(a);
            let (pb, _) = self.flat_to_pos(b);
            let all_bullet = (pa..=pb).all(|pi| self.paras[pi].bullet);
            for para in &mut self.paras[pa..=pb] {
                para.bullet = !all_bullet;
            }
            return true;
        }

        let new_val = match key {
            "bold" => !self.typing_fmt.bold,
            "italic" => !self.typing_fmt.italic,
            "underline" => !self.typing_fmt.underline,
            "strike" => !self.typing_fmt.strike,
            _ => return false,
        };
        match key {
            "bold" => self.typing_fmt.bold = new_val,
            "italic" => self.typing_fmt.italic = new_val,
            "underline" => self.typing_fmt.underline = new_val,
            "strike" => self.typing_fmt.strike = new_val,
            _ => {}
        }

        if let Some((a, b)) = self.selection_range() {
            self.push_undo(false);
            let (pa, ca) = self.flat_to_pos(a);
            let (pb, cb) = self.flat_to_pos(b);
            for (offset, para) in self.paras[pa..=pb].iter_mut().enumerate() {
                let s = if offset == 0 { ca } else { 0 };
                let e = if pa + offset == pb { cb } else { para.chars.len() };
                for sc in &mut para.chars[s..e] {
                    match key {
                        "bold" => sc.fmt.bold = new_val,
                        "italic" => sc.fmt.italic = new_val,
                        "underline" => sc.fmt.underline = new_val,
                        "strike" => sc.fmt.strike = new_val,
                        _ => {}
                    }
                }
            }
            return true;
        }
        false
    }

    pub fn prev_word_boundary(&self, flat: usize) -> usize {
        if flat == 0 {
            return 0;
        }
        let plain: Vec<char> = self.to_plain_text().chars().collect();
        let mut i = flat.min(plain.len());
        while i > 0 && plain[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !plain[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    pub fn next_word_boundary(&self, flat: usize) -> usize {
        let plain: Vec<char> = self.to_plain_text().chars().collect();
        let mut i = flat.min(plain.len());
        while i < plain.len() && !plain[i].is_whitespace() {
            i += 1;
        }
        while i < plain.len() && plain[i].is_whitespace() {
            i += 1;
        }
        i
    }

    /// Build word-wrapped visual lines with exact FreeType physical pixel x-offsets.
    pub fn layout(
        &self,
        text_eng: &mut TextEngine,
        font_logical_px: f32,
        scale: f32,
        max_width_px: i32,
    ) -> (Vec<VisualLine>, i32) {
        let (_, _, lh_base) = text_eng.line_metrics(font_logical_px, scale, FontRole::UiRegular);
        let line_h = lh_base.max(16);
        let bullet_indent = (18.0 * scale).round() as i32;
        let max_w = max_width_px.max(40);

        let mut lines = Vec::new();
        let mut y = 0i32;
        let mut flat_cursor = 0usize;

        for (pi, p) in self.paras.iter().enumerate() {
            let indent = if p.bullet { bullet_indent } else { 0 };
            let avail = (max_w - indent).max(32);

            if p.chars.is_empty() {
                lines.push(VisualLine {
                    para_idx: pi,
                    start_col: 0,
                    end_col: 0,
                    flat_start: flat_cursor,
                    flat_end: flat_cursor,
                    bullet_first: p.bullet,
                    indent_px: indent,
                    y_px: y,
                    height_px: line_h,
                    x_offsets: vec![0],
                });
                y += line_h;
                flat_cursor += 1;
                continue;
            }

            // Measure per-char advances in physical pixels
            let mut advs = Vec::with_capacity(p.chars.len());
            let mut tmp_buf = [0u8; 4];
            for sc in &p.chars {
                let role = if sc.fmt.bold {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let w = if sc.ch == '\t' {
                    text_eng.measure_width("    ", font_logical_px, scale, role)
                } else {
                    let s = sc.ch.encode_utf8(&mut tmp_buf);
                    text_eng.measure_width(s, font_logical_px, scale, role)
                };
                advs.push(w.max(1));
            }

            let mut start = 0usize;
            let mut first_in_para = true;
            while start < p.chars.len() {
                let mut w_acc = 0i32;
                let mut end = start;
                let mut last_space: Option<usize> = None;
                while end < p.chars.len() {
                    let cw = advs[end];
                    if w_acc + cw > avail && end > start {
                        break;
                    }
                    w_acc += cw;
                    if p.chars[end].ch.is_whitespace() {
                        last_space = Some(end + 1);
                    }
                    end += 1;
                }
                if end < p.chars.len() {
                    if let Some(sp) = last_space {
                        if sp > start {
                            end = sp;
                        }
                    }
                }
                if end == start {
                    end = (start + 1).min(p.chars.len());
                }

                let mut x_offsets = Vec::with_capacity(end - start + 1);
                let mut cx = 0i32;
                x_offsets.push(0);
                for &cw in &advs[start..end] {
                    cx += cw;
                    x_offsets.push(cx);
                }

                lines.push(VisualLine {
                    para_idx: pi,
                    start_col: start,
                    end_col: end,
                    flat_start: flat_cursor + start,
                    flat_end: flat_cursor + end,
                    bullet_first: p.bullet && first_in_para,
                    indent_px: indent,
                    y_px: y,
                    height_px: line_h,
                    x_offsets,
                });
                y += line_h;
                first_in_para = false;
                start = end;
            }
            flat_cursor += p.chars.len() + 1;
        }
        (lines, y)
    }

    pub fn hit_test(lines: &[VisualLine], rel_x: i32, rel_y: i32) -> usize {
        if lines.is_empty() {
            return 0;
        }
        let line_idx = if rel_y < 0 {
            0
        } else {
            lines
                .iter()
                .position(|l| rel_y >= l.y_px && rel_y < l.y_px + l.height_px)
                .unwrap_or(lines.len() - 1)
        };
        let l = &lines[line_idx];
        let lx = (rel_x - l.indent_px).max(0);
        let count = l.end_col - l.start_col;
        for i in 0..count {
            let x0 = l.x_offsets[i];
            let x1 = l.x_offsets[i + 1];
            let mid = (x0 + x1) / 2;
            if lx < mid {
                return l.flat_start + i;
            }
        }
        l.flat_end
    }

    pub fn caret_xy(lines: &[VisualLine], flat: usize) -> (usize, i32, i32, i32) {
        for (idx, l) in lines.iter().enumerate() {
            let is_last_of_para = idx + 1 == lines.len() || lines[idx + 1].para_idx != l.para_idx;
            if flat >= l.flat_start && (flat < l.flat_end || (is_last_of_para && flat == l.flat_end)) {
                let rel = (flat - l.flat_start).min(l.x_offsets.len().saturating_sub(1));
                return (idx, l.indent_px + l.x_offsets[rel], l.y_px, l.height_px);
            }
        }
        if let Some(last) = lines.last() {
            let x = last.indent_px + *last.x_offsets.last().unwrap_or(&0);
            (lines.len() - 1, x, last.y_px, last.height_px)
        } else {
            (0, 0, 0, 24)
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal sanitized HTML parser (bold / italic / underline / strike / bullets)
// ---------------------------------------------------------------------------

fn parse_sanitized_html(html: &str) -> Vec<Paragraph> {
    // Strip <head>...</head> and <style>...</style> completely
    let clean = strip_tag_blocks(&strip_tag_blocks(&truncate_utf8_bytes(html, MAX_PASTE_BYTES * 2), "head"), "style");
    let mut paras: Vec<Paragraph> = Vec::new();
    let mut cur = Paragraph::empty();
    let mut has_started_para = false;
    let mut fmt_stack: Vec<CharFmt> = vec![CharFmt::default()];
    let mut in_li = false;
    let mut total_chars = 0usize;

    let bytes = clean.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(end_rel) = clean[i..].find('>') else {
                break;
            };
            let tag_raw = &clean[i + 1..i + end_rel];
            i += end_rel + 1;
            let trimmed = tag_raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('!') {
                continue;
            }
            let closing = trimmed.starts_with('/');
            let inner = if closing { trimmed[1..].trim() } else { trimmed };
            let self_closing = inner.ends_with('/');
            let name = inner
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            match name.as_str() {
                "br" => {
                    if total_chars >= MAX_NOTE_CHARS {
                        break;
                    }
                    total_chars += 1;
                    paras.push(cur);
                    cur = Paragraph {
                        bullet: in_li,
                        chars: Vec::new(),
                    };
                    has_started_para = true;
                }
                "p" | "div" | "li" => {
                    if closing {
                        if name == "li" {
                            in_li = false;
                        }
                        if has_started_para {
                            paras.push(cur);
                            cur = Paragraph::empty();
                            has_started_para = false;
                        }
                    } else {
                        if has_started_para && (!cur.chars.is_empty() || cur.bullet) {
                            if total_chars >= MAX_NOTE_CHARS {
                                break;
                            }
                            total_chars += 1;
                            paras.push(cur);
                            cur = Paragraph::empty();
                        }
                        if name == "li" {
                            in_li = true;
                            cur.bullet = true;
                        }
                        has_started_para = true;
                    }
                }
                "b" | "strong" | "i" | "em" | "u" | "s" | "del" | "strike" | "span" => {
                    if closing {
                        if fmt_stack.len() > 1 {
                            fmt_stack.pop();
                        }
                    } else if !self_closing {
                        let mut nf = *fmt_stack.last().unwrap_or(&CharFmt::default());
                        match name.as_str() {
                            "b" | "strong" => nf.bold = true,
                            "i" | "em" => nf.italic = true,
                            "u" => nf.underline = true,
                            "s" | "del" | "strike" => nf.strike = true,
                            _ => {}
                        }
                        apply_style_attr(inner, &mut nf);
                        fmt_stack.push(nf);
                    }
                }
                _ => {}
            }
        } else {
            let next_tag = clean[i..].find('<').map(|o| i + o).unwrap_or(clean.len());
            let raw_text = &clean[i..next_tag];
            i = next_tag;
            let decoded = decode_html_entities(raw_text);
            let cur_fmt = *fmt_stack.last().unwrap_or(&CharFmt::default());
            for ch in decoded.chars() {
                if ch == '\r' || ch == '\n' {
                    continue; // HTML source newlines inside <p> are whitespace formatting
                }
                if ch == '\u{fffc}' {
                    continue; // Qt object replacement char (images stripped)
                }
                if total_chars >= MAX_NOTE_CHARS {
                    break;
                }
                total_chars += 1;
                has_started_para = true;
                cur.chars.push(StyledChar { ch, fmt: cur_fmt });
            }
            if total_chars >= MAX_NOTE_CHARS {
                break;
            }
        }
    }
    if has_started_para || !cur.chars.is_empty() || cur.bullet {
        paras.push(cur);
    }
    paras
}

fn strip_tag_blocks(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < input.len() {
        if let Some(rel) = lower[pos..].find(&open) {
            out.push_str(&input[pos..pos + rel]);
            let after_open = pos + rel + open.len();
            if let Some(end_rel) = lower[after_open..].find(&close) {
                pos = after_open + end_rel + close.len();
            } else {
                break;
            }
        } else {
            out.push_str(&input[pos..]);
            break;
        }
    }
    out
}

fn apply_style_attr(tag_inner: &str, fmt: &mut CharFmt) {
    let lower = tag_inner.to_ascii_lowercase();
    let Some(pos) = lower.find("style=") else {
        return;
    };
    let rest = &lower[pos + 6..];
    let (quote, after_q) = if let Some(r) = rest.strip_prefix('"') {
        ('"', r)
    } else if let Some(r) = rest.strip_prefix('\'') {
        ('\'', r)
    } else {
        return;
    };
    let style_str = after_q.split(quote).next().unwrap_or("");
    for decl in style_str.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "font-weight" => {
                if v == "bold" || v.parse::<i32>().map(|n| n >= 600).unwrap_or(false) {
                    fmt.bold = true;
                }
            }
            "font-style" => {
                if v == "italic" || v == "oblique" {
                    fmt.italic = true;
                }
            }
            "text-decoration" | "text-decoration-line" => {
                if v.contains("underline") {
                    fmt.underline = true;
                }
                if v.contains("line-through") {
                    fmt.strike = true;
                }
            }
            _ => {}
        }
    }
}

/// Longest entity looked for, `&` and `;` included (`&#x10ffff;` = 10 bytes).
const MAX_ENTITY_LEN: usize = 12;

fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&' {
            // Entities are short: only look a few bytes ahead, so a pasted text full of bare
            // `&` stays linear instead of rescanning the rest of the string at every one.
            let semi = bytes[i..]
                .iter()
                .take(MAX_ENTITY_LEN)
                .position(|&b| b == b';');
            if let Some(semi) = semi {
                let ent = &s[i + 1..i + semi];
                let repl = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "nbsp" => Some(' '),
                    // Numeric references: control characters (`&#0;`, `&#7;` …) would corrupt
                    // the note, so they decode to nothing and the reference stays literal.
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .filter(|c| !c.is_control()),
                    _ if ent.starts_with('#') => ent[1..]
                        .parse::<u32>()
                        .ok()
                        .and_then(char::from_u32)
                        .filter(|c| !c.is_control()),
                    _ => None,
                };
                if let Some(ch) = repl {
                    out.push(ch);
                    i += semi + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
